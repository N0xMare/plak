"""Tests for the built-artifact linkage gate in `check_workspace.py`.

The gate can only run where a release build exists, so the decision itself is
exercised here on fabricated symbol listings: a clean `plak-gateway`, and a
`plak-gateway` that links an in-process Code Mode engine.
"""

from __future__ import annotations

import importlib.util
import os
import struct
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
artifact_linkage = load_module(
    "check_artifact_linkage_cli", ROOT / "tools/build/check-artifact-linkage.py"
)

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
HOST_SYMBOLS = """\
0000000100001111 T __ZN10plakd_core4home4Home4boot17hdeadbeefE
0000000100002222 T __ZN12plakd_native9lifecycle10NativeHost5start17hdeadbeefE
0000000100003333 T __ZN8djs_core7runtime7Runtime3new17hdeadbeefE
0000000100004444 T __ZN11micro_monty5startE
0000000100009abc T _main
"""


def fake_elf(*, e_type: int = 3, e_machine: int = 62, interp: bool = False) -> bytes:
    header = bytearray(64)
    header[:6] = b"\x7fELF\x02\x01"
    struct.pack_into("<HH", header, 0x10, e_type, e_machine)
    struct.pack_into("<Q", header, 0x20, 64)
    struct.pack_into("<HH", header, 0x36, 56, 2)
    phdrs = struct.pack("<I52x", 1) + struct.pack("<I52x", 3 if interp else 6)
    return bytes(header) + phdrs


