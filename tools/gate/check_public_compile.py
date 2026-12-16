#!/usr/bin/env python3
"""Run archive-friendly public compile-contract pins for external consumers."""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
MCP_EXAMPLE_RUN = "positive-example-run-mcp-tools"


def contract_environment() -> dict[str, str]:
    """Keep fixture feature graphs separate from workspace and other targets."""
    environment = os.environ.copy()
    target = environment.get("CARGO_BUILD_TARGET")
    if not target:
        version = subprocess.check_output(["rustc", "-vV"], text=True)
        target = next(
            line.removeprefix("host: ")
            for line in version.splitlines()
            if line.startswith("host: ")
        )
    base = Path(environment.get("CARGO_TARGET_DIR", ROOT / "target"))
    base = base.resolve()
    # cargo-sweep descends into nested target dirs. A gitignored sibling survives
    # both lane sweeps and checkout cleanup without sharing another lane's graph.
    cache = Path(
        environment.get(
            "PLAK_PUBLIC_CONTRACTS_DIR",
            base.parent / ".public-contracts" / base.name,
        )
    )
    environment["CARGO_TARGET_DIR"] = str(cache.resolve() / target)
    return environment


SUPPORTED_API_FIXTURES = (
    ("plakous-agent", "plakous-agent", Path("tests/fixtures/agent-consumer/Cargo.toml")),
    ("plakous-facade", "plakous", Path("tests/fixtures/facade-consumer/Cargo.toml")),
    ("plakous-model", "plakous-model", Path("tests/fixtures/model-consumer/Cargo.toml")),
    ("plakous-tools", "plakous-tools", Path("tests/fixtures/tools-consumer/Cargo.toml")),
)
EXPECTED_SUPPORTED_PACKAGES = ("plakous-agent", "plakous", "plakous-model", "plakous-tools")
# Each embedding example and the exact facade features it selects. Every
# example runs to completion offline. `provider_direct` runs, says what it
# needs, and exits: with no key file there is nothing to do, because it
# discovers no credential.
EMBEDDING_EXAMPLES = (
    ("cancellation_shutdown", ""),
    ("direct_custom_tool", "sessions-sqlite"),
    ("durable_session", "sessions-sqlite"),
    ("mcp_tools", "mcp"),
    ("provider_direct", "openrouter"),
)
SUPPORTED_INVENTORY_SOURCES = tuple(
    source
    for _, _, manifest in SUPPORTED_API_FIXTURES
    for source in sorted((ROOT / manifest.parent / "src").rglob("*.rs"))
)
# The embedding examples are external consumer workflows and must stay
# test-support free. The repository scripted quickstart is an integration test.
EMBEDDING_SOURCES = tuple(sorted((ROOT / "crates/plakous/examples").rglob("*.rs")))
NAMEABILITY_POLICY_SOURCES = SUPPORTED_INVENTORY_SOURCES + EMBEDDING_SOURCES
RUNTIME_ONLY_TOOL_NAMES = (
    "AuthorizedToolInvocation",
    "ClaimedToolInvocation",
    "EffectDispatchIntent",
    "PendingToolApproval",
    "TokioToolTaskOwner",
    "TokioToolTimer",
    "ToolRuntimeConfig",
    "ToolScheduler",
    "ToolSchedulerStatus",
    "ToolTask",
    "ToolTaskDrain",
    "ToolTaskFuture",
    "ToolTaskHandle",
    "ToolTaskJoin",
    "ToolTaskOwner",
    "ToolTaskOwnerStatus",
    "ToolTaskStatus",
    "ToolTimer",
    "ToolTimerFuture",
    "ToolAuthorization",
    "ToolDispatchObserver",
    "ToolDispatchObserverFuture",
    "ToolDispatchReport",
    "ToolDispatchState",
    "ToolExecutionControl",
    "ToolRuntime",
)

SUPPORTED_POSITIVE = tuple(
    (
        f"positive-{label}",
        (
            "cargo",
            "check",
            "--manifest-path",
            str(manifest),
            "--locked",
            "--offline",
        ),
    )
    for label, _, manifest in SUPPORTED_API_FIXTURES
)


