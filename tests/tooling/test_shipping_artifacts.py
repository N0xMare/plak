import copy
import hashlib
import os
import subprocess
import tarfile
import tempfile
import unittest
from pathlib import Path

from tests.tooling.shipping_fixture import (
    ROOT,
    executable,
    manifest,
    manifests,
)


class ShippingArtifacts(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.root = Path(work.name).resolve()
        self.home = self.root / "home"
        self.home.mkdir()
        self.artifacts = self.root / "artifacts"
        self.artifacts.mkdir()
        (self.artifacts / "plakd").write_text(executable())
        self.data = manifest(self.artifacts)
        self.manifest = self.artifacts / "manifest.json"
        self.manifest.write_bytes(manifests.canonical(self.data))

    def install(self, *args, **overrides):
        return subprocess.run(
            ["sh", ROOT / "install.sh", *args],
            env={
                **os.environ,
                "HOME": str(self.home),
                "CARGO_HOME": str(self.home / ".cargo"),
                "PLAK_TEST_SNAPSHOT_FIXTURE": "1",
                **overrides,
            },
            check=False,
            capture_output=True,
            text=True,
        )

    def test_closed_canonical_manifest_and_file_identity(self):
        reordered = dict(reversed(list(self.data.items())))
        self.assertEqual(manifests.canonical(reordered), self.manifest.read_bytes())
        self.assertEqual(manifests.read_canonical(self.manifest.read_bytes()), self.data)
        for mutation in (
            {"unknown": "anything"},
            {"build_info": {**self.data["build_info"], "future_field": 1}},
            {"revision": "9" * 40},
        ):
            with self.assertRaises(ValueError):
                manifests.validate_manifest({**self.data, **mutation})
        for facts, error in (
            ({"test_hooks": True}, "must not include test hooks"),
            ({"test_hooks": 0}, "must not include test hooks"),
            ({"omitted_features": ["js"]}, "must not omit product features"),
        ):
            with self.subTest(facts=facts), self.assertRaisesRegex(ValueError, error):
                manifests.validate_build_info({**self.data["build_info"], **facts})
        with self.assertRaisesRegex(ValueError, "duplicate"):
            manifests.read_canonical(b'{"x":1,"x":2}\n')
        with self.assertRaisesRegex(ValueError, "noncanonical"):
            manifests.read_canonical(b'{"z": 1, "a": 2}\n')
        self.assertEqual(sorted(self.data["files"]), ["plakd"])
        # Preserve the length so only the digest, display id and snapshot id may differ.
        length = (self.artifacts / "plakd").stat().st_size
        (self.artifacts / "plakd").write_text("X" * length)
        changed = manifest(self.artifacts)
        expected = copy.deepcopy(self.data)
        expected["files"]["plakd"]["sha256"] = hashlib.sha256(b"X" * length).hexdigest()
        expected["files"]["plakd"]["display_id"] = expected["files"]["plakd"]["sha256"][:12]
        expected["snapshot_id"] = changed["snapshot_id"]
        self.assertNotEqual(self.data["snapshot_id"], changed["snapshot_id"])
        self.assertEqual(expected, changed)

    def test_path_scan_checks_each_shipping_binary_and_each_prefix(self):
        forbidden = (self.root / "physical checkout", self.root / "cargo-home")
        manifests.check_paths(self.artifacts, forbidden)
        for name in manifests.NAMES:
            path = self.artifacts / name
            before = path.read_bytes()
            for prefix in forbidden:
                with self.subTest(name=name, prefix=prefix):
                    path.write_bytes(before + os.fsencode(prefix))
                    with self.assertRaisesRegex(
                        ValueError, f"{name} contains a physical build path"
                    ):
                        manifests.check_paths(self.artifacts, forbidden)
            path.write_bytes(before)

    def test_local_bootstrap_digest_must_match_before_either_path_executes(self):
        binary = self.artifacts / "plakd"
        binary.write_text('#!/bin/sh\ntouch "$HOME/ran"\n')
        binary.chmod(0o700)
        archive = self.root / "bundle.tar.gz"
        with tarfile.open(archive, "w:gz") as tar:
            tar.add(self.artifacts, arcname="release")
        for source in (self.artifacts, archive):
            with self.subTest(source=source.name):
                result = self.install("--from", source, "--manifest", self.manifest)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("plakd digest mismatch; installer image was not run", result.stderr)
                self.assertEqual(list(self.home.iterdir()), [])
