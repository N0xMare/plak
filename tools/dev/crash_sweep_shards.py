"""Plan strict crash-sweep shards and verify their exact coverage."""

import ast
from collections import Counter
import gzip
import hashlib
import json
from pathlib import Path
import re
import time


INVENTORY_PATH = "bin/plakd/tests/integration/crash_sweep/shard_inventory.json"
INVENTORY = Path(__file__).resolve().parents[2] / INVENTORY_PATH
RECEIPT_VERSION = 2
COVERAGE = json.loads(INVENTORY.read_text())
INDEXED = COVERAGE["indexed"]
WIRE = COVERAGE["wire"]
TERMINAL_SHAPES = {
    "runner_hold_poll": "host_skeleton::runner::hold::runner_hold_poll",
    "runner_hold_live_key": "host_skeleton::runner::hold::runner_hold_live_key",
    "runner_hold_not_sent": "host_skeleton::runner::hold::runner_hold_not_sent",
    "runner_hold_stop": "host_skeleton::runner::hold::runner_hold_stop",
    "runner_hold_host_loss": "host_skeleton::runner::hold::runner_hold_host_loss",
    "runner_hold_identity": "host_skeleton::runner::hold::runner_hold_identity",
    "runner_hold_isolation": "host_skeleton::runner::hold::runner_hold_isolation",
    "runner_deferred_pending_stop": "host_skeleton::runner::pending_stop::runner_deferred_bind_finishes_pending_stop_without_redispatch",
    "runner_wake_settled_foreground": "host_skeleton::runner::foreground::runner_wake_settled_foreground",
    "runner_wake_live_foreground": "host_skeleton::runner::foreground::runner_wake_live_foreground",
    "runner_lease_lapse_reports_foreground": "host_skeleton::runner::foreground::runner_lease_lapse_reports_foreground",
    "runner_new_owner_foreground": "host_skeleton::runner::a_foreground_host_cut_stops_at_transfer_and_records_unknown_once",
    "wire_host_restart": "host_skeleton::crash::wire::cuts::wire_host_restart::",
    "wire_host_restart_switch": "host_skeleton::crash::wire::cuts::wire_host_restart_switch::",
}
RUNNERS = TERMINAL_SHAPES.keys() - WIRE.keys()
PASSING_OUTCOMES = {
    "COMPLETED_ONCE",
    "ABANDONED",
    "REQUEUED",
    "NOT_ADMITTED",
    "FENCED",
    "HANDED_OFF",
    "NOT_HANDED_OFF",
    "CONTINUED",
    "HELD",
}


def shard_id(value):
    match = re.fullmatch(r"([1-9][0-9]{0,2})/([1-9][0-9]{0,2})", value)
    if not match:
        raise ValueError("use a 1-based shard index i/n")
    i, n = map(int, match.groups())
    if not 1 <= i <= n <= len(INDEXED):
        raise ValueError(f"require 1 <= i <= n <= {len(INDEXED)}")
    return i, n


def plan(n):
    """Allocate whole shapes in descending work order; break ties by name/index."""
    units = {shape: row["weight"] for shape, row in INDEXED.items()}
    # A wire family keeps its sixteen groups and twin pilots together. These
    # costs only balance work; the coverage sets are independent of them.
    units.update({name: 1 for name in RUNNERS})
    units.update({name: row["weight"] for name, row in WIRE.items()})
    loads, shards = [0] * n, [set() for _ in range(n)]
    for name in sorted(units, key=lambda key: (-units[key], key)):
        i = min(range(n), key=loads.__getitem__)
        shards[i].add(name)
        loads[i] += units[name]
    return shards


def cuts(stores):
    return [
        (store, ordinal)
        for store, count in sorted(stores.items())
        for ordinal in range(1, count + 1)
    ]


def expected_rows(names, coverage=COVERAGE):
    indexed_coverage, wire_coverage = coverage["indexed"], coverage["wire"]
    indexed = {
        (shape, store, ordinal)
        for shape in names & indexed_coverage.keys()
        for store, ordinal in cuts(indexed_coverage[shape]["stores"])
    }
    groups = {
        (family, child, group): set(cuts(stores)[group::8])
        for family in names & wire_coverage.keys()
        for child, stores in enumerate(wire_coverage[family]["stores"])
        for group in range(8)
    }
    return indexed, groups


