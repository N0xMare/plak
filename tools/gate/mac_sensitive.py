#!/usr/bin/env python3
"""Print a JSON array of Mac-sensitive paths changed between two Git snapshots."""

import argparse
import json
import os
import re
import subprocess

EXPLICIT = {
    ".cargo/": "target and compiler configuration",
    "Cargo.lock": "platform dependency resolution",
    "rust-toolchain.toml": "compiler and target selection",
    "Justfile": "entry points for the Mac test lanes",
    ".config/nextest.toml": "durability and serial profile definitions",
    ".config/nextest-install.toml": "shared platform test and durability settings",
    "tools/gate/": "gate execution and Mac test selection",
    "crates/core/tools/src/environment/backend/process.rs": "process session and group entry points",
    "crates/core/tools/src/environment/backend/process/": "process group cleanup and PTY sessions",
    "crates/core/tools/src/environment/backend/owned_child.rs": "owned child shutdown and reaping",
    "crates/core/tools/src/environment/backend/changes/process.rs": "Changes command supervision",
    "crates/core/tools/src/environment/backend/changes/tests/process_stops.rs": "Changes process stop fixtures",
    "crates/plakous/src/packs/process/": "joined process tools and session fixtures",
    "crates/runtimes/runner/src/operator.rs": "operator terminal lifecycle",
    "crates/runtimes/runner/src/operator/": "operator PTY supervision",
    "crates/runtimes/runner/tests/operator_terminal.rs": "serial PTY supervision fixtures",
    "crates/providers/plakous-providers/src/auth/": "credential storage and loopback custody",
    "crates/providers/plakous-providers/src/transport/": "native HTTP and gateway transports",
    "crates/providers/plakous-providers/tests/http/": "native transport timing and TLS fixtures",
    "crates/providers/plakous-providers/tests/gateway/": "gateway transport and durability fixtures",
    "crates/plakous/src/subscriptions/custody/tests/durability.rs": "credential custody durability",
    "tests/harnesses/offline-crash/": "durability crash driver",
    "tests/support/plakous-test-support/": "shared process and durability fixtures",
    "bin/plakd/src/signals.rs": "terminating signal handling",
    "bin/plakd/src/signals/": "terminating signal fixtures",
    "bin/plakd/src/terminal_application.rs": "browser launch",
    "bin/plakd/src/terminal_application/": "browser launch fixtures",
    "crates/hosting/plakd-gateway/src/secret_line.rs": "TTY mode for hidden secret input",
    "crates/hosting/plakd-gateway/src/secret_line/": "TTY mode fixtures",
    "crates/hosting/plakd-gateway/src/holder.rs": "credential holder lock and socket advertisement",
    "crates/hosting/plakd-gateway/src/service.rs": "gateway Unix listener and peer credentials",
    "bin/plakd/src/terminal_registry/tests/": "operator terminal crash and PTY timing fixtures",
    "crates/hosting/plakd-core/src/hosted/process_environment.rs": "hosted operator process launch",
    "crates/hosting/plakd-core/src/hosted/runtime/resources.rs": "hosted platform resource probes",
    "crates/hosting/plakd-runner/src/workspace/": "native workspace and process handling",
    "crates/hosting/plakd-runner/src/machine.rs": "detached runner launch and login shell probe",
    "bin/plakd/src/host/child_shutdown.rs": "host-owned child shutdown",
    "bin/plakd/src/commands/runner/local.rs": "home-local runner startup coordination",
    "bin/plakd/src/commands/runner/local/": "detached runner launch and signal inheritance",
    "bin/plakd/src/test_hooks/image.rs": "spawned image selection for lifecycle fixtures",
    "bin/plakd/src/gateway/continuity_tests.rs": "gateway Unix socket readiness fixtures",
    "bin/plakd/tests/integration/gateway_admin.rs": "gateway child and socket readiness fixtures",
    "bin/plakd/tests/integration/support/": "shared host and runner test fixtures",
    "bin/plakd/tests/integration/crash_sweep/": "durability crash harness and shapes",
    "bin/plakd/tests/integration/host_skeleton/restart/changed/durability.rs": "host restart durability",
    "bin/plakd/tests/integration/host_skeleton/runner/placement_durability.rs": "runner placement durability",
}

MAC_SOURCE = (
    r"(^|[^[:alnum:]_])(target_(os|vendor)|consts[[:space:]]*::[[:space:]]*OS)([^[:alnum:]_]|$)"
)
LAUNCHD_PATH = re.compile(r"(^|[/_.-])launchd(?=$|[/_.-])")
SOURCE_PATHS = ("*.rs", "*.toml", "*.sh", "*.py")


def git(*args, statuses=(0,)):
    result = subprocess.run(
        ["git", "--no-replace-objects", *args],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=False,
    )
    if result.returncode not in statuses:
        raise ValueError(os.fsdecode(result.stderr).strip() or f"git {args[0]} failed")
    return result.stdout


def tree(rev):
    return git("rev-parse", "--verify", "--end-of-options", f"{rev}^{{tree}}").decode().strip()


def paths(raw):
    return [os.fsdecode(path) for path in raw.split(b"\0") if path]


def platform_paths(rev):
    return {
        item.split(":", 1)[1]
        for item in paths(
            git("grep", "-Ilz", "-E", "-e", MAC_SOURCE, rev, "--", *SOURCE_PATHS, statuses=(0, 1))
        )
    }


def explicit(path):
    return any(
        path.startswith(entry) if entry.endswith("/") else path == entry for entry in EXPLICIT
    )


def sensitive_paths(base, rev):
    base, rev = tree(base), tree(rev)
    changed = set(paths(git("diff", "--name-only", "--no-renames", "-z", base, rev, "--")))
    if not changed:
        return []
    # Scan both snapshots so removing the last platform condition still counts.
    platform = platform_paths(base) | platform_paths(rev)
    return sorted(
        path for path in changed if path in platform or explicit(path) or LAUNCHD_PATH.search(path)
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base", nargs="?")
    parser.add_argument("rev", nargs="?")
    parser.add_argument(
        "--check", action="store_true", help="check that explicit entries are Git-tracked"
    )
    args = parser.parse_args()
    if args.check:
        if args.base is not None:
            parser.error("--check takes no revisions")
        try:
            tracked = set(paths(git("ls-files", "--cached", "-z", "--")))
        except (OSError, ValueError) as error:
            parser.error(str(error))
        missing = [
            entry
            for entry in EXPLICIT
            if not (
                any(path.startswith(entry) for path in tracked)
                if entry.endswith("/")
                else entry in tracked
            )
        ]
        if missing:
            parser.error("missing explicit Mac-sensitive paths: " + ", ".join(missing))
    elif args.base is None or args.rev is None:
        parser.error("BASE and REV are required")
    else:
        try:
            print(json.dumps(sensitive_paths(args.base, args.rev)))
        except (OSError, ValueError) as error:
            parser.error(str(error))


if __name__ == "__main__":
    main()