def example_command(verb: str, name: str, features: str) -> tuple[str, ...]:
    """Build one locked, offline Cargo command for an embedding example."""
    command = [
        "cargo",
        verb,
        "--locked",
        "--offline",
        "-p",
        "plakous",
        "--no-default-features",
        "--example",
        name,
    ]
    if features:
        command.extend(["--features", features])
    return tuple(command)


def mcp_example_arguments(environment: dict[str, str]) -> tuple[str, ...]:
    """Build the fixture in the same isolated target as the example."""
    artifacts = subprocess.check_output(
        [
            "cargo",
            "build",
            "--locked",
            "--offline",
            "-p",
            "plakous-mcp-fake-server",
            "--bin",
            "mcp-fake-server",
            "--message-format=json",
        ],
        cwd=ROOT,
        env=environment,
        text=True,
    )
    (executable,) = [
        artifact["executable"]
        for artifact in map(json.loads, artifacts.splitlines())
        if artifact.get("reason") == "compiler-artifact"
        and artifact["target"]["name"] == "mcp-fake-server"
        and artifact["executable"]
    ]
    return ("--", "echo", executable)


EXAMPLE_POSITIVE = tuple(
    (
        f"positive-example-build-{name.replace('_', '-')}",
        example_command("build", name, features),
    )
    for name, features in EMBEDDING_EXAMPLES
) + tuple(
    (
        f"positive-example-run-{name.replace('_', '-')}",
        example_command("run", name, features),
    )
    for name, features in EMBEDDING_EXAMPLES
)
LOCK_PREFLIGHT = tuple(
    (
        f"locked-preflight-{label}",
        (
            "cargo",
            "metadata",
            "--manifest-path",
            str(manifest),
            "--locked",
            "--offline",
            "--format-version",
            "1",
            "--no-deps",
        ),
    )
    for label, _, manifest in SUPPORTED_API_FIXTURES
)
FETCH_FIXTURES = tuple(
    (
        label.replace("locked-preflight-", "fetch-", 1),
        ("cargo", "fetch", "--manifest-path", command[3], "--locked"),
    )
    for label, command in LOCK_PREFLIGHT
)
DEPENDENCY_POSITIVE = (
    (
        "positive-facade-lifecycle",
        (
            "cargo",
            "run",
            "--manifest-path",
            "tests/fixtures/facade-consumer/Cargo.toml",
            "--locked",
            "--offline",
        ),
    ),
)
# The Code Mode-only manifest spec 06 and the embedding guide document on its
# own. Other positives also pull a session backend or the product closure. `check`
# rather than `build`: the question is whether the crate compiles under the
# feature gates, not whether it links.
CONSUMER_MANIFEST_POSITIVE = tuple(
    (
        f"positive-consumer-manifest-{feature}",
        (
            "cargo",
            "check",
            "--locked",
            "--offline",
            "-p",
            "plakous",
            "--no-default-features",
            "--features",
            feature,
        ),
    )
    for feature in ("codemode",)
)
# Runnable doctests, such as `plakous::faux`.
DOCTEST_POSITIVE = (
    (
        "positive-doctests",
        (
            "cargo",
            "test",
            "--locked",
            "--offline",
            "--doc",
            "-p",
            "plakous-agent",
            "-p",
            "plakous",
            "--all-features",
        ),
    ),
)


