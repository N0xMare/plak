"""The nextest lane profiles partition the offline suite.

`.config/nextest.toml` defines the serial and core durability filters.
The install families live in the install catalog. The generated offline
filter excludes exactly their union.
"""

from __future__ import annotations

from functools import cache
import json
import os
import subprocess
import sys
import tomllib
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
CONFIG = ROOT / ".config/nextest.toml"
sys.path.insert(0, str(ROOT / "tools/gate"))
from nextest_layout import SPECIAL_LANES, install_catalog, sync_membership


@cache
def profiles() -> dict:
    with CONFIG.open("rb") as handle:
        return tomllib.load(handle)["profile"]


def inventory(profile: str, *filters: str) -> set[tuple[str, str]]:
    command = [
        "cargo",
        "nextest",
        "list",
        "--workspace",
        "--all-features",
        "--locked",
        "--message-format",
        "json",
        "--profile",
        profile,
        *filters,
    ]
    if target := os.environ.get("CARGO_BUILD_TARGET"):
        command.extend(["--target", target])
    suites = json.loads(subprocess.check_output(command, cwd=ROOT))["rust-suites"]
    return {
        (binary, name)
        for binary, suite in suites.items()
        for name, case in suite["testcases"].items()
        if case["filter-match"]["status"] == "matches"
    }


class NextestLaneTests(unittest.TestCase):
    @unittest.skipUnless(os.environ.get("PLAK_GATE_INVENTORY"), "requires gate test build")
    def test_compiled_partition_and_required_witnesses(self):
        all_tests = inventory("default", "--ignore-default-filter")
        seen = set()
        lanes = {}
        for profile in ("offline", *SPECIAL_LANES):
            tests = lanes[profile] = inventory(profile)
            self.assertTrue(tests, profile)
            self.assertFalse(seen & tests, seen & tests)
            seen.update(tests)
        self.assertSetEqual(seen, all_tests)
        soak = inventory("serial", "--run-ignored", "only", "-E", "test(ledger_retirement_5000_)")
        self.assertIn(
            (
                "plakous-agent",
                "runtime::durable::tests::ledger_retirement::ledger_retirement_5000_direct_batch_calls",
            ),
            soak,
        )

        mac, serial = (ROOT / "tools/gate/mac-selection.filter").read_text().split("# serial")
        for profile in ("offline", "durability", "serial"):
            section = serial if profile == "serial" else mac
            scope = " | ".join(
                line for line in section.splitlines() if line and not line.startswith("#")
            )
            selected = inventory(profile, "-E", scope)
            self.assertTrue(selected, profile)
            if profile != "serial":
                gateway = {
                    case for case in lanes[profile] if case[0] == "plakous-providers::gateway"
                }
                self.assertTrue(gateway, profile)
                self.assertFalse(gateway - selected)
        durability = lanes["durability"]
        self.assertIn(
            (
                "plakous-providers::gateway",
                "gateway::durability::gateway_killed_mid_stream_is_may_have_transmitted_without_replay",
            ),
            durability,
        )
        for name in (
            "direct_route_reopens_at_turn_and_effect_boundaries",
            "parallel_effect_claims_publish_as_one_crash_fence",
            "a_cut_inside_a_running_process_session_is_abandoned_and_the_orphan_is_reported",
            "clipped_growth_survives_reopen_without_replaying_the_effect",
            "an_interrupted_paid_fold_reopens_the_source_without_redispatch",
            "a_cut_inside_an_effect_decision_frame_has_one_contract",
        ):
            self.assertIn(("plakous-offline-crash-harness::crash_matrix_routes", name), durability)

    def test_generated_offline_exclusion_partitions_the_suite(self) -> None:
        source, catalog = CONFIG.read_text(), install_catalog(CONFIG)
        self.assertEqual(source, sync_membership(source, catalog), "run nextest_layout.py --sync")

    def test_lane_profiles_keep_reviewed_thread_counts_and_budget_timeout(self) -> None:
        self.assertEqual(profiles()["serial"]["test-threads"], 4)
        self.assertEqual(profiles()["durability"]["test-threads"], 16)
        self.assertEqual(profiles()["install"]["test-threads"], 16)
        for name in SPECIAL_LANES:
            profile = profiles()[name]
            self.assertEqual(profile["slow-timeout"], {"period": "240s", "terminate-after": 2})

        def no_retry_setting(value):
            if isinstance(value, dict):
                self.assertNotIn("retries", value)
                for nested in value.values():
                    no_retry_setting(nested)
            elif isinstance(value, list):
                for nested in value:
                    no_retry_setting(nested)

        no_retry_setting(tomllib.loads(CONFIG.read_text()))

    def test_isolated_install_families_take_the_whole_pool(self) -> None:
        (isolated,) = profiles()["install"]["overrides"]
        self.assertEqual(isolated["threads-required"], "num-test-threads")
        self.assertEqual(isolated["priority"], -50)
        families = [row for row in install_catalog().values() if row.get("isolated")]
        self.assertTrue(families)
        for row in families:
            self.assertIn(row["filter"].strip(), isolated["filter"])
        for name in SPECIAL_LANES:
            for override in profiles()[name].get("overrides", []):
                self.assertLessEqual(-100, override.get("priority", 0))
                self.assertLessEqual(override.get("priority", 0), 100)
