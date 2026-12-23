import copy
import hashlib
import os
import tempfile
import tomllib
import unittest
from pathlib import Path

from tests.tooling.shipping_fixture import executable, manifest, manifests

ROOT = Path(__file__).resolve().parents[2]


class ShippingArtifacts(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.root = Path(work.name).resolve()
        self.artifacts = self.root / "artifacts"
        self.artifacts.mkdir()
        for name in manifests.NAMES:
            (self.artifacts / name).write_text(executable(name))
            (self.artifacts / name).chmod(0o755)
        self.data = manifest(self.artifacts)
        self.manifest = self.artifacts / "manifest.json"
        self.manifest.write_bytes(manifests.canonical(self.data))

    def test_closed_canonical_manifest_and_file_identity(self):
        reordered = dict(reversed(list(self.data.items())))
        self.assertEqual(manifests.canonical(reordered), self.manifest.read_bytes())
        self.assertEqual(manifests.read_canonical(self.manifest.read_bytes()), self.data)
        self.assertEqual(self.data["schema"], 3)
        self.assertEqual(
            sorted(self.data["files"]), ["plak", "plak-gateway", "plak-host", "plak-runner"]
        )
        for mutation in (
            {"unknown": "anything"},
            {"build_info": {}},
            {"schema": 1},
            {"schema": 2},
            {"flavor": "maintainer"},
            {"revision": "9" * 39},
            {"files": {"plak-gateway": self.data["files"]["plak-gateway"]}},
            {"snapshot_id": "0" * 64},
        ):
            with self.subTest(mutation=sorted(mutation)), self.assertRaises(ValueError):
                manifests.validate_manifest({**self.data, **mutation})
        with self.assertRaisesRegex(ValueError, "duplicate"):
            manifests.read_canonical(b'{"x":1,"x":2}\n')
        with self.assertRaisesRegex(ValueError, "noncanonical"):
            manifests.read_canonical(b'{"z": 1, "a": 2}\n')
        # Changing one executable moves only its facts and the snapshot id.
        for target_name in ("plak-runner", "plak-host"):
            with self.subTest(changed=target_name):
                path = self.artifacts / target_name
                before = path.read_bytes()
                length = len(before)
                path.write_text("X" * length)
                changed = manifest(self.artifacts)
                expected = copy.deepcopy(self.data)
                digest = hashlib.sha256(b"X" * length).hexdigest()
                expected["files"][target_name].update(sha256=digest, display_id=digest[:12])
                expected["snapshot_id"] = changed["snapshot_id"]
                self.assertNotEqual(self.data["snapshot_id"], changed["snapshot_id"])
                self.assertEqual(expected, changed)
                path.write_bytes(before)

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

    def test_each_executable_must_report_the_workspace_version(self):
        manifests.check_versions(self.artifacts, "0.0.2")
        with self.assertRaisesRegex(ValueError, "plak reports 'plak 0.0.2'"):
            manifests.check_versions(self.artifacts, "0.0.3")
        (self.artifacts / "plak-runner").write_text(executable("plak-gateway"))
        with self.assertRaisesRegex(ValueError, "plak-runner reports 'plak-gateway 0.0.2'"):
            manifests.check_versions(self.artifacts, "0.0.2")
        (self.artifacts / "plak-runner").write_text(executable("plak-runner"))
        (self.artifacts / "plak-host").write_text(executable("plak-host", "0.0.9"))
        with self.assertRaisesRegex(ValueError, "plak-host reports 'plak-host 0.0.9'"):
            manifests.check_versions(self.artifacts, "0.0.2")

    def test_dist_and_release_profiles_preserve_shipping_and_isolation_invariants(self):
        cargo = tomllib.loads((ROOT / "Cargo.toml").read_text())
        release = cargo["profile"]["release"]
        self.assertEqual(release["lto"], "thin")
        self.assertEqual(release["codegen-units"], 16)
        self.assertEqual(release["strip"], "symbols")

        dist = cargo["profile"]["dist"]
        self.assertEqual(dist["inherits"], "release")
        self.assertEqual(dist["opt-level"], "s")
        self.assertEqual(dist["lto"], "fat")
        self.assertEqual(dist["codegen-units"], 1)
        # catch_unwind isolation in plakous-agent and plakd-gateway forbids panic = "abort".
        self.assertEqual(dist["panic"], "unwind")
        self.assertEqual(dist["strip"], "symbols")
        for hot_crate in (
            "libsqlite3-sys",
            "sha2",
            "regex-automata",
            "aho-corasick",
            "memchr",
            "micro-monty",
            "mm-engine",
            "mm-core",
            "mm-natives",
        ):
            self.assertEqual(dist["package"][hot_crate]["opt-level"], 3, hot_crate)


if __name__ == "__main__":
    unittest.main()
