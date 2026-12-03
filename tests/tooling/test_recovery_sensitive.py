from pathlib import Path
import sys
import unittest

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools/gate"))
import recovery_sensitive as recovery  # noqa: E402


class RecoverySensitivityTests(unittest.TestCase):
    def test_normal_changes_do_not_add_supplements(self):
        paths = ["docs/spec/03-orchestration.md", "crates/plakous-model/src/messages.rs"]
        self.assertEqual(recovery.affected(recovery.classify(paths).values()), [])

    def test_restart_and_wire_cover_stop_lease_and_both_wire_families(self):
        paths = [
            "bin/plakd/src/host/child_shutdown.rs",
            "crates/hosting/plakd-wire-types/src/lib.rs",
        ]
        selected = recovery.affected(recovery.classify(paths).values())
        assignments = recovery.shards.plan(recovery.SHARD_COUNT)
        names = set.union(*(assignments[index - 1] for index in selected))
        self.assertLess(len(selected), len(assignments))
        self.assertTrue(recovery.STOP_CASES | recovery.shards.WIRE.keys() <= names)

    def test_store_or_inventory_change_exercises_all_shards(self):
        for path in (
            recovery.shards.INVENTORY_PATH,
            "bin/plakd/src/store_cut/activation.rs",
            "crates/hosting/plakd-core/src/orchestration/mod.rs",
        ):
            with self.subTest(path=path):
                self.assertEqual(
                    recovery.affected(recovery.classify([path]).values()),
                    list(range(1, recovery.SHARD_COUNT + 1)),
                )
