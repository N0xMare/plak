"""A strict shard union needs the exact cuts and independent campaigns."""

from collections import Counter
import gzip
import json
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools/dev"))
import crash_sweep_shards as sweep  # noqa: E402

COMMIT = "a" * 40
TREE = "b" * 40
TARGET = "x86_64-unknown-linux-musl"
FORMATS = {"state_key": "r1.e2.p3.t4"}


def receipt(i, n):
    names = sweep.plan(n)[i - 1]
    indexed, groups = sweep.expected_rows(names)
    return {
        "shard": f"{i}/{n}",
        "commit": COMMIT,
        "tree": TREE,
        "target": TARGET,
        "inventory": sweep.fingerprint(),
        "formats": FORMATS,
        "passed_at": 100 + i,
        "indexed": [
            dict(
                shape=shape,
                store=store,
                store_ordinal=cut,
                repeat=1,
                outcome="COMPLETED_ONCE",
                invariants=True,
            )
            for shape, store, cut in sorted(indexed)
        ],
        "runners": sorted(names & sweep.RUNNERS),
        "wire": [
            dict(
                family=family,
                child=child,
                group=group,
                rows=[
                    dict(shape=family, child=bool(child), store=store, cut=cut, invariants=True)
                    for store, cut in sorted(rows)
                ],
            )
            for (family, child, group), rows in sorted(groups.items())
        ],
    }


def merge(rows, directory):
    paths = []
    for i, row in enumerate(rows):
        path = directory / f"{i}.json.gz"
        with gzip.open(path, "wt", encoding="utf-8") as stream:
            json.dump(row, stream)
        paths.append(path)
    return sweep.merge(
        paths,
        directory / "merged",
        commit=COMMIT,
        tree=TREE,
        target=TARGET,
        formats=FORMATS,
        before_publish=lambda: None,
    )


