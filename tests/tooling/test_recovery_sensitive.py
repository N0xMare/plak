from pathlib import Path
import sys
import unittest

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools/gate"))
import recovery_sensitive as recovery  # noqa: E402


class RecoverySensitivityTests(unittest.TestCase):
    def test_normal_changes_do_not_add_supplements(self):
        paths = [
            "docs/spec/03-orchestration.md",
            "crates/core/model/src/messages.rs",
            "bin/plakd/src/host/console/pages.rs",
            "bin/plakd/src/host/connection.rs",
            "crates/hosting/plakd-core/src/hosted/agent/template_tools.rs",
            "crates/runtimes/runner/src/metrics.rs",
            "crates/common/image/README.md",
        ]
        self.assertEqual(recovery.classify(paths), {})

    def test_restart_and_wire_cover_stop_lease_and_both_wire_families(self):
        paths = [
            "bin/plakd/src/host/child_shutdown.rs",
            "crates/hosting/plakd-wire-types/src/lib.rs",
        ]
        selected = recovery.affected(
            {area for areas in recovery.classify(paths).values() for area in areas}
        )
        assignments = recovery.shards.plan(recovery.SHARD_COUNT)
        names = set.union(*(assignments[index - 1] for index in selected))
        self.assertLess(len(selected), len(assignments))
        self.assertTrue(recovery.CASES["stop"] | recovery.shards.WIRE.keys() <= names)

    def test_inventory_and_build_inputs_exercise_all_shards(self):
        for path in (
            recovery.shards.INVENTORY_PATH,
            "Cargo.toml",
            "Cargo.lock",
            "bin/plakd/src/test_hooks/runner.rs",
        ):
            with self.subTest(path=path):
                self.assertEqual(
                    recovery.affected(recovery.classify([path])[path]),
                    list(range(1, recovery.SHARD_COUNT + 1)),
                )

    def test_each_high_risk_path_selects_its_own_cases(self):
        for path, area, indices in (
            ("crates/hosting/host-protocol/src/wire/directory.rs", "wire", [2, 4]),
            ("bin/plakd/src/wire_transport.rs", "wire", [2, 4]),
            ("bin/plakd/src/wire_schema/tests.rs", "wire", [2, 4]),
            ("bin/plakd/src/host/console/terminals/tests/rate_wire.rs", "wire", [2, 4]),
            ("bin/plakd/src/commands/runner/status.rs", "stop", [1, 5]),
            ("crates/core/agent/src/session/lease.rs", "stop", [1, 5]),
            ("crates/core/agent/src/lease.rs", "stop", [1, 5]),
            ("bin/plakd/src/commands/session/lifecycle/stop.rs", "restart", [2, 5]),
            ("crates/core/agent/src/recovery_scope.rs", "restart", [2, 5]),
            ("crates/core/agent/src/restore.rs", "restart", [2, 5]),
            ("crates/core/agent/src/runtime/driver/turn/restore.rs", "restart", [2, 5]),
            ("crates/plakous/src/sessions/types/recovery.rs", "restart", [2, 5]),
            ("bin/plakd/tests/integration/host_skeleton/predecessor.rs", "smoke", []),
            ("bin/plakd/src/snapshot_install/archive.rs", "restart", [2, 5]),
            ("bin/plakd/src/carry/reload.rs", "restart", [2, 5]),
            ("bin/plakd/src/store_backup.rs", "store", [3, 4]),
            ("bin/plakd/tests/integration/host_skeleton/retirement.rs", "store", [3, 4]),
            ("bin/plakd/src/commands/session_delete_tests.rs", "store", [3, 4]),
            ("bin/plakd/src/store_cut/activation.rs", "store", [3, 4]),
            ("crates/core/agent/src/runtime/durable/store.rs", "store", [3, 4]),
            ("crates/common/image/src/file.rs", "image", [2, 4]),
            ("crates/plakous/src/packs/process/placement_hold_tests.rs", "image", [2, 4]),
            ("crates/hosting/plakd-core/src/orchestration/tree/recovery.rs", "tree", [1, 5]),
            ("bin/plakd/src/store_cut/evidence.rs", "smoke", []),
            ("bin/plakd/src/store_cut/activation/tests.rs", "smoke", []),
            (".config/nextest.toml", "smoke", []),
            ("tests/harnesses/offline-crash/src/fixture/bindings.rs", "smoke", []),
            ("tests/harnesses/offline-crash/src/lib.rs", "image", [2, 4]),
        ):
            with self.subTest(path=path):
                self.assertEqual(recovery.classify([path]), {path: [area]})
                self.assertEqual(recovery.affected([area]), indices)