def verify_keys(expected, actual, label):
    counts = Counter(actual)
    missing = sorted(expected - counts.keys())
    extra = sorted(counts.keys() - expected)
    duplicate = sorted(key for key, count in counts.items() if count > 1)
    if missing or extra or duplicate:
        raise ValueError(
            f"{label}: missing={missing[:8]}, unexpected={extra[:8]}, duplicate={duplicate[:8]}"
        )


def validate(receipt, names):
    indexed, groups = expected_rows(names)
    verify_keys(indexed, (indexed_key(row) for row in receipt["indexed"]), "indexed cuts")
    for row in receipt["indexed"]:
        outcome = row["outcome"].split("{", 1)[0]
        if row["repeat"] != 1 or row["invariants"] is not True or outcome not in PASSING_OUTCOMES:
            raise ValueError(f"strict cut failed: {indexed_key(row)} ({row['outcome']})")
    verify_keys(names & RUNNERS, receipt["runners"], "runner cases")
    validate_wire(receipt["wire"], groups)


def validate_wire(observed, groups):
    verify_keys(groups.keys(), (group_key(item) for item in observed), "wire groups")
    for item in observed:
        key = group_key(item)
        verify_keys(groups[key], ((row["store"], row["cut"]) for row in item["rows"]), str(key))
        for row in item["rows"]:
            if (
                row["shape"] != key[0]
                or row["child"] is not bool(key[1])
                or row["invariants"] is not True
            ):
                raise ValueError(f"wire invariant failed: {key} {row['store']}:{row['cut']}")


def derive_wire_inventory(observed):
    counts = {(family, child): Counter() for family in WIRE for child in (0, 1)}
    for item in observed:
        family, child, _ = group_key(item)
        for row in item["rows"]:
            store = row["store"]
            if store not in {"product", "runtime", "tree"}:
                raise ValueError(f"unknown wire store: {store}")
            counts[family, child][store] += 1
    wire = {
        family: dict(
            config, stores=[dict(sorted(counts[family, child].items())) for child in (0, 1)]
        )
        for family, config in WIRE.items()
    }
    _, groups = expected_rows(WIRE.keys(), {"indexed": {}, "wire": wire})
    if any(not cuts for cuts in groups.values()):
        raise ValueError("empty wire restart group")
    validate_wire(observed, groups)
    return wire


def wire_signatures(observed):
    """Review metadata, separate from the strict coverage pin."""
    signatures = {}
    for item in observed:
        family, child, _ = group_key(item)
        stores = signatures.setdefault(family, [{}, {}])[child]
        for row in item["rows"]:
            store, ordinal = row["store"], row["cut"]
            (label,) = [
                label
                for scope, index, label, _ in row["signature"]
                if (scope, index) == (store, ordinal)
            ]
            counters = stores.setdefault(store, {"labels": Counter(), "tables": Counter()})
            counters["labels"][label] += 1
            counters["tables"].update(row["tables"])
    return signatures


def wire_inventory_diff(old, new):
    before = old.get("wire_signatures", {})
    for family, config in sorted(new["wire"].items()):
        for child, current in enumerate(config["stores"]):
            previous = old["wire"][family]["stores"][child]
            prior = before.get(family, [{}, {}])[child]
            present = new["wire_signatures"][family][child]
            yield (
                f"{family} child={str(bool(child)).lower()}: "
                f"{sum(previous.values())} -> {sum(current.values())} cuts"
            )
            for store in sorted(previous.keys() | current.keys()):
                yield f"  {store}: {previous.get(store, 0)} -> {current.get(store, 0)}"
                for kind in ("labels", "tables"):
                    new_counts = present.get(store, {}).get(kind, {})
                    if store not in prior and store in previous:
                        yield f"    {kind}: no prior signature; observed {dict(sorted(new_counts.items()))}"
                        continue
                    old_counts = prior.get(store, {}).get(kind, {})
                    changes = [
                        f"{name} {old_counts.get(name, 0)} -> {new_counts.get(name, 0)}"
                        for name in sorted(old_counts.keys() | new_counts.keys())
                        if old_counts.get(name, 0) != new_counts.get(name, 0)
                    ]
                    yield f"    {kind}: " + (", ".join(changes) if changes else "unchanged")


def indexed_key(row):
    return row["shape"], row["store"], row["store_ordinal"]


