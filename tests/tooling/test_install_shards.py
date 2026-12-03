import tempfile
import unittest
from pathlib import Path
import sys

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools/gate"))
import install_shards as install  # noqa: E402

COMMIT, TREE, PIN, DIGEST = "a" * 40, "b" * 40, "c" * 40, "d" * 64


class InstallReceiptTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.directory = Path(scratch.name)
        self.preflight = self.write_log("install-preflight", "")
        self.logs = {name: self.write_log("install", name) for name in install.SHARDS}

    def write_log(self, group, shard, *, pin=PIN, digest=DIGEST, commit=COMMIT, case=None):
        path = self.directory / (shard or group)
        if shard:
            headers = f"== install shard: {shard} predecessor={pin}:{digest} ==\n"
            headers += "== group: tests-install ==\n"
        else:
            headers = "".join(
                f"== group: {name} ==\n"
                for name in ("builds", "rustdoc", "test-build", "tooling", "tests-parallel")
            )
        path.write_text(
            f"FANOUT START {commit} {TREE} {group} {shard}\n"
            f"FANOUT TARGET {install.TARGET}\n"
            + headers
            + f"    PASS [   1.001s] fixture {case or shard or group}\n"
            "     Summary [   1.001s] 1 test run: 1 passed, 5 skipped\n"
            "== ok: steps gate passed ==\n"
            f"FANOUT SUPPLEMENT {group} 2 0\n"
            "FANOUT EXIT 0\n"
        )
        return path

    def merge(self):
        return install.verify(COMMIT, TREE, PIN, self.preflight, self.logs)

    def test_complete_merge(self):
        receipt = self.merge()
        self.assertEqual(receipt["kind"], "merged-install")
        self.assertEqual(receipt["predecessor"], f"{PIN}:{DIGEST}")
        self.assertEqual(receipt["tests"], 3)

    def test_reads_predecessor_at_revision_not_symlink_bytes(self):
        self.assertEqual(
            install.pinned_predecessor("HEAD"),
            (ROOT / ".config/install-predecessor").read_text().strip(),
        )

    def test_refuses_partial_or_wrong_tree(self):
        self.logs.pop("indexed")
        with self.assertRaisesRegex(ValueError, "each shard"):
            self.merge()
        self.logs["indexed"] = self.write_log("install", "indexed", commit="e" * 40)
        with self.assertRaisesRegex(ValueError, "exact passing gate"):
            self.merge()

    def test_refuses_overlap_or_different_predecessor_image(self):
        self.write_log("install", "indexed", case="restart")
        with self.assertRaisesRegex(ValueError, "overlaps"):
            self.merge()
        self.write_log("install", "indexed", digest="f" * 64)
        with self.assertRaisesRegex(ValueError, "same|share"):
            self.merge()

    def test_refuses_scoped_preparation_and_incomplete_summary(self):
        original = self.preflight.read_text()
        self.preflight.write_text(original + "batch test scope: none()\n")
        with self.assertRaisesRegex(ValueError, "passing gate"):
            self.merge()
        self.preflight.write_text(original.replace("== group: rustdoc ==\n", ""))
        with self.assertRaisesRegex(ValueError, "install preparation"):
            self.merge()
        self.preflight.write_text(original)
        shard = self.logs["restart"]
        shard.write_text(shard.read_text().replace("1 test run: 1 passed", "2 tests run: 2 passed"))
        with self.assertRaisesRegex(ValueError, "nextest summary"):
            self.merge()