def validate_supported_inventory_policy() -> bool:
    """Fail closed when the explicit supported-package inventory drifts."""
    packages = tuple(package for _, package, _ in SUPPORTED_API_FIXTURES)
    if packages != EXPECTED_SUPPORTED_PACKAGES:
        print(
            f"error: supported API fixtures must be exactly {EXPECTED_SUPPORTED_PACKAGES!r}",
            file=sys.stderr,
        )
        return False
    for source in NAMEABILITY_POLICY_SOURCES:
        text = source.read_text(encoding="utf-8")
        for name in RUNTIME_ONLY_TOOL_NAMES:
            if name in text:
                print(
                    f"error: runtime-only {name} is present in policy-pinned source {source}",
                    file=sys.stderr,
                )
                return False
    example_dir = ROOT / "crates/plakous/examples"
    declared_examples = {name for name, _ in EMBEDDING_EXAMPLES}
    actual_examples = {source.stem for source in example_dir.glob("*.rs")}
    if actual_examples != declared_examples:
        print(
            "error: embedding example inventory drifted: "
            f"{sorted(actual_examples)!r}, expected {sorted(declared_examples)!r}",
            file=sys.stderr,
        )
        return False
    for source in EMBEDDING_SOURCES:
        if "plakous_test_support" in source.read_text(encoding="utf-8"):
            print(
                f"error: {source} depends on a repository test-support crate; "
                "an external consumer cannot copy it",
                file=sys.stderr,
            )
            return False
    return True


def batch_passing_commands(
    pins: tuple[tuple[str, tuple[str, ...]], ...],
) -> tuple[tuple[tuple[str, ...], tuple[str, ...]], ...]:
    """A lifecycle run also proves its identical compile pin, not other features."""
    batches: dict[tuple[str, ...], tuple[list[str], tuple[str, ...]]] = {}
    strength = {"check": 0, "build": 1, "run": 2}
    for label, command in pins:
        verb = command[1]
        key = (command[0], *command[2:]) if verb in strength else command
        if key not in batches:
            batches[key] = ([label], command)
            continue
        labels, previous = batches[key]
        labels.append(label)
        if strength[verb] > strength[previous[1]]:
            batches[key] = (labels, command)
    return tuple((tuple(labels), command) for labels, command in batches.values())


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--fetch",
        action="store_true",
        help="prefetch every locked fixture's dependencies online without compiling",
    )
    parser.add_argument(
        "--only",
        action="append",
        metavar="LABEL",
        help="run only the pins whose label contains this text; repeatable",
    )
    parser.add_argument(
        "--archive-dir",
        type=Path,
        help="optionally write one complete log per compile pin for evidence archiving",
    )
    args = parser.parse_args()
    if args.fetch and args.only:
        parser.error("--fetch prefetches every fixture; --only is not supported")

    if not validate_supported_inventory_policy():
        return 1
    commands = (
        FETCH_FIXTURES
        if args.fetch
        else LOCK_PREFLIGHT
        + SUPPORTED_POSITIVE
        + EXAMPLE_POSITIVE
        + DEPENDENCY_POSITIVE
        + CONSUMER_MANIFEST_POSITIVE
        + DOCTEST_POSITIVE
    )
    if args.only:
        selected = tuple(args.only)
        commands = tuple(
            pin for pin in commands if any(fragment in pin[0] for fragment in selected)
        )
        if not commands:
            print(f"error: --only {selected} matched no pin", file=sys.stderr)
            return 1
    if args.archive_dir:
        args.archive_dir.mkdir(parents=True, exist_ok=True)
    cargo_environment = os.environ.copy() if args.fetch else contract_environment()

    for labels, command in batch_passing_commands(commands):
        if MCP_EXAMPLE_RUN in labels:
            command += mcp_example_arguments(cargo_environment)
        header = f"== {', '.join(labels)} ==\n$ {' '.join(command)}\n"
        print(header, end="", flush=True)
        result = subprocess.run(
            command,
            cwd=ROOT,
            env=cargo_environment,
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            check=False,
        )
        if not all(label.startswith("locked-preflight-") for label in labels) or result.returncode:
            print(result.stdout, end="")
        log = header + result.stdout + f"exit_code={result.returncode}\n"
        if args.archive_dir:
            for label in labels:
                (args.archive_dir / f"{label}.log").write_text(log, encoding="utf-8")
        if result.returncode:
            return result.returncode
        if (
            MCP_EXAMPLE_RUN in labels
            and "registered mcp__example__echo" not in result.stdout.splitlines()
        ):
            print(
                "error: the MCP example did not register the fixture's echo tool", file=sys.stderr
            )
            return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