class StrictSweepShardTests(unittest.TestCase):
    def test_wire_inventory_review_names_removed_cuts_labels_and_tables(self):
        family = "wire_host_restart"
        groups = [
            dict(
                family=family,
                child=0,
                group=0,
                rows=[
                    dict(
                        store="product",
                        cut=1,
                        signature=[["product", 1, "unlabelled", None]],
                        tables=["sessions"],
                    )
                ],
            )
        ]
        old = {
            "wire": {family: {"stores": [{"product": 2}, {}]}},
            "wire_signatures": {
                family: [
                    {
                        "product": {
                            "labels": {"unlabelled": 1, "stop": 1},
                            "tables": {"sessions": 2, "intents": 1},
                        }
                    },
                    {},
                ]
            },
        }
        new = {
            "wire": {family: {"stores": [{"product": 1}, {}]}},
            "wire_signatures": sweep.wire_signatures(groups),
        }
        new["wire_signatures"][family][1] = {}
        self.assertEqual(
            list(sweep.wire_inventory_diff(old, new))[:4],
            [
                "wire_host_restart child=false: 2 -> 1 cuts",
                "  product: 2 -> 1",
                "    labels: stop 1 -> 0",
                "    tables: intents 1 -> 0, sessions 2 -> 1",
            ],
        )

    def test_each_shape_and_terminal_campaign_is_owned_once(self):
        for n in (1, 2, 5, 7, len(sweep.INDEXED)):
            with self.subTest(shards=n):
                plan = sweep.plan(n)
                self.assertEqual(plan, sweep.plan(n))
                self.assertTrue(all(plan))
                self.assertEqual(
                    Counter(name for names in plan for name in names),
                    Counter(set(sweep.INDEXED) | set(sweep.TERMINAL_SHAPES)),
                )
                self.assertEqual(sum(len(sweep.expected_rows(names)[0]) for names in plan), 2111)

    def test_merge_is_order_independent_and_preserves_invariant_rows(self):
        rows = [receipt(i, 5) for i in (4, 3, 1, 5, 2)]
        wire_count = sum(len(group["rows"]) for row in rows for group in row["wire"])
        with tempfile.TemporaryDirectory() as scratch:
            directory = Path(scratch)
            counts = merge(rows, directory)
            self.assertEqual(counts["indexed_cuts"], 2111)
            self.assertEqual(counts["indexed_shapes"], 50)
            self.assertEqual(counts["runner_cases"], 12)
            self.assertEqual(counts["wire_groups"], 32)
            self.assertEqual(counts["wire_invariant_rows"], wire_count)
            self.assertEqual(counts["passed_at"], 101)
            self.assertEqual(len((directory / "merged/sweep.jsonl").read_text().splitlines()), 2111)
            self.assertEqual(
                len((directory / "merged/wire.jsonl").read_text().splitlines()), wire_count
            )

    def test_wire_inventory_refresh_requires_exact_complete_passing_groups(self):
        observed = [
            dict(
                family=family,
                child=child,
                group=group,
                rows=[
                    dict(shape=family, child=bool(child), store=store, cut=cut, invariants=True)
                    for store, cut in [("product", group + 1), ("runtime", group + 1)]
                ],
            )
            for family in sweep.WIRE
            for child in (0, 1)
            for group in range(8)
        ]
        updated = sweep.derive_wire_inventory(observed)
        for family, config in updated.items():
            self.assertEqual(config["weight"], sweep.WIRE[family]["weight"])
            self.assertEqual(config["stores"], [{"product": 8, "runtime": 8}] * 2)
        with self.assertRaisesRegex(ValueError, "wire groups"):
            sweep.derive_wire_inventory(observed[:-1])
        observed[0]["rows"][0]["cut"] = 2
        with self.assertRaisesRegex(ValueError, "missing="):
            sweep.derive_wire_inventory(observed)
        observed[0]["rows"][0].update(cut=1, invariants=False)
        with self.assertRaisesRegex(ValueError, "wire invariant failed"):
            sweep.derive_wire_inventory(observed)

    def test_missing_duplicate_or_mixed_shards_do_not_yield_evidence(self):
        first, second = receipt(1, 2), receipt(2, 2)
        for rows, message in (
            ([first], "need all 2 receipts"),
            ([first, first], "shard receipts"),
            ([first, receipt(2, 3)], "need all 3 receipts"),
            ([first, dict(second, tree="c" * 40)], "sweep identity"),
            ([dict(row, commit="c" * 40) for row in (first, second)], "sweep identity"),
            (
                [dict(row, target="aarch64-apple-darwin") for row in (first, second)],
                "sweep identity",
            ),
            ([first, dict(second, inventory="stale")], "fingerprint mismatch"),
            ([first, dict(second, formats={})], "stored format identities"),
            ([first, dict(second, passed_at=True)], "invalid shard completion time"),
            ([first, dict(second, passed_at=10**12)], "invalid shard completion time"),
        ):
            with self.subTest(error=message), tempfile.TemporaryDirectory() as scratch:
                with self.assertRaisesRegex(ValueError, message):
                    merge(rows, Path(scratch))
                self.assertFalse((Path(scratch) / "merged").exists())

    def test_missing_cases_and_rows_or_failed_invariants_refuse_merge(self):
        damages = (
            ("indexed cuts", lambda row: row["indexed"].pop()),
            ("indexed cuts", lambda row: row["indexed"].append(row["indexed"][0])),
            ("strict cut failed", lambda row: row["indexed"][0].update(invariants=False)),
            ("strict cut failed", lambda row: row["indexed"][0].update(outcome="REFUSED{known}")),
            ("runner cases", lambda row: row["runners"].pop()),
            ("wire groups", lambda row: row["wire"].pop()),
            ("missing=", lambda row: row["wire"][0]["rows"].pop()),
            ("unexpected=", lambda row: row["wire"][0]["rows"][0].update(cut=100)),
            (
                "wire invariant failed",
                lambda row: row["wire"][0]["rows"][0].update(invariants=False),
            ),
        )
        for message, corrupt in damages:
            with self.subTest(error=message), tempfile.TemporaryDirectory() as scratch:
                row = receipt(1, 1)
                corrupt(row)
                with self.assertRaisesRegex(ValueError, message):
                    merge([row], Path(scratch))
