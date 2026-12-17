"""Regenerate mergeable projections without changing their inputs or checks."""

from __future__ import annotations

import argparse
import os
import re
import subprocess
from collections.abc import Callable
from pathlib import Path

import nextest_layout

ROOT = Path(__file__).resolve().parents[2]


def replace_block(source: str, begin: str, end: str, render: Callable[[str], str]) -> str:
    pattern = rf"(?ms)^({re.escape(begin)}\n)(.*?)(^{re.escape(end)}$)"
    updated, count = re.subn(pattern, lambda match: match[1] + render(match[2]) + match[3], source)
    if count != 1:
        raise ValueError(f"expected one generated block starting with {begin!r}, found {count}")
    return updated


def write_if_changed(path: Path, updated: str) -> None:
    if updated != path.read_text():
        path.write_text(updated)


def nextest() -> None:
    config = nextest_layout.CONFIG
    write_if_changed(
        config, nextest_layout.sync_membership(config.read_text(), nextest_layout.install_catalog())
    )


def runner_protocol() -> None:
    subprocess.run(
        [
            "cargo",
            "test",
            "--locked",
            "--offline",
            "-p",
            "plakous-runner",
            "--lib",
            "a_frame_changes_only_with_a_protocol_version_bump",
        ],
        cwd=ROOT,
        check=True,
        env=dict(os.environ, PLAK_REGENERATE_RUNNER_PROTOCOL="1"),
    )


def gateway_protocol() -> None:
    output = subprocess.check_output(
        [
            "cargo",
            "test",
            "--locked",
            "--offline",
            "-p",
            "plakous-providers",
            "--features",
            "gateway-protocol",
            "--lib",
            "the_current_version_json_bodies_are_pinned",
            "--",
            "--nocapture",
        ],
        cwd=ROOT,
        env=dict(os.environ, PLAK_PRINT_GATEWAY_PROTOCOL="1"),
        text=True,
    )

    wire = ROOT / "crates/providers/plakous-providers/src/gateway/protocol"
    version = re.search(r"pub const PROTOCOL_VERSION: u16 = (\d+);", (wire / "mod.rs").read_text())
    if version is None:
        raise ValueError("expected a gateway protocol version")
    _, begin, rows = output.partition("BEGIN GATEWAY PROTOCOL\n")
    body, end, _ = rows.partition("END GATEWAY PROTOCOL\n")
    if not begin or not end or not body:
        raise ValueError("expected gateway protocol rows")
    (wire / "pinned" / f"v{version[1]}.jsonl").write_text(body)


def main() -> None:
    generators = {
        "gateway-protocol": gateway_protocol,
        "nextest": nextest,
        "runner-protocol": runner_protocol,
    }
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("parts", nargs="*", metavar="PART", help=", ".join(generators))
    parts = parser.parse_args().parts
    unknown = set(parts) - generators.keys()
    if unknown:
        parser.error(f"unknown parts: {', '.join(sorted(unknown))}")
    for name, generate in generators.items():
        if not parts or name in parts:
            print(f"regenerating {name}", flush=True)
            try:
                generate()
            except subprocess.CalledProcessError as error:
                raise SystemExit(f"regenerating {name} failed: {error}") from None


if __name__ == "__main__":
    main()
