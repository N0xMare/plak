import tempfile
import json
import unittest
from pathlib import Path
import sys

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools/gate"))
import install_shards as install  # noqa: E402

COMMIT, TREE, PIN, DIGEST = "a" * 40, "b" * 40, "c" * 40, "d" * 64
CUT_PIN, CUT_DIGEST = "e" * 40, "f" * 64


class InstallReceiptTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.directory = Path(scratch.name)
        self.preflight = self.write_log("install-preflight", "")
        self.logs = {name: self.write_log("install", name) for name in install.SHARDS}

    def write_log(
        self,
        group,
        shard,
        *,
        pin=PIN,
        digest=DIGEST,
        commit=COMMIT,
        case=None,
        cut_pin=CUT_PIN,
        cut_digest=CUT_DIGEST,
    ):
        path = self.directory / (shard or group)
        if shard:
            headers = f"== install shard: {shard} predecessor={pin}:{digest} store-cut={cut_pin}:{cut_digest} ==\n"
            headers += "== group: tests-install ==\n"
        else:
            headers = "".join(
                f"== group: {name} ==\n"
                for name in ("builds", "rustdoc", "test-build", "tooling", "tests-parallel")
            )
            cases = {
                name: {"ignored": False, "filter-match": {"status": "matches"}}
                for name in install.SHARDS
            }
            cases["ignored"] = {"ignored": True, "filter-match": {"status": "matches"}}
            cases["outside"] = {"ignored": False, "filter-match": {"status": "mismatch"}}
            inventory = {"rust-suites": {"fixture": {"binary-id": "fixture", "testcases": cases}}}
            headers += f"== install inventory: {json.dumps(inventory)}\n"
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
        return install.verify(COMMIT, TREE, PIN, CUT_PIN, self.preflight, self.logs)

    def test_complete_merge(self):
        receipt = self.merge()
        self.assertEqual(receipt["kind"], "merged-install")
        self.assertEqual(receipt["predecessor"], f"{PIN}:{DIGEST}")
        self.assertEqual(receipt["store_cut_source"], f"{CUT_PIN}:{CUT_DIGEST}")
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
        with self.assertRaisesRegex(ValueError, "pinned predecessor"):
            self.merge()

    def test_refuses_different_store_cut_digest_or_unanimously_wrong_pin(self):
        self.write_log("install", "indexed", cut_digest="a" * 64)
        with self.assertRaisesRegex(ValueError, "pinned store-cut source"):
            self.merge()
        for name in self.logs:
            self.write_log("install", name, cut_pin="a" * 40)
        with self.assertRaisesRegex(ValueError, "pinned store-cut source"):
            self.merge()

    def test_refuses_scoped_preparation_and_incomplete_summary(self):
        original = self.preflight.read_text()
        self.preflight.write_text(
            original.replace("== group: tooling", "batch test scope: none()\n== group: tooling")
        )
        with self.assertRaisesRegex(ValueError, "full-scope"):
            self.merge()
        self.preflight.write_text(original.replace("== group: rustdoc ==\n", ""))
        with self.assertRaisesRegex(ValueError, "install preparation"):
            self.merge()
        self.preflight.write_text(original)
        shard = self.logs["restart"]
        shard.write_text(shard.read_text().replace("1 test run: 1 passed", "2 tests run: 2 passed"))
        with self.assertRaisesRegex(ValueError, "nextest summary"):
            self.merge()

    def test_refuses_even_consistent_shard_logs_with_wrong_inventory_or_pin(self):
        self.write_log("install", "indexed", case="extra")
        with self.assertRaisesRegex(ValueError, "missing=.*indexed.*unexpected=.*extra"):
            self.merge()
        for shard in self.logs:
            self.write_log("install", shard, pin="f" * 40)
        with self.assertRaisesRegex(ValueError, "pinned predecessor"):
            self.merge()

    def test_rejects_each_direction_of_inventory_mismatch(self):
        preflight = self.preflight.read_text()
        template = self.logs["indexed"].read_text()
        self.preflight.write_text(
            preflight.replace(
                '"outside": {"ignored": false, "filter-match": {"status": "mismatch"}}',
                '"outside": {"ignored": false, "filter-match": {"status": "matches"}}',
            )
        )
        with self.assertRaisesRegex(ValueError, r"missing=\['fixture outside'\], unexpected=\[\]"):
            self.merge()
        self.preflight.write_text(preflight)
        self.logs["indexed"].write_text(
            template.replace(
                "     Summary [   1.001s] 1 test run: 1 passed",
                "    PASS [   1.001s] fixture extra\n     Summary [   1.001s] 2 tests run: 2 passed",
            )
        )
        with self.assertRaisesRegex(ValueError, r"missing=\[\], unexpected=\['fixture extra'\]"):
            self.merge()

    def test_smoke_uses_unpartitioned_fanout_stamp_but_runs_restart(self):
        path = self.write_log("install-restart-smoke", "restart")
        partitioned = path.read_text()
        path.write_text(
            partitioned.replace("install-restart-smoke restart\n", "install-restart-smoke \n", 1)
        )
        _, names = install.read_log(path, COMMIT, TREE, "install-restart-smoke", "restart")
        self.assertEqual(names, {"fixture restart"})
        path.write_text(partitioned)
        with self.assertRaisesRegex(ValueError, "passing gate"):
            install.read_log(path, COMMIT, TREE, "install-restart-smoke", "restart")

    def test_log_checks_fail_independently(self):
        shard = self.logs["restart"]
        original = shard.read_text()
        summary = "     Summary [   1.001s] 1 test run: 1 passed, 5 skipped\n"
        passing = "    PASS [   1.001s] fixture restart\n"
        for old, new, error in (
            (TREE, "e" * 40, "passing gate"),
            (install.TARGET, "wrong-target", "passing gate"),
            ("FANOUT SUPPLEMENT install 2 0", "FANOUT SUPPLEMENT install 2 1", "passing gate"),
            ("== ok: steps gate passed ==", "", "passing gate"),
            ("== ok:", "== skipped: tests-install ==\n== ok:", "passing gate"),
            ("== ok:", "== failed groups: tests-install ==\n== ok:", "passing gate"),
            (summary, summary * 2, "nextest summary"),
            (
                passing + summary,
                summary.replace("1 test run: 1 passed", "0 tests run: 0 passed"),
                "nextest summary",
            ),
            (
                passing + summary,
                passing * 2 + summary.replace("1 test run: 1 passed", "2 tests run: 2 passed"),
                "duplicate",
            ),
            ("5 skipped", "1 flaky, 5 skipped", "unclean"),
            ("== group: tests-install ==", "== group: tests-parallel ==", "install profile"),
        ):
            with self.subTest(old=old, new=new):
                shard.write_text(original.replace(old, new))
                with self.assertRaisesRegex(ValueError, error):
                    self.merge()

    def test_shard_selectors_own_the_expected_families(self):
        catalog = {
            name: {"filter": f"test(={name})"}
            for name in (
                "restart",
                "predecessor",
                "runner-startup",
                "wire-restart-switch",
                "ledger-retirement",
                "image-residency",
            )
        }
        restart, retirement, indexed = [install.selector(s, catalog) for s in install.SHARDS]
        for name in ("restart", "predecessor", "runner-startup", "wire-restart-switch"):
            term = catalog[name]["filter"]
            self.assertIn(term, restart)
            self.assertIn(term, retirement.split(" & (not")[1])
        for name in ("ledger-retirement", "image-residency"):
            term = catalog[name]["filter"]
            self.assertNotIn(term, restart)
            self.assertIn(term, retirement.split(" & (not")[0])
        self.assertTrue(indexed.startswith("not ("))
        for entry in catalog.values():
            self.assertIn(entry["filter"], indexed)
        with self.assertRaises(ValueError):
            install.selector("unlisted", catalog)
