#!/usr/bin/env python3
"""Try alternate serial and durability widths, reusing the gate profiles and JUnit paths.

The run shares the build and uses its own scratch directory (the per-checkout
one plus `-w`, or `PLAK_TEST_TMPDIR`). It runs up to
`--serial-threads`, then `--durability-threads`, tests at once, and on one
machine that makes timing-sensitive tests fail in both. Run it when no gate is
running, or with lower thread counts. It exits non-zero when a lane fails.
"""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools/gate"))
from nextest_layout import available_parallelism

LANES = ("serial", "durability")


def output(command: list[str], env: dict[str, str]) -> str:
    return subprocess.run(
        command, cwd=ROOT, env=env, check=True, stdout=subprocess.PIPE, text=True
    ).stdout


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--serial-threads", type=int, default=4)
    parser.add_argument("--durability-threads", type=int, default=16)
    parser.add_argument("lanes", nargs="*", help="serial, durability or both (the default)")
    args = parser.parse_args(argv)
    args.lanes = args.lanes or list(LANES)
    if set(args.lanes) - set(LANES):
        parser.error(f"lanes are {' and '.join(LANES)}")
    if args.serial_threads < 1 or args.durability_threads < 1:
        parser.error("thread counts must be positive")

    prefix = output(
        ["bash", "-c", 'source tools/gate/dev-tools-prefix.sh; plak_dev_tools_prefix "$PWD"'],
        dict(os.environ),
    ).strip()
    env = dict(os.environ, PATH=f"{prefix}/bin:{os.environ['PATH']}")
    subprocess.run(
        ["bash", "tools/gate/dev-tools.sh", "check-nextest"], cwd=ROOT, env=env, check=True
    )

    if not env.get("PLAK_TEST_TMPDIR"):
        shared = output(["bash", "tools/gate/test-tmpdir.sh"], env).strip()
        scratch = Path(shared + "-w")
        scratch.mkdir(mode=0o700, exist_ok=True)
        env["PLAK_TEST_TMPDIR"] = str(scratch)
    env.update(json.loads(output(["bash", "tools/gate/test-env.sh", "--fresh", "--json"], env)))
    # --json keeps the overrides and provider keys the offline tests must not see.
    for name in output(["bash", "tools/gate/test-env.sh", "--unset-names"], env).split():
        env.pop(name, None)
    plak_home = env.pop("PLAK_HOME")

    target = ["--target", env["CARGO_BUILD_TARGET"]] if env.get("CARGO_BUILD_TARGET") else []

    subprocess.run(
        [
            "cargo",
            "test",
            "--no-run",
            "--locked",
            "--workspace",
            "--all-features",
            *target,
        ],
        cwd=ROOT,
        env=env,
        check=True,
        text=True,
    )
    lane_env = dict(env, PLAK_HOME=plak_home)
    args.durability_threads = max(
        1,
        min(args.durability_threads, 16, available_parallelism()),
    )
    nextest = ["cargo", "nextest"]
    common = ["--locked", "--workspace", "--all-features", *target]

    results = []
    for profile in args.lanes:
        print(f"-- nextest: {profile} --", flush=True)
        started = time.monotonic()
        status = subprocess.run(
            [
                "python3",
                "tools/gate/test-processes.py",
                "--",
                *nextest,
                "run",
                *common,
                "--profile",
                profile,
                "--test-threads",
                str(args.serial_threads if profile == "serial" else args.durability_threads),
            ],
            cwd=ROOT,
            env=lane_env,
        ).returncode
        results.append((profile, round(time.monotonic() - started), status))

    subprocess.run(
        ["python3", "tools/perf/nextest_timing.py", *[profile for profile, _, _ in results]],
        cwd=ROOT,
    )
    for profile, seconds, status in results:
        outcome = "passed" if status == 0 else f"FAILED ({status})"
        print(f"weighted-lanes: {profile} {seconds} s {outcome}")
    return 1 if any(status for _, _, status in results) else 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
