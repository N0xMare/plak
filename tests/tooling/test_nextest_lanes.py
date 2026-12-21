"""The nextest lane profiles partition the offline suite.

`.config/nextest.toml` defines the serial and core durability filters.
The install families live in the install catalog. The generated offline
filter excludes exactly their union.
"""

from __future__ import annotations

from collections.abc import Callable
from functools import cache
import json
import os
import re
import subprocess
import sys
import tempfile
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


def _strip_outer_parens(text: str) -> str:
    text = text.strip()
    while text.startswith("(") and text.endswith(")"):
        depth = 0
        in_regex = False
        escaped = False
        wraps_whole = True
        for index, ch in enumerate(text):
            if in_regex:
                if escaped:
                    escaped = False
                elif ch == "\\":
                    escaped = True
                elif ch == "/":
                    in_regex = False
                continue
            if ch == "/":
                in_regex = True
            elif ch == "(":
                depth += 1
            elif ch == ")":
                depth -= 1
                if depth == 0 and index != len(text) - 1:
                    wraps_whole = False
                    break
        if not wraps_whole or depth != 0:
            break
        text = text[1:-1].strip()
    return text


def split_or_clauses(expression: str) -> list[str]:
    """Split a nextest filterset expression on top-level union (`|`) operators."""
    text = _strip_outer_parens(expression)
    clauses: list[str] = []
    start = 0
    depth = 0
    in_regex = False
    escaped = False
    for index, ch in enumerate(text):
        if in_regex:
            if escaped:
                escaped = False
            elif ch == "\\":
                escaped = True
            elif ch == "/":
                in_regex = False
            continue
        if ch == "/":
            in_regex = True
        elif ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
        elif ch == "|" and depth == 0:
            clause = _strip_outer_parens(text[start:index])
            if clause:
                clauses.append(clause)
            start = index + 1
    tail = _strip_outer_parens(text[start:])
    if tail:
        clauses.append(tail)
    return clauses


def match_simple_test_clause(
    clause: str, tests: set[tuple[str, str]]
) -> set[tuple[str, str]] | None:
    """Match a standalone `test(...)` predicate against a compiled test set, or None."""
    match = re.fullmatch(r"test\(([^()]+)\)", clause.strip())
    if not match:
        return None
    matcher = match.group(1).strip()
    if matcher.startswith("="):
        target = matcher[1:]
        return {case for case in tests if case[1] == target}
    if matcher.startswith("/") and matcher.endswith("/") and len(matcher) >= 2:
        pattern = re.compile(matcher[1:-1])
        return {case for case in tests if pattern.search(case[1])}
    if any(token in matcher for token in (" ", "\t", "|", "&")):
        return None
    return {case for case in tests if matcher in case[1]}


def stale_clauses(
    clauses: list[str], matches_for: Callable[[str], set[tuple[str, str]]]
) -> list[str]:
    return [clause for clause in clauses if not matches_for(clause)]


def _parse_suites(payload: bytes) -> set[tuple[str, str]]:
    suites = json.loads(payload)["rust-suites"]
    return {
        (binary, name)
        for binary, suite in suites.items()
        for name, case in suite["testcases"].items()
        if case["filter-match"]["status"] == "matches"
    }


def _inventory_metadata(directory: Path) -> tuple[Path, Path]:
    cargo_meta = directory / "cargo-metadata.json"
    binaries_meta = directory / "binaries-metadata.json"
    cargo_meta.write_bytes(
        subprocess.check_output(
            ["cargo", "metadata", "--format-version", "1", "--offline", "--locked"],
            cwd=ROOT,
        )
    )
    command = [
        "cargo",
        "nextest",
        "list",
        "--workspace",
        "--all-features",
        "--locked",
        "--list-type",
        "binaries-only",
        "--message-format",
        "json",
    ]
    if target := os.environ.get("CARGO_BUILD_TARGET"):
        command.extend(["--target", target])
    binaries_meta.write_bytes(subprocess.check_output(command, cwd=ROOT))
    return cargo_meta, binaries_meta


