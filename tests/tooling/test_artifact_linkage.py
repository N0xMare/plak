"""Tests for the built-artifact linkage gate in `check_workspace.py`.

The gate can only run where a release build exists, so the decision itself is
exercised here on fabricated symbol listings: a clean `plak-gateway`, and a
`plak-gateway` that links an in-process Code Mode engine.
"""

from __future__ import annotations

import importlib.util
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools/gate"))


def load_module(name: str, path: Path):  # type: ignore[no-untyped-def]
    """Import one repository script without making scripts a package."""
    spec = importlib.util.spec_from_file_location(name, path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot load {path}")
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


workspace_policy = load_module("check_workspace_linkage", ROOT / "tools/gate/check_workspace.py")

# The djs and micro-monty engines as Mach-O prints them, and as ELF prints
# them under legacy and v0 mangling. Each must count.
MACH_O_ENGINE_SYMBOLS = """\
0000000100001234 T __ZN8djs_core7runtime7Runtime3new17hdeadbeefE
0000000100002345 T __ZN11micro_monty5startE
"""
ELF_ENGINE_SYMBOLS = """\
0000000000401234 T _ZN11djs_prelude7install17hdeadbeefE
0000000000405678 T _RNvCs1a2b3c4d5e6_11micro_monty5start
"""
# A clean product. "djs" and "quickjs" in Plakous' own names are not engine
# markers.
PRODUCT_SYMBOLS = """\
0000000100004567 T __ZN7plakous8codemode10javascript4evalE
0000000100004568 T __ZN7plakous3djs5cells17hcafef00dE
0000000100005678 T __ZN7plakous17quickjs_worker_v117hcafef00dE
0000000100009abc T _main
"""


class ArtifactLinkageFindings(unittest.TestCase):
    """The linkage rules, applied to listings that need no release build."""

    def test_a_clean_product_build_reports_no_finding(self) -> None:
        self.assertEqual(
            workspace_policy.artifact_linkage_findings({"plak-gateway": PRODUCT_SYMBOLS}), []
        )

    def test_a_code_mode_engine_is_refused_on_both_platforms(self) -> None:
        for label, symbols in (("mach-o", MACH_O_ENGINE_SYMBOLS), ("elf", ELF_ENGINE_SYMBOLS)):
            with self.subTest(platform=label):
                findings = workspace_policy.artifact_linkage_findings(
                    {"plak-gateway": PRODUCT_SYMBOLS + symbols}
                )
                self.assertEqual(len(findings), 1, findings)
                self.assertIn("plak-gateway links a Code Mode engine", findings[0])

    def test_a_listing_that_could_not_be_read_is_a_violation(self) -> None:
        findings = workspace_policy.artifact_linkage_findings({"plak-gateway": None}, "llvm-nm")
        self.assertEqual(findings, ["plak-gateway: could not list symbols with llvm-nm"])

    def test_product_names_alone_are_not_engine_markers(self) -> None:
        self.assertEqual(workspace_policy.engine_symbol_markers(PRODUCT_SYMBOLS), set())


class StaleReleaseBuild(unittest.TestCase):
    """A binary older than the tree it is evidence for is refused, not passed."""

    def build(self, root: Path, name: str, offset: float, newest: float) -> Path:
        """Write one executable whose mtime sits `offset` from the source stamp."""
        path = root / name
        path.write_bytes(name.encode())
        os.utime(path, (newest + offset, newest + offset))
        return path

    def test_only_the_binaries_older_than_the_newest_source_are_stale(self) -> None:
        newest = 1_700_000_000.0
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            artifacts = {
                "plak-gateway": self.build(root, "plak-gateway", -1, newest),
                "fresh": self.build(root, "fresh", 10, newest),
            }
            with patch.object(
                workspace_policy, "newest_tracked_source_mtime", lambda _root: newest
            ):
                stale = workspace_policy.stale_release_artifacts(root, artifacts)
        self.assertEqual(stale, ["plak-gateway"])

    def test_an_undecidable_source_stamp_calls_nothing_stale(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            artifacts = {"plak-gateway": self.build(root, "plak-gateway", -10_000, 1_700_000_000.0)}
            with patch.object(workspace_policy, "newest_tracked_source_mtime", lambda _root: None):
                stale = workspace_policy.stale_release_artifacts(root, artifacts)
        self.assertEqual(stale, [])

    def test_a_stale_binary_is_reported_as_not_checked_rather_than_passing(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            release = root / "target" / "release"
            release.mkdir(parents=True)
            for name in workspace_policy.PRODUCT_EXECUTABLES:
                (release / name).write_bytes(name.encode())
            with (
                patch.dict(os.environ, {"CARGO_TARGET_DIR": str(root / "target")}),
                patch.object(
                    workspace_policy,
                    "newest_tracked_source_mtime",
                    lambda _root: 2_000_000_000.0,
                ),
            ):
                errors, note = workspace_policy.artifact_linkage_errors(root)
        self.assertEqual(errors, [])
        self.assertIn("not checked: stale release build", note)


class MandatoryArtifactLinkage(unittest.TestCase):
    def test_cli_reads_raw_symbols_and_refuses_leaks_or_failed_listing(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for name in workspace_policy.PRODUCT_EXECUTABLES:
                (root / name).write_text(name)
            tools = root / "bin"
            tools.mkdir()
            nm = tools / "nm"
            for listing, status, success in (
                ("__ZN7plakous4mainE", 0, True),
                ("__ZN11micro_monty5startE", 0, False),
                ("", 2, False),
            ):
                nm.write_text(
                    f'#!/bin/sh\ncase "$1" in\n */plak|*/plak-gateway|*/plak-runner) echo "{listing}"; exit {status} ;;\nesac\n'
                )
                nm.chmod(0o700)
                result = subprocess.run(
                    [
                        sys.executable,
                        str(ROOT / "tools/build/check-artifact-linkage.py"),
                        str(root),
                    ],
                    env=dict(os.environ, PATH=str(tools)),
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(result.returncode == 0, success, result.stderr)
                if success:
                    self.assertIn("plak-gateway sha256", result.stdout)
                    self.assertIn("plak-runner sha256", result.stdout)
                    self.assertIn("plak sha256", result.stdout)

    def test_missing_artifacts_fail_closed(self):
        errors, _ = workspace_policy.verify_artifact_linkage({})
        self.assertEqual(errors, ["missing product artifacts: plak, plak-gateway, plak-runner"])

    def test_missing_symbol_tool_fails_closed(self):
        with tempfile.TemporaryDirectory() as directory:
            artifacts = {}
            for name in workspace_policy.PRODUCT_EXECUTABLES:
                artifacts[name] = Path(directory) / name
                artifacts[name].write_text(name)
            with patch.object(workspace_policy, "symbol_tool", return_value=None):
                errors, _ = workspace_policy.verify_artifact_linkage(artifacts)
        self.assertEqual(errors, ["artifact linkage requires nm or llvm-nm on PATH"])


if __name__ == "__main__":
    unittest.main()
