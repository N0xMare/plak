"""Regenerate mergeable projections without changing their inputs or checks."""

from __future__ import annotations

import argparse
import json
import os
import re
import sqlite3
import subprocess
import tempfile
from collections.abc import Callable
from pathlib import Path

import nextest_layout

ROOT = Path(__file__).resolve().parents[2]
HOSTED = ROOT / "crates/hosting/plakd-core/tests/hosted"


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
        "gateway-protocol": gateway_protocol,
        "nextest": nextest,
        "runner-protocol": runner_protocol,
        "runtime-epoch": runtime_epoch,
        "runtime-epoch-fixture": runtime_epoch_fixture,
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
