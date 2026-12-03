"""Classify landing changes that need strict recovery and install checks."""

import argparse
import json
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools/dev"))
import crash_sweep_evidence as evidence  # noqa: E402
import crash_sweep_shards as shards  # noqa: E402

SHARD_COUNT = 5
STOP_CASES = {
    "host_crash_mid_stop",
    "runner_deferred_pending_stop",
    "runner_hold_stop",
    "runner_lease_lapse_reports_foreground",
}

SWEEP_INPUT = re.compile(
    r"^(?:tools/dev/crash[_-]sweep[^/]*\.py$|"
    r"bin/plakd/install-predecessor$|"
    r"bin/plakd/tests/integration/(?:crash_sweep/|host_skeleton/(?:crash|predecessor|restart|runner)/)|"
    r"\.config/(?:install-predecessor|nextest(?:-install)?\.toml)$)"
)
RISK = re.compile(
    r"^(?:bin/plakd/src/(?:host[./]|store[./]|store_cut[./]|"
    r"(?:[^/]+_)?wire[./]|(?:[^/]+/)*[^/]*(?:restart|recovery|lifecycle)[^/]*\.rs$)|"
    r"crates/hosting/plakd-(?:wire-types/|core/src/(?:hosted|orchestration|tree_store|workspace)[./])|"
    r"crates/plakous/src/sessions/(?:store|recovery)[./]|"
    r"crates/core/agent/src/runtime/(?:durable|store)[./]|"
    r"crates/runtimes/runner/(?:src/|Cargo\.toml$))"
)


def classify(paths):
    result = {}
    for path in paths:
        if SWEEP_INPUT.search(path):
            result[path] = "all"
        elif RISK.search(path):
            if re.search(r"/(?:store(?:_cut)?|tree_store|orchestration)[./]", path):
                result[path] = "all"
            else:
                result[path] = "wire" if "wire" in path else "recovery"
    return result


def affected(risks):
    if not risks:
        return []
    assignments = shards.plan(SHARD_COUNT)
    if "all" in risks:
        return list(range(1, len(assignments) + 1))
    names = set(shards.WIRE) | STOP_CASES
    if "recovery" in risks:
        names |= {"host_crash_mid_readopt", "host_handoff_keeps_jobs"}
    return [i for i, group in enumerate(assignments, 1) if names & group]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base")
    parser.add_argument("candidate")
    parser.add_argument("--verify", nargs="+", type=Path, metavar="SHARD_LOG")
    args = parser.parse_args()
    base, candidate = (
        subprocess.check_output(
            ["git", "rev-parse", "--verify", "--end-of-options", f"{rev}^{{commit}}"],
            text=True,
        ).strip()
        for rev in (args.base, args.candidate)
    )
    paths = subprocess.check_output(
        ["git", "diff", "--name-only", "-z", "--no-renames", base, candidate, "--"],
        text=True,
    ).split("\0")
    classified = classify(paths)
    selected = affected(classified.values())
    if args.verify:
        try:
            tree = evidence.tree_id(ROOT, candidate)
            formats = evidence.formats(ROOT, candidate)
            indices = [
                shards.read_shard(
                    path, (candidate, tree, evidence.SHIPPED_TARGET), formats, SHARD_COUNT
                )[0]
                for path in args.verify
            ]
            shards.verify_keys(set(selected), indices, "landing recovery shards")
        except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
            parser.error(str(error))
    print(json.dumps(dict(paths=classified, strict=selected, total=SHARD_COUNT), sort_keys=True))


if __name__ == "__main__":
    main()