def group_key(item):
    return item["family"], item["child"], item["group"]


def fingerprint(coverage=COVERAGE, terminals=TERMINAL_SHAPES):
    recorded = [coverage["indexed"], coverage["wire"], terminals]
    return hashlib.sha256(json.dumps(recorded, sort_keys=True).encode()).hexdigest()


def expected_summary(blob):
    coverage = json.loads(blob(INVENTORY_PATH))
    module = ast.parse(blob("tools/dev/crash_sweep_shards.py"))
    (terminals,) = [
        ast.literal_eval(node.value)
        for node in module.body
        if isinstance(node, ast.Assign)
        and any(
            isinstance(target, ast.Name) and target.id == "TERMINAL_SHAPES"
            for target in node.targets
        )
    ]
    indexed, wire = expected_rows(coverage["indexed"].keys() | terminals.keys(), coverage)
    runners = sorted(terminals.keys() - coverage["wire"].keys())
    return dict(
        inventory=fingerprint(coverage, terminals),
        indexed_cuts=len(indexed),
        indexed_shapes=len({shape for shape, _, _ in indexed}),
        runner_cases=len(runners),
        runners=runners,
        wire_groups=len(wire),
        wire_invariant_rows=sum(map(len, wire.values())),
    )


def passed_report(receipt, kind, shards):
    indexed, runners, wire = (receipt[key] for key in ("indexed", "runners", "wire"))
    identity = {key: receipt[key] for key in ("commit", "tree", "target", "inventory", "formats")}
    return dict(
        identity,
        receipt_version=RECEIPT_VERSION,
        kind=kind,
        passed_at=receipt["passed_at"],
        shards=shards,
        runners=sorted(runners),
        indexed_cuts=len(indexed),
        indexed_shapes=len({row["shape"] for row in indexed}),
        runner_cases=len(runners),
        wire_groups=len(wire),
        wire_invariant_rows=sum(len(item["rows"]) for item in wire),
    )


def read_shard(path, identity, formats, total):
    with gzip.open(path, "rt", encoding="utf-8") as stream:
        receipt = json.load(stream)
    i, n = shard_id(receipt["shard"])
    if total != n:
        raise ValueError(
            f"{path}: need all {n} receipts for a full merge, expected shard total {total}"
        )
    current = receipt["commit"], receipt["tree"], receipt["target"]
    if current != identity:
        raise ValueError(f"{path}: sweep identity does not match expected commit/tree/target")
    if receipt["inventory"] != fingerprint():
        raise ValueError(f"{path}: sweep inventory fingerprint mismatch")
    if receipt["formats"] != formats:
        raise ValueError(f"{path}: stored format identities do not match expected commit")
    completed = receipt["passed_at"]
    if type(completed) is not int or not 0 < completed <= int(time.time()):
        raise ValueError(f"{path}: invalid shard completion time")
    validate(receipt, plan(n)[i - 1])
    return i, receipt


def merge(paths, output, *, commit, tree, target, formats, before_publish):
    indexed, runners, wire = [], [], []
    indices, completions = [], []
    n = len(paths)
    for path in paths:
        i, receipt = read_shard(path, (commit, tree, target), formats, n)
        indices.append(i)
        completions.append(receipt["passed_at"])
        indexed.extend(receipt["indexed"])
        runners.extend(receipt["runners"])
        wire.extend(receipt["wire"])
    verify_keys(set(range(1, n + 1)), indices, "shard receipts")
    before_publish()
    output.mkdir(parents=True)
    write_rows(output / "sweep.jsonl", sorted(indexed, key=indexed_key))
    write_rows(
        output / "wire.jsonl",
        (
            dict(row, group=item["group"])
            for item in sorted(wire, key=group_key)
            for row in sorted(item["rows"], key=lambda row: (row["store"], row["cut"]))
        ),
    )
    report = passed_report(
        dict(
            commit=commit,
            tree=tree,
            target=target,
            inventory=fingerprint(),
            formats=formats,
            passed_at=min(completions),
            indexed=indexed,
            runners=runners,
            wire=wire,
        ),
        "merged",
        n,
    )
    return report


def write_rows(path, rows):
    with path.open("w", encoding="utf-8") as stream:
        for row in rows:
            stream.write(json.dumps(row, sort_keys=True) + "\n")
