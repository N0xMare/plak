#!/usr/bin/env python3
"""Attribute a wasm module's function code bytes to crates and modules.

Reads the code section (one body per defined function) and the `name`
custom section's function names, which `wasm-ld` writes demangled unless the
module was stripped. Each body's bytes go to the crate and module of its
symbol path; a trait impl `<A as B>::f` counts toward `A`, the code's owner.
Build without `wasm-opt` (or with `--debuginfo`/`-g`) so the names survive.
Names are demangled in one batch by `c++filt` (`--demangler`), which reads
both legacy and v0 Rust symbols.

    python3 tools/perf/wasm_size.py target/wasm32-unknown-unknown/debug/plakd_cloudflare.wasm
    python3 tools/perf/wasm_size.py MODULE --crate plakous_providers --depth 3
    python3 tools/perf/wasm_size.py MODULE --json > before.json
    python3 tools/perf/wasm_size.py MODULE --baseline before.json
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from collections import Counter
from pathlib import Path

CODE_SECTION = 10
IMPORT_SECTION = 2
CUSTOM_SECTION = 0
FUNCTION_NAMES = 1
UNNAMED = "<unnamed>"


class Reader:
    def __init__(self, data: bytes, pos: int = 0, end: int | None = None) -> None:
        self.data = data
        self.pos = pos
        self.end = len(data) if end is None else end

    def done(self) -> bool:
        return self.pos >= self.end

    def byte(self) -> int:
        value = self.data[self.pos]
        self.pos += 1
        return value

    def uleb(self) -> int:
        result = shift = 0
        while True:
            byte = self.byte()
            result |= (byte & 0x7F) << shift
            if not byte & 0x80:
                return result
            shift += 7

    def name(self) -> str:
        length = self.uleb()
        raw = self.data[self.pos : self.pos + length]
        self.pos += length
        return raw.decode("utf-8", "replace")

    def skip_limits(self) -> None:
        flags = self.byte()
        self.uleb()
        if flags & 1:
            self.uleb()


def imported_functions(data: bytes, pos: int, end: int) -> int:
    """Imported functions come first in the function index space."""
    reader = Reader(data, pos, end)
    functions = 0
    for _ in range(reader.uleb()):
        reader.name()
        reader.name()
        kind = reader.byte()
        if kind == 0:  # function: type index
            reader.uleb()
            functions += 1
        elif kind == 1:  # table: element type, limits
            reader.byte()
            reader.skip_limits()
        elif kind == 2:  # memory
            reader.skip_limits()
        elif kind == 3:  # global: value type, mutability
            reader.byte()
            reader.byte()
        elif kind == 4:  # tag: attribute, type index
            reader.byte()
            reader.uleb()
        else:
            raise ValueError(f"unknown import kind {kind}")
    return functions


def function_names(data: bytes, pos: int, end: int) -> dict[int, str]:
    reader = Reader(data, pos, end)
    names: dict[int, str] = {}
    while not reader.done():
        kind = reader.byte()
        size = reader.uleb()
        start = reader.pos
        if kind == FUNCTION_NAMES:
            for _ in range(reader.uleb()):
                index = reader.uleb()
                names[index] = reader.name()
        reader.pos = start + size
    return names


def read_module(path: Path) -> tuple[list[tuple[int, int]], dict[int, str], int]:
    """Returns (function index, body bytes) pairs, function names and data bytes."""
    data = path.read_bytes()
    if data[:4] != b"\0asm":
        raise ValueError(f"{path} is not a wasm module")
    reader = Reader(data, 8)
    imports = 0
    bodies: list[tuple[int, int]] = []
    names: dict[int, str] = {}
    data_bytes = 0
    while not reader.done():
        section = reader.byte()
        size = reader.uleb()
        start = reader.pos
        end = start + size
        if section == IMPORT_SECTION:
            imports = imported_functions(data, start, end)
        elif section == CODE_SECTION:
            code = Reader(data, start, end)
            sizes = []
            for _ in range(code.uleb()):
                body = code.uleb()
                sizes.append(body)
                code.pos += body
            bodies = [(imports + offset, body) for offset, body in enumerate(sizes)]
        elif section == 11:  # data
            data_bytes += size
        elif section == CUSTOM_SECTION:
            custom = Reader(data, start, end)
            if custom.name() == "name":
                names = function_names(data, custom.pos, end)
        reader.pos = end
    return bodies, names, data_bytes


def demangle(names: dict[int, str], demangler: str) -> dict[int, str]:
    """Demangles every name in one `demangler` process (Rust legacy and v0)."""
    indices = list(names)
    text = "\n".join(names[index] for index in indices)
    try:
        output = subprocess.run(
            [demangler], input=text, capture_output=True, text=True, check=True
        ).stdout
    except (OSError, subprocess.CalledProcessError) as error:
        raise SystemExit(f"{demangler} failed: {error}") from error
    lines = output.split("\n")
    if len(lines) < len(indices):
        raise SystemExit(f"{demangler} returned {len(lines)} names for {len(indices)}")
    return dict(zip(indices, lines, strict=False))


HASH_SUFFIX = re.compile(r"::h[0-9a-f]{16}$")
DISAMBIGUATOR = re.compile(r"\[[0-9a-f]+\]")
PATH_START = re.compile(r"^(?:<|&|\*|mut |const |dyn |\[|\(|impl )+")


def owner_path(name: str) -> list[str]:
    """The module path of the code a symbol belongs to."""
    name = DISAMBIGUATOR.sub("", HASH_SUFFIX.sub("", name))
    if not name:
        return [UNNAMED]
    # `<A as B>::f` and `<A>::f` belong to A; strip referencing prefixes.
    head = PATH_START.sub("", name)
    depth = 0
    segments: list[str] = []
    current = []
    index = 0
    while index < len(head):
        char = head[index]
        if char in "<([":
            depth += 1
        elif char in ">)]":
            if depth == 0:
                break
            depth -= 1
        elif depth == 0 and head.startswith("::", index):
            segments.append("".join(current))
            current = []
            index += 2
            continue
        elif depth == 0 and (char in " ,;" or head.startswith(" as ", index)):
            break
        if depth == 0:
            current.append(char)
        index += 1
    segments.append("".join(current))
    segments = [segment for segment in segments if segment]
    return segments or [UNNAMED]


def attribute(
    bodies: list[tuple[int, int]],
    names: dict[int, str],
    depth: int,
    only_crate: str | None,
) -> tuple[Counter[str], Counter[str]]:
    """Code bytes per crate and per module path of `depth` segments."""
    crates: Counter[str] = Counter()
    modules: Counter[str] = Counter()
    for index, size in bodies:
        path = owner_path(names.get(index, UNNAMED))
        crate = path[0]
        crates[crate] += size
        if only_crate and crate != only_crate:
            continue
        # The last segment is the function itself; keep it only for crate-level items.
        module = path[: max(1, min(depth, len(path) - 1))]
        modules["::".join(module)] += size
    return crates, modules


def table(rows: Counter[str], total: int, top: int, baseline: dict[str, int] | None) -> str:
    lines = []
    width = max((len(key) for key, _ in rows.most_common(top)), default=10)
    for key, size in rows.most_common(top):
        line = f"  {key:<{width}}  {size:>12,}  {100 * size / total:5.1f}%"
        if baseline is not None:
            line += f"  {size - baseline.get(key, 0):>+12,}"
        lines.append(line)
    return "\n".join(lines)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("module", type=Path, help="the .wasm module")
    parser.add_argument("--crate", help="break down only this crate's modules")
    parser.add_argument("--depth", type=int, default=2, help="module path segments (default 2)")
    parser.add_argument("--top", type=int, default=40, help="rows per table (default 40)")
    parser.add_argument("--json", action="store_true", help="print a machine-readable report")
    parser.add_argument("--baseline", type=Path, help="a --json report to print deltas against")
    parser.add_argument(
        "--demangler", default="c++filt", help="a Rust-aware demangler (default c++filt)"
    )
    args = parser.parse_args()

    bodies, names, data_bytes = read_module(args.module)
    if not names:
        print(
            f"{args.module}: no function names; build without wasm-opt or keep the name section",
            file=sys.stderr,
        )
        return 1
    names = demangle(names, args.demangler)
    crates, modules = attribute(bodies, names, args.depth, args.crate)
    total = sum(size for _, size in bodies)
    report = {
        "module": str(args.module),
        "module_bytes": args.module.stat().st_size,
        "code_bytes": total,
        "data_bytes": data_bytes,
        "functions": len(bodies),
        "crates": dict(crates.most_common()),
        "modules": dict(modules.most_common()),
    }
    if args.json:
        json.dump(report, sys.stdout, indent=2)
        print()
        return 0

    baseline = json.loads(args.baseline.read_text()) if args.baseline else None
    print(
        f"{args.module}: {report['module_bytes']:,} bytes, {total:,} code bytes in "
        f"{len(bodies):,} functions, {data_bytes:,} data bytes"
    )
    if baseline is not None:
        print(f"code bytes against baseline: {total - baseline['code_bytes']:+,}")
    print("\nby crate:")
    print(table(crates, total, args.top, baseline and baseline["crates"]))
    scope = f"{args.crate} modules" if args.crate else "module"
    print(f"\nby {scope} (depth {args.depth}):")
    print(table(modules, total, args.top, baseline and baseline["modules"]))
    return 0


if __name__ == "__main__":
    sys.exit(main())