def fake_macho(
    dylibs: tuple[str, ...] = ("/usr/lib/libSystem.B.dylib",),
    *,
    cputype: int = 0x0100000C,
    filetype: int = 2,
    load_cmd: int = 0x0C,
) -> bytes:
    commands = bytearray()
    for dylib in dylibs:
        raw = dylib.encode() + b"\x00"
        cmdsize = (24 + len(raw) + 7) & ~7
        entry = bytearray(cmdsize)
        struct.pack_into("<IIIIII", entry, 0, load_cmd, cmdsize, 24, 0, 0, 0)
        entry[24 : 24 + len(raw)] = raw
        commands.extend(entry)
    header = struct.pack(
        "<4s7I", b"\xcf\xfa\xed\xfe", cputype, 0, filetype, len(dylibs), len(commands), 0, 0
    )
    return header + bytes(commands)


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
            for name in artifact_linkage.ALL_EXECUTABLES:
                (root / name).write_text(name)
            tools = root / "bin"
            tools.mkdir()
            nm = tools / "nm"
            env = {k: v for k, v in os.environ.items() if k != "CARGO_BUILD_TARGET"}
            env["PATH"] = str(tools)
            for product_listing, host_listing, status, success in (
                ("__ZN7plakous4mainE", HOST_SYMBOLS, 0, True),
                ("__ZN11micro_monty5startE", HOST_SYMBOLS, 0, False),
                ("__ZN7plakous4mainE", HOST_SYMBOLS + "\n__ZN12plakd_runner7machineE", 0, False),
                (
                    "__ZN7plakous4mainE",
                    HOST_SYMBOLS + "\n_RNvCs1a2b_13plakd_gateway5serve",
                    0,
                    False,
                ),
                ("__ZN7plakous4mainE", "__ZN10plakd_core4homeE\n__ZN12plakd_native3runE", 0, False),
                ("", "", 2, False),
            ):
                nm.write_text(
                    "#!/bin/sh\n"
                    'case "$1" in\n'
                    f"  */plak|*/plak-gateway|*/plak-runner) printf '%s\\n' '{product_listing}'; exit {status} ;;\n"
                    f"  */plak-host) printf '%s\\n' '{host_listing}'; exit {status} ;;\n"
                    "esac\n"
                )
                nm.chmod(0o700)
                result = subprocess.run(
                    [
                        sys.executable,
                        str(ROOT / "tools/build/check-artifact-linkage.py"),
                        str(root),
                    ],
                    env=env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(result.returncode == 0, success, result.stderr)
                if success:
                    for name in artifact_linkage.ALL_EXECUTABLES:
                        self.assertIn(f"{name} sha256", result.stdout)

    def test_cli_refuses_missing_plak_host_artifact(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for name in workspace_policy.PRODUCT_EXECUTABLES:
                (root / name).write_text(name)
            tools = root / "bin"
            tools.mkdir()
            nm = tools / "nm"
            nm.write_text("#!/bin/sh\necho '__ZN7plakous4mainE'\n")
            nm.chmod(0o700)
            env = {k: v for k, v in os.environ.items() if k != "CARGO_BUILD_TARGET"}
            env["PATH"] = str(tools)
            result = subprocess.run(
                [sys.executable, str(ROOT / "tools/build/check-artifact-linkage.py"), str(root)],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(result.returncode, 2)
            self.assertIn("missing host artifact: plak-host", result.stderr)

    def test_host_linkage_rules_and_binary_format_checks(self):
        self.assertEqual(artifact_linkage.host_linkage_findings(HOST_SYMBOLS), [])
        for crate, symbol in (
            ("plakd-runner", "0000000000401234 T _ZN12plakd_runner7machineE\n"),
            ("plakd-gateway", "0000000000401234 T _RNvCs1a2b_13plakd_gateway5serve\n"),
        ):
            with self.subTest(forbidden=crate):
                findings = artifact_linkage.host_linkage_findings(HOST_SYMBOLS + symbol)
                self.assertEqual(len(findings), 1, findings)
                self.assertIn(crate, findings[0])
        self.assertEqual(
            artifact_linkage.host_linkage_findings(None, "llvm-nm"),
            ["plak-host: could not list symbols with llvm-nm"],
        )
        # ELF static-PIE checks for x86_64-unknown-linux-musl.
        self.assertEqual(artifact_linkage.check_elf_static_pie("plak-host", fake_elf()), [])
        self.assertIn(
            "PT_INTERP",
            artifact_linkage.check_elf_static_pie("plak-host", fake_elf(interp=True))[0],
        )
        self.assertIn(
            "static-PIE",
            artifact_linkage.check_elf_static_pie("plak-host", fake_elf(e_type=2))[0],
        )
        self.assertIn(
            "expected an ELF",
            artifact_linkage.check_elf_static_pie("plak-host", b"not-elf")[0],
        )
        # Mach-O arm64 checks for aarch64-apple-darwin.
        clean_macho = fake_macho(
            (
                "/usr/lib/libSystem.B.dylib",
                "/System/Library/Frameworks/Security.framework/Versions/A/Security",
            )
        )
        self.assertEqual(artifact_linkage.check_macho_arm64("plak-host", clean_macho), [])
        dirty_macho = fake_macho(
            ("/usr/lib/libSystem.B.dylib", "/opt/homebrew/lib/libsqlite3.dylib")
        )
        self.assertIn(
            "non-system Mach-O dylib",
            artifact_linkage.check_macho_arm64("plak-host", dirty_macho)[0],
        )
        traversal_macho = fake_macho(("/usr/lib/../../opt/homebrew/lib/libsqlite3.dylib",))
        self.assertIn(
            "non-system Mach-O dylib",
            artifact_linkage.check_macho_arm64("plak-host", traversal_macho)[0],
        )
        same_prefix_dotdot_macho = fake_macho(("/usr/lib/../lib/libSystem.B.dylib",))
        self.assertIn(
            "non-system Mach-O dylib",
            artifact_linkage.check_macho_arm64("plak-host", same_prefix_dotdot_macho)[0],
        )
        upward_macho = fake_macho(("/opt/homebrew/lib/libfoo.dylib",), load_cmd=0x80000023)
        self.assertIn(
            "non-system Mach-O dylib",
            artifact_linkage.check_macho_arm64("plak-host", upward_macho)[0],
        )
        self.assertIn(
            "expected arm64 Mach-O",
            artifact_linkage.check_macho_arm64("plak-host", fake_macho(cputype=0x01000007))[0],
        )
        # End-to-end CLI target enforcement on synthetic binaries.
        for target, good_bytes, bad_bytes in (
            ("x86_64-unknown-linux-musl", fake_elf(), fake_elf(interp=True)),
            ("aarch64-apple-darwin", clean_macho, dirty_macho),
        ):
            with self.subTest(target=target), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                for name in artifact_linkage.ALL_EXECUTABLES:
                    (root / name).write_bytes(good_bytes)
                tools = root / "bin"
                tools.mkdir()
                nm = tools / "nm"
                nm.write_text(
                    "#!/bin/sh\n"
                    'case "$1" in\n'
                    "  */plak-host) printf '%s\\n' '" + HOST_SYMBOLS + "' ;;\n"
                    "  *) echo '__ZN7plakous4mainE' ;;\n"
                    "esac\n"
                )
                nm.chmod(0o700)
                env = {k: v for k, v in os.environ.items() if k != "CARGO_BUILD_TARGET"}
                env["PATH"] = str(tools)
                ok = subprocess.run(
                    [
                        sys.executable,
                        str(ROOT / "tools/build/check-artifact-linkage.py"),
                        str(root),
                        "--target",
                        target,
                    ],
                    env=env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(ok.returncode, 0, ok.stderr)
                self.assertIn(f"({target})", ok.stdout)
                (root / "plak-host").write_bytes(bad_bytes)
                bad = subprocess.run(
                    [
                        sys.executable,
                        str(ROOT / "tools/build/check-artifact-linkage.py"),
                        str(root),
                        "--target",
                        target,
                    ],
                    env=env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(bad.returncode, 2)
                self.assertIn("plak-host:", bad.stderr)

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