def inventory(
    profile: str,
    *filters: str,
    metadata: tuple[Path, Path] | None = None,
) -> set[tuple[str, str]]:
    if metadata is not None:
        cargo_meta, binaries_meta = metadata
        command = [
            "cargo",
            "nextest",
            "list",
            "--cargo-metadata",
            str(cargo_meta),
            "--binaries-metadata",
            str(binaries_meta),
            "--message-format",
            "json",
            "--profile",
            profile,
            *filters,
        ]
    else:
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
    return _parse_suites(subprocess.check_output(command, cwd=ROOT))


class NextestLaneTests(unittest.TestCase):
    @unittest.skipUnless(os.environ.get("PLAK_GATE_INVENTORY"), "requires gate test build")
    def test_compiled_partition_and_required_witnesses(self):
        with tempfile.TemporaryDirectory() as directory:
            metadata = _inventory_metadata(Path(directory))
            all_tests = inventory("default", "--ignore-default-filter", metadata=metadata)
            seen = set()
            lanes = {}
            for profile in ("offline", *SPECIAL_LANES):
                tests = lanes[profile] = inventory(profile, metadata=metadata)
                self.assertTrue(tests, profile)
                self.assertFalse(seen & tests, seen & tests)
                seen.update(tests)
            self.assertSetEqual(seen, all_tests)

            if sys.platform.startswith("linux"):
                for profile in SPECIAL_LANES:
                    lane_all = inventory(profile, "--run-ignored", "all", metadata=metadata)
                    clauses = split_or_clauses(profiles()[profile]["default-filter"])
                    self.assertTrue(clauses, profile)

                    def _match_lane(clause: str, lane: str = profile, pool=lane_all):
                        matched = match_simple_test_clause(clause, pool)
                        if matched is not None:
                            return matched
                        return inventory(
                            lane, "--run-ignored", "all", "-E", clause, metadata=metadata
                        )

                    self.assertEqual(
                        stale_clauses(clauses, _match_lane),
                        [],
                        f"stale predicate(s) in profile.{profile}",
                    )

            soak = inventory(
                "serial",
                "--run-ignored",
                "only",
                "-E",
                "test(ledger_retirement_5000_)",
                metadata=metadata,
            )
            self.assertIn(
                (
                    "plakous-agent",
                    "runtime::durable::tests::ledger_retirement::ledger_retirement_5000_direct_batch_calls",
                ),
                soak,
            )

            mac, serial = (ROOT / "tools/gate/mac-selection.filter").read_text().split("# serial")
            mac_lines = [
                line.strip()
                for line in mac.splitlines()
                if line.strip() and not line.strip().startswith("#")
            ]
            serial_lines = [
                line.strip()
                for line in serial.splitlines()
                if line.strip() and not line.strip().startswith("#")
            ]
            self.assertEqual(
                stale_clauses(
                    mac_lines,
                    lambda clause: (
                        inventory(
                            "offline", "--run-ignored", "all", "-E", clause, metadata=metadata
                        )
                        | inventory(
                            "durability", "--run-ignored", "all", "-E", clause, metadata=metadata
                        )
                    ),
                ),
                [],
                "stale clause(s) in mac-selection.filter (parallel/durability)",
            )
            self.assertEqual(
                stale_clauses(
                    serial_lines,
                    lambda clause: inventory(
                        "serial", "--run-ignored", "all", "-E", clause, metadata=metadata
                    ),
                ),
                [],
                "stale clause(s) in mac-selection.filter (serial)",
            )

            for profile in ("offline", "durability", "serial"):
                section_lines = serial_lines if profile == "serial" else mac_lines
                scope = " | ".join(section_lines)
                selected = inventory(profile, "-E", scope, metadata=metadata)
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
                self.assertIn(
                    ("plakous-offline-crash-harness::crash_matrix_routes", name), durability
                )

    def test_clause_witness_check_catches_stale_selector(self) -> None:
        serial_clauses = split_or_clauses(profiles()["serial"]["default-filter"])
        target = "test(the_session_limit_fits_a_256_descriptor_soft_limit)"
        self.assertIn(target, serial_clauses)
        sample = {("plakous-tools", "the_session_limit_fits_a_256_descriptor_soft_limit")}
        self.assertEqual(
            stale_clauses(
                [target], lambda clause: match_simple_test_clause(clause, sample) or set()
            ),
            [],
        )
        stale = "test(the_session_limit_fits_a_stale_selector)"
        self.assertEqual(
            stale_clauses(
                [stale], lambda clause: match_simple_test_clause(clause, sample) or set()
            ),
            [stale],
        )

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
