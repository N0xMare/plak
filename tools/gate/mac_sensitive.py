#!/usr/bin/env python3
"""Print a JSON array of Mac-sensitive paths changed between two Git snapshots."""

import argparse
import json
import os
import subprocess
from pathlib import Path

EXPLICIT = {
    ".cargo/": "target and compiler configuration",
    "Cargo.lock": "platform dependency resolution",
    "rust-toolchain.toml": "compiler and target selection",
    "Justfile": "entry points for the Mac test lanes",
    ".config/nextest.toml": "durability and serial profile definitions",
    ".config/nextest-install.toml": "shared platform test and durability settings",
    "tools/gate/": "gate execution and Mac test selection",
    "crates/runtimes/runner/tests/operator_terminal.rs": "serial PTY supervision fixtures",
    "crates/plakous/src/subscriptions/custody/tests/durability.rs": "credential custody durability",
    "tests/support/plakous-test-support/": "shared process and durability fixtures",
    "bin/plakd/tests/integration/support/": "shared host and runner test fixtures",
    "bin/plakd/tests/integration/crash_sweep/": "durability crash harness and shapes",
    "bin/plakd/tests/integration/host_skeleton/restart/changed/durability.rs": "host restart durability",
    "bin/plakd/tests/integration/host_skeleton/runner/placement_durability.rs": "runner placement durability",
}

MAC_CFG = r'target_os[[:space:]]*=[[:space:]]*"macos"|target_vendor[[:space:]]*=[[:space:]]*"apple"'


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


def cfg_paths(rev):
    return {
        item.split(":", 1)[1]
        for item in paths(git("grep", "-Ilz", "-E", "-e", MAC_CFG, rev, "--", statuses=(0, 1)))
    }


def explicit(path):
    return any(
        path.startswith(entry) if entry.endswith("/") else path == entry for entry in EXPLICIT
    )


def sensitive_paths(base, rev):
    base, rev = tree(base), tree(rev)
    changed = paths(git("diff", "--name-only", "--no-renames", "-z", base, rev, "--"))
    if not changed:
        return []
    # Scan both snapshots so a deletion or removal of the last Mac cfg still counts.
    cfg = cfg_paths(base) | cfg_paths(rev)
    return sorted(path for path in changed if path in cfg or explicit(path))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base", nargs="?")
    parser.add_argument("rev", nargs="?")
    parser.add_argument(
        "--check", action="store_true", help="check explicit entries in the source tree"
    )
    args = parser.parse_args()
    if args.check:
        if args.base is not None:
            parser.error("--check takes no revisions")
        missing = [
            entry
            for entry in EXPLICIT
            if not (Path(entry).is_dir() if entry.endswith("/") else Path(entry).is_file())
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
