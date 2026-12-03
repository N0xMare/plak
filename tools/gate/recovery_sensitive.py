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
CASES = {
    "wire": set(shards.WIRE),
    "stop": {"host_crash_mid_stop", "runner_hold_stop", "runner_lease_lapse_reports_foreground"},
    "restart": {"host_crash_mid_readopt", "handoff_resume"},
    "store": {"ledger_retirement_closed_cells", "wire_host_restart"},
    "tree": {"tree_child_submit_adopt", "tree_conflict_resolver"},
    "image": {"image_residency_admission", "image_residency_continue"},
}
PATHS = {
    "all": r"(?:Cargo\.(?:lock|toml)$|tools/dev/crash[_-]sweep[^/]*\.py$|"
    r"bin/plakd/(?:src/test_hooks[./]|tests/integration/crash_sweep/shard_inventory\.json$))",
    "smoke": r"(?:\.config/(?:nextest(?:-install)?\.toml|install-predecessor)$|"
    r"bin/plakd/(?:(?:install-predecessor|store-cut-source)$|src/(?:store_cut/(?:activation/|(?:artifacts|evidence|identities|tests)[./])|"
    r"store/(?:views|directory(?:_projection)?|acknowledgements|tests)[./])|"
    r"tests/integration/(?:crash_sweep/|host_skeleton/predecessor[./]))|"
    r"tests/harnesses/offline-crash/(?:tests/|src/fixture/))",
    "wire": r"(?:crates/hosting/(?:host-protocol/src/(?:wire|wire_identity_goldens)[./]|plakd-wire-types/|"
    r"plakd-core/src/hosted/host_service/wire[./])|"
    r"bin/plakd/(?:src/(?:agent_wire|draft_wire|wire_schema|wire_transport|host/protocol_\d+|"
    r"host/console/terminals/tests/rate_wire)[./]|"
    r"tests/integration/host_skeleton/crash/wire[./]))",
    "stop": r"(?:bin/plakd/(?:src/(?:commands/runner[./]|terminal_registry/tests[./]|"
    r"host/(?:child_shutdown|lifecycle|idle|sessions/(?:lifecycle|pending_stop_tests))[./])|"
    r"tests/integration/host_skeleton/runner[./])|crates/hosting/plakd-core/src/hosted/(?:runner_adoption|"
    r"runtime/(?:host_loop/(?:stop|release)|dormant_stop|idle_release_tests))[./]|"
    r"crates/runtimes/runner/src/(?:lease|recovery|host|adoption|lifecycle|custody|journal|service/workspace_restart_tests)[./]|"
    r"crates/core/agent/src/(?:(?:session/)?lease|runtime/durable/lease)[^/]*[./])",
    "restart": r"(?:bin/plakd/(?:src/(?:host/(?:startup|requested_reload|starter|legacy_upgrade|"
    r"lock|wake|restart|recovery)[./]|commands/(?:session/(?:lifecycle|recovery)|reload_rehearsal)[./]|"
    r"(?:carry/|shell/)?reload[^/]*[./]|snapshot_install[./])|"
    r"tests/integration/(?:host_skeleton/(?:restart|reload|bridge)[./]|reload_rehearsal[./]))|"
    r"crates/(?:core/agent/src/(?:recovery_scope[./]|restore[./]|runtime/(?:driver/turn/restore[./]|"
    r"durable/(?!store[./]|lease[^/]*[./])[^/]+\.rs$))|plakous/src/sessions/(?:types/)?recovery[./]|"
    r"hosting/plakd-core/src/hosted/(?:agent/(?:recovery[./]|children/reopen(?:[._/]))|driver/reopen[./]|"
    r"runtime/(?:host_loop/recover|reopen|recover_tests)[./])))",
    "store": r"(?:bin/plakd/(?:src/(?:store\.(?:rs)$|store/(?!views[./]|directory(?:_projection)?[./]|"
    r"acknowledgements[./]|tests[./])|store_cut(?:\.rs$|/(?:activation\.rs$|settled[./]))|"
    r"(?:store_backup|host/store_revisions|commands/session_delete_tests)[./])|"
    r"tests/integration/host_skeleton/retirement[./])|"
    r"crates/(?:plakous/src/sessions/store[./]|core/agent/src/(?:store|session/store|checkpoint_bundle|runtime/(?:durable/store|checkpoint))[./]))",
    "tree": r"crates/hosting/plakd-core/src/(?:orchestration(?:\.rs$|/(?:mod\.rs$|(?:tree|hub|tools)[./]))|tree_store[./])",
    "image": r"(?:crates/common/image/(?:src/|Cargo\.toml$)|tests/harnesses/offline-crash/src/(?!fixture/)|"
    r"crates/(?:core/agent/src/runtime/durable/tests/placement_hold|plakous/src/packs/process/placement_hold_tests)[./]|"
    r"crates/hosting/plakd-core/src/hosted/agent/(?:residency|park)[./])",
}


def classify(paths):
    result = {}
    for path in paths:
        if areas := [area for area, pattern in PATHS.items() if re.match(pattern, path)]:
            result[path] = areas
    return result


def affected(risks):
    risks = set(risks) - {"smoke"}
    if not risks:
        return []
    assignments = shards.plan(SHARD_COUNT)
    if "all" in risks:
        return list(range(1, len(assignments) + 1))
    names = set().union(*(CASES[area] for area in risks))
    if missing := names - set().union(*assignments):
        raise ValueError(f"unmapped recovery cases: {sorted(missing)}")
    return [i for i, group in enumerate(assignments, 1) if names & group]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base")
    parser.add_argument("candidate")
    parser.add_argument("--verify", nargs="+", type=Path, metavar="SHARD_LOG")
    parser.add_argument("--require-shards", type=int, nargs="+")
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
    selected = affected({area for areas in classified.values() for area in areas})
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
            required = set(args.require_shards or selected)
            if not set(selected) <= required <= set(range(1, SHARD_COUNT + 1)):
                raise ValueError("required shards cannot weaken candidate coverage")
            shards.verify_keys(required, indices, "landing recovery shards")
            selected = sorted(required)
        except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
            parser.error(str(error))
    print(json.dumps(dict(paths=classified, strict=selected, total=SHARD_COUNT), sort_keys=True))


if __name__ == "__main__":
    main()
