"""Regenerate mergeable projections without changing their inputs or checks."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import sqlite3
import subprocess
import sys
import tempfile
from collections.abc import Callable
from pathlib import Path

import check_public_api
import nextest_layout

ROOT = Path(__file__).resolve().parents[2]
HOSTED = ROOT / "crates/hosting/plakd-core/tests/hosted"
HOSTED_TEST = ["cargo", "test", "--locked", "--offline", "-p", "plakd-core", "--lib"]
PROMPT_TABLES = {
    "PROMPT_RENDER_PINS": "rendered_prompts.rs",
    "LIFECYCLE_RENDER_PINS": "rendered_lifecycle.rs",
    "COMPACTION_WIRE_PINS": "rendered_wire.rs",
}
PIN_ROW = r'        \("([a-zA-Z0-9_.-]+)", "([0-9a-f]{64})"\),'


def read_prompt_rows(output: str, table: str) -> list[tuple[str, str]]:
    matches = list(re.finditer(rf"(?m)^{table}:\n((?:{PIN_ROW}\n)+)END {table}$", output))
    if len(matches) != 1:
        raise ValueError(f"expected one emitted {table} table, found {len(matches)}")
    rows = re.findall(PIN_ROW, matches[0][1])
    if len(rows) != len({name for name, _ in rows}):
        raise ValueError(f"{table} contains duplicate pins")
    return rows


def replace_block(source: str, begin: str, end: str, render: Callable[[str], str]) -> str:
    pattern = rf"(?ms)^({re.escape(begin)}\n)(.*?)(^{re.escape(end)}$)"
    updated, count = re.subn(pattern, lambda match: match[1] + render(match[2]) + match[3], source)
    if count != 1:
        raise ValueError(f"expected one generated block starting with {begin!r}, found {count}")
    return updated


def write_if_changed(path: Path, updated: str) -> None:
    if updated != path.read_text():
        path.write_text(updated)


def bindings() -> None:
    subprocess.run(
        [*HOSTED_TEST, "canonical_route_bindings_and_plans_match_the_reviewed_matrix"],
        cwd=ROOT,
        check=True,
        env=dict(os.environ, PLAK_UPDATE_BINDING_CONTRACTS="1"),
    )


def nextest() -> None:
    config = nextest_layout.CONFIG
    write_if_changed(
        config, nextest_layout.sync_membership(config.read_text(), nextest_layout.install_catalog())
    )


def reference() -> None:
    subprocess.run(
        ["cargo", "test", "--locked", "--offline", "-p", "plakd", "reference"],
        cwd=ROOT,
        check=True,
        env=dict(os.environ, PLAK_REGENERATE_REFERENCE_CONFIGS="1"),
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


def wire() -> None:
    output = subprocess.check_output(
        [
            "cargo",
            "run",
            "--locked",
            "--offline",
            "-p",
            "plakd",
            "--bin",
            "plakd",
            "--",
            "wire",
            "schema",
        ],
        cwd=ROOT,
        text=True,
    )
    fixture = ROOT / "bin/plakd/tests/fixtures/protocol-14-wire-schema.json"
    updated, count = re.subn(r'(?m)^  "binary_id": "[^"]+",$', '  "binary_id": null,', output)
    if count != 1:
        raise ValueError("expected one serving binary identity")

    def pin(schema: str) -> str:
        body = json.loads(schema)
        del body["binary_id"]
        payload = json.dumps(body, ensure_ascii=False, separators=(",", ":"), sort_keys=True)
        return hashlib.sha256(payload.encode()).hexdigest()

    old_pin, new_pin = pin(fixture.read_text()), pin(updated)
    for relative in (
        "bin/plakd/src/wire_schema/tests.rs",
        "docs/protocol/14/README.md",
        "docs/spec/02-plak-product.md",
    ):
        path = ROOT / relative
        source = path.read_text()
        if source.count(old_pin) != 1:
            raise ValueError(f"expected one prior wire schema pin in {relative}")
        write_if_changed(path, source.replace(old_pin, new_pin))
    write_if_changed(fixture, updated)
    print(f"protocol 14 schema: {new_pin}", flush=True)


def prompt_pin_rows(previous: str, rows: list[tuple[str, str]]) -> str:
    pins = dict(rows)
    order = dict.fromkeys(re.findall(r'\(\s*"([a-zA-Z0-9_.-]+)",', previous))
    order |= dict.fromkeys(pins)
    return "".join(
        f'        (\n            "{name}",\n            "{pins[name]}",\n        ),\n'
        for name in order
        if name in pins
    )


def prompts() -> None:
    output = subprocess.check_output(
        [*HOSTED_TEST, "hosted::agent::rendered_", "--", "--nocapture", "--test-threads=1"],
        cwd=ROOT,
        env=dict(os.environ, PLAK_PRINT_PROMPT_PINS="1"),
        text=True,
    )
    updates = {}
    for table, filename in PROMPT_TABLES.items():
        rows = read_prompt_rows(output, table)
        path = HOSTED / "common" / filename
        updates[path] = replace_block(
            path.read_text(),
            f"    const {table}: &[(&str, &str)] = &[",
            "    ];",
            lambda previous: prompt_pin_rows(previous, rows),
        )
    for path, updated in updates.items():
        write_if_changed(path, updated)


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


def runtime_epoch() -> None:
    def emit(test: str) -> str:
        return subprocess.check_output(
            [
                "cargo",
                "test",
                "--locked",
                "--offline",
                "-p",
                "plakous-agent",
                "--lib",
                test,
                "--",
                "--nocapture",
                "--test-threads=1",
            ],
            cwd=ROOT,
            text=True,
            env=dict(os.environ, PLAK_PRINT_RUNTIME_EPOCH_PINS="1"),
        )

    output = emit("print_runtime_epoch_pins")
    rows = json.loads(
        next(
            line.split(":", 1)[1]
            for line in output.splitlines()
            if line.startswith("RUNTIME_EPOCH_PINS:")
        )
    )
    assert len(rows) == 4 and all(len(row) == 3 for row in rows)
    assert all(re.fullmatch(r"[a-f0-9]{64}", digest) for row in rows for digest in row)
    pins = (
        "const EXACT_40: ClosurePins = [\n"
        + "".join(
            "    [\n" + "".join(f'        "{digest}",\n' for digest in row) + "    ],\n"
            for row in rows
        )
        + "];\n"
    )
    path = ROOT / "crates/core/agent/src/checkpoint_bundle/tests/epoch_pins.rs"
    write_if_changed(
        path,
        replace_block(
            path.read_text(),
            "// BEGIN GENERATED RUNTIME EPOCH PINS",
            "// END GENERATED RUNTIME EPOCH PINS",
            lambda _: pins,
        ),
    )
    replacements = dict(
        re.findall(r"(?m)^RUNTIME_EPOCH_GOLDEN:([a-f0-9]{64}):([a-f0-9]{64})$", emit("golden"))
    )
    if len(replacements) != 8:
        raise ValueError("expected eight runtime publication pins")
    for name in ("publication_goldens.rs", "record_tests.rs"):
        path = ROOT / "crates/core/agent/src/runtime/durable/tests" / name
        source = path.read_text()
        write_if_changed(
            path,
            re.sub(r"[a-f0-9]{64}", lambda match: replacements.get(match[0], match[0]), source),
        )


def runtime_epoch_fixture() -> None:
    # Keep one complete, immutable epoch-39 closure from the frozen predecessor
    # writer. The historical DDL shape is needed by the bootstrap crash cuts.
    source = HOSTED / "fixtures/predecessor-bindings/runtime.sqlite3"
    target = ROOT / "crates/plakous/tests/store/fixtures/epoch-39/runtime.sqlite3"
    session = "d74cb53b-f7ec-8ab3-95a8-9fd070db8520"
    with tempfile.TemporaryDirectory() as directory:
        scratch = Path(directory) / "runtime.sqlite3"
        with (
            sqlite3.connect(f"{source.as_uri()}?mode=ro&immutable=1", uri=True) as predecessor,
            sqlite3.connect(scratch) as db,
        ):
            predecessor.backup(db)
            db.execute("PRAGMA foreign_keys=OFF")
            db.execute("PRAGMA journal_mode=DELETE")
            for kind, name in db.execute(
                "SELECT type,name FROM sqlite_schema WHERE name GLOB 'admission_*' "
                "ORDER BY type DESC"
            ).fetchall():
                db.execute(f'DROP {kind} "{name}"')
            for table in ("sessions", "branches", "checkpoints", "create_receipts", "session_feed"):
                db.execute(f"DELETE FROM {table} WHERE session_id != ?", (session,))
            db.execute("DELETE FROM lines WHERE head_session != ?", (session,))
            db.executescript("""
                CREATE TEMP TABLE retained AS
                WITH RECURSIVE reachable (kind,codec,digest) AS (
                    SELECT root_kind,root_codec,root_digest FROM checkpoints
                    UNION
                    SELECT e.child_kind,e.child_codec,e.child_digest
                    FROM runtime_object_edges e JOIN reachable r ON
                        (r.kind,r.codec,r.digest)=(e.parent_kind,e.parent_codec,e.parent_digest)
                ) SELECT * FROM reachable;
                DELETE FROM runtime_object_edges
                    WHERE (parent_kind,parent_codec,parent_digest) NOT IN (SELECT * FROM retained);
                DELETE FROM runtime_objects WHERE (kind,codec,digest) NOT IN (SELECT * FROM retained);
                DELETE FROM runtime_object_bytes WHERE id NOT IN (SELECT id FROM runtime_objects);
                UPDATE store_meta SET sessions=1, branches=1, checkpoints=1,
                    objects=(SELECT count(*) FROM runtime_objects),
                    object_bytes=(SELECT sum(byte_len) FROM runtime_objects)
                        +(SELECT count(*)*37 FROM runtime_object_edges),
                    semantic_mutations=4;
                DROP TABLE runtime_writer;
                PRAGMA writable_schema=ON;
                UPDATE sqlite_schema SET sql=replace(sql,'codec INTEGER NOT NULL, digest',
                    'codec INTEGER NOT NULL CHECK(codec=39), digest')
                    WHERE name='runtime_objects';
                PRAGMA writable_schema=RESET;
            """)
            assert db.execute("SELECT DISTINCT codec FROM runtime_objects").fetchall() == [(39,)]
            assert db.execute("PRAGMA foreign_key_check").fetchall() == []
            db.execute("VACUUM")
            db.execute("PRAGMA journal_mode=WAL")
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(scratch.read_bytes())


def main() -> None:
    generators = {
        "bindings": bindings,
        "gateway-protocol": gateway_protocol,
        "nextest": nextest,
        "prompts": prompts,
        "public-api": check_public_api.regenerate,
        "reference": reference,
        "runner-protocol": runner_protocol,
        "runtime-epoch": runtime_epoch,
        "runtime-epoch-fixture": runtime_epoch_fixture,
        "wire": wire,
    }
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("parts", nargs="*", metavar="PART", help=", ".join(generators))
    parts = parser.parse_args().parts
    unknown = set(parts) - generators.keys()
    if unknown:
        parser.error(f"unknown parts: {', '.join(sorted(unknown))}")
    for name, generate in generators.items():
        if not parts and name == "public-api" and sys.platform == "darwin":
            print("skipping public-api (regenerate on Linux)", flush=True)
            continue
        if not parts or name in parts:
            print(f"regenerating {name}", flush=True)
            try:
                generate()
            except subprocess.CalledProcessError as error:
                raise SystemExit(f"regenerating {name} failed: {error}") from None


if __name__ == "__main__":
    main()
