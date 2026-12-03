from pathlib import Path
import sys
import unittest
from contextlib import redirect_stderr
from io import StringIO
from unittest.mock import patch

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

    def test_reviewed_recovery_paths_are_enrolled(self):
        for area, paths in {
            "restart": [
                "crates/hosting/plakd-core/src/hosted/runtime/host_loop/recover/tests.rs",
                "crates/hosting/plakd-core/src/hosted/runtime/reopen.rs",
                "crates/hosting/plakd-core/src/hosted/runtime/recover_tests.rs",
                "bin/plakd/tests/integration/host_skeleton/restart.rs",
                "bin/plakd/tests/integration/host_skeleton/reload.rs",
                "bin/plakd/tests/integration/host_skeleton/bridge.rs",
                "crates/hosting/plakd-core/src/hosted/agent/recovery/tests/live_lease.rs",
                "crates/hosting/plakd-core/src/hosted/driver/reopen/tests.rs",
                "crates/hosting/plakd-core/src/hosted/agent/children/reopen.rs",
                "crates/core/agent/src/runtime/durable/code_cell_recovery_tests.rs",
                "crates/core/agent/src/runtime/durable/bootstrap.rs",
            ],
            "wire": [
                "crates/hosting/plakd-core/src/hosted/host_service/wire/host/admission.rs",
                "crates/hosting/host-protocol/src/wire_identity_goldens.rs",
            ],
            "stop": [
                "crates/hosting/plakd-core/src/hosted/runtime/host_loop/stop.rs",
                "crates/hosting/plakd-core/src/hosted/runtime/host_loop/release/tests.rs",
                "crates/hosting/plakd-core/src/hosted/runtime/dormant_stop.rs",
                "crates/hosting/plakd-core/src/hosted/runtime/idle_release_tests.rs",
                "crates/runtimes/runner/src/custody.rs",
                "crates/runtimes/runner/src/journal.rs",
                "crates/runtimes/runner/src/service/workspace_restart_tests.rs",
                "bin/plakd/src/host/sessions/lifecycle.rs",
                "bin/plakd/src/host/sessions/pending_stop_tests/scan_timing.rs",
            ],
            "store": [
                "crates/core/agent/src/runtime/checkpoint/io.rs",
                "crates/core/agent/src/checkpoint_bundle/codec.rs",
                "bin/plakd/src/host/store_revisions.rs",
            ],
            "tree": ["crates/hosting/plakd-core/src/tree_store.rs"],
            "image": [
                "crates/hosting/plakd-core/src/hosted/agent/residency.rs",
                "crates/hosting/plakd-core/src/hosted/agent/park/tests.rs",
            ],
        }.items():
            for path in paths:
                with self.subTest(path=path):
                    self.assertEqual(recovery.classify([path]), {path: [area]})
                    self.assertTrue(recovery.affected([area]))

    def test_unmapped_case_fails_closed(self):
        with (
            patch.dict(recovery.CASES, wire={"not_a_sweep_case"}),
            self.assertRaisesRegex(ValueError, "unmapped recovery cases: .*not_a_sweep_case"),
        ):
            recovery.affected(["wire"])

    def test_main_verification_cannot_override_candidate_shards_with_a_subset(self):
        stderr = StringIO()
        argv = ["classifier", "base", "candidate", "--require-shards", "2", "--verify", "shard"]
        with (
            patch.object(sys, "argv", argv),
            patch.object(
                recovery.subprocess,
                "check_output",
                side_effect=["base", "candidate", "bin/plakd/src/wire_transport.rs\0"],
            ),
            patch.object(recovery.evidence, "tree_id", return_value="tree"),
            patch.object(recovery.evidence, "formats", return_value={}),
            patch.object(recovery.shards, "read_shard", return_value=(2, {})),
            redirect_stderr(stderr),
            self.assertRaises(SystemExit) as refusal,
        ):
            recovery.main()
        self.assertEqual(refusal.exception.code, 2)
        self.assertIn("cannot weaken candidate coverage", stderr.getvalue())
