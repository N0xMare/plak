#!/usr/bin/env python3
"""Verify symbol and binary-format linkage for built product and host artifacts.

Checks raw (unstripped) symbols in one artifact directory:
- `plak`, `plak-gateway` and `plak-runner` must not link any Code Mode engine.
- `plak-host` must link `plakd-core`, `plakd-native` and Code Mode, and must
  never link `plakd-runner` or `plakd-gateway`.

When `--target` (or `CARGO_BUILD_TARGET`) names a shipping target:
- `x86_64-unknown-linux-musl` requires 64-bit little-endian x86_64 static-PIE
  ELF binaries without a `PT_INTERP` program interpreter.
- `aarch64-apple-darwin` requires 64-bit little-endian arm64 Mach-O executables
  linking only Apple system dylibs (`/usr/lib/` or `/System/Library/`).
"""

from __future__ import annotations

import argparse
import hashlib
import os
import posixpath
import struct
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "gate"))
from check_workspace import (
    PRODUCT_EXECUTABLES,
    STANDALONE_FORBIDDEN_CLOSURE,
    symbol_tool,
    verify_artifact_linkage,
)

HOST_EXECUTABLE = "plak-host"
ALL_EXECUTABLES = (*PRODUCT_EXECUTABLES, HOST_EXECUTABLE)
HOST_FORBIDDEN_CRATES = STANDALONE_FORBIDDEN_CLOSURE[HOST_EXECUTABLE]
HOST_REQUIRED_CRATES = ("plakd-core", "plakd-native", "djs-core", "micro-monty")

ELF_MAGIC = b"\x7fELF"
ELF_CLASS_64 = 2
ELF_DATA_LSB = 1
ELF_TYPE_DYN = 3
ELF_MACHINE_X86_64 = 62
ELF_PT_INTERP = 3

MACHO_MAGIC_64 = b"\xcf\xfa\xed\xfe"
MACHO_CPU_TYPE_ARM64 = 0x0100000C
MACHO_FILETYPE_EXECUTE = 2
MACHO_DYLIB_LOAD_COMMANDS = frozenset({0x0C, 0x20, 0x80000018, 0x8000001F, 0x80000023})
MACHO_SYSTEM_DYLIB_PREFIXES = ("/usr/lib/", "/System/Library/")


def crate_symbol_marker(crate: str) -> str:
    """Legacy and v0 Rust mangling both name a crate by its length and identifier."""
    ident = crate.replace("-", "_")
    return f"{len(ident)}{ident}"


HOST_FORBIDDEN_SYMBOL_MARKERS = {
    crate: crate_symbol_marker(crate) for crate in HOST_FORBIDDEN_CRATES
}
HOST_REQUIRED_SYMBOL_MARKERS = {crate: crate_symbol_marker(crate) for crate in HOST_REQUIRED_CRATES}


def host_linkage_findings(symbol_output: str | None, tool_name: str = "nm") -> list[str]:
    if symbol_output is None or not symbol_output.strip():
        return [f"{HOST_EXECUTABLE}: could not list symbols with {tool_name}"]
    errors: list[str] = []
    forbidden = sorted(
        crate for crate, marker in HOST_FORBIDDEN_SYMBOL_MARKERS.items() if marker in symbol_output
    )
    if forbidden:
        errors.append(
            f"{HOST_EXECUTABLE} links forbidden crate(s) ({forbidden!r}); "
            "plak-host must never link plakd-runner or plakd-gateway"
        )
    missing = sorted(
        crate
        for crate, marker in HOST_REQUIRED_SYMBOL_MARKERS.items()
        if marker not in symbol_output
    )
    if missing:
        errors.append(
            f"{HOST_EXECUTABLE} is missing expected linkage symbols ({missing!r}); "
            "expected plakd-core, plakd-native and Code Mode"
        )
    return errors


def verify_host_linkage(host_path: Path) -> tuple[list[str], str]:
    if not host_path.is_file():
        return [f"missing host artifact: {HOST_EXECUTABLE}"], "host linkage refused"
    tool = symbol_tool()
    if tool is None:
        return ["artifact linkage requires nm or llvm-nm on PATH"], "host linkage refused"
    digest = hashlib.sha256(host_path.read_bytes()).hexdigest()
    result = subprocess.run([*tool, str(host_path)], text=True, capture_output=True, check=False)
    output = None if result.returncode != 0 else result.stdout
    errors = host_linkage_findings(output, tool[0])
    return errors, f"{HOST_EXECUTABLE} sha256 {digest}"


def check_elf_static_pie(name: str, data: bytes) -> list[str]:
    if len(data) < 64 or data[:4] != ELF_MAGIC:
        return [f"{name}: expected an ELF binary for x86_64-unknown-linux-musl"]
    if data[4] != ELF_CLASS_64 or data[5] != ELF_DATA_LSB:
        return [f"{name}: expected a 64-bit little-endian ELF"]
    e_type, e_machine = struct.unpack_from("<HH", data, 0x10)
    if e_machine != ELF_MACHINE_X86_64:
        return [f"{name}: expected x86_64 ELF (e_machine={e_machine})"]
    if e_type != ELF_TYPE_DYN:
        return [f"{name}: expected a static-PIE ELF (ET_DYN), got e_type={e_type}"]
    (phoff,) = struct.unpack_from("<Q", data, 0x20)
    phentsize, phnum = struct.unpack_from("<HH", data, 0x36)
    if phnum == 0 or phentsize < 56 or phoff + phnum * phentsize > len(data):
        return [f"{name}: truncated or invalid ELF program header table"]
    for index in range(phnum):
        (kind,) = struct.unpack_from("<I", data, phoff + index * phentsize)
        if kind == ELF_PT_INTERP:
            return [f"{name}: dynamically linked (has a PT_INTERP program interpreter)"]
    return []


def check_macho_arm64(name: str, data: bytes) -> list[str]:
    if len(data) < 32 or data[:4] != MACHO_MAGIC_64:
        return [f"{name}: expected a 64-bit little-endian Mach-O binary for aarch64-apple-darwin"]
    cputype, _cpusubtype, filetype, ncmds, sizeofcmds, _flags, _reserved = struct.unpack_from(
        "<7I", data, 4
    )
    if cputype != MACHO_CPU_TYPE_ARM64:
        return [f"{name}: expected arm64 Mach-O (cputype={cputype:#x})"]
    if filetype != MACHO_FILETYPE_EXECUTE:
        return [f"{name}: expected Mach-O executable (MH_EXECUTE), got filetype={filetype}"]
    end = 32 + sizeofcmds
    if end > len(data):
        return [f"{name}: truncated Mach-O load commands"]
    errors: list[str] = []
    offset = 32
    for _ in range(ncmds):
        if offset + 8 > end:
            return [f"{name}: truncated Mach-O load command header"]
        cmd, cmdsize = struct.unpack_from("<II", data, offset)
        if cmdsize < 8 or offset + cmdsize > end:
            return [f"{name}: invalid Mach-O load command size ({cmdsize})"]
        if cmd in MACHO_DYLIB_LOAD_COMMANDS:
            if cmdsize < 24:
                return [f"{name}: truncated Mach-O dylib load command"]
            (str_offset,) = struct.unpack_from("<I", data, offset + 8)
            if str_offset >= cmdsize:
                return [f"{name}: invalid Mach-O dylib name offset ({str_offset})"]
            raw = data[offset + str_offset : offset + cmdsize]
            dylib = raw.split(b"\x00", 1)[0].decode("utf-8", errors="replace")
            normalized = posixpath.normpath(dylib)
            if ".." in dylib.split("/") or not normalized.startswith(MACHO_SYSTEM_DYLIB_PREFIXES):
                errors.append(f"{name}: links non-system Mach-O dylib {dylib!r}")
        offset += cmdsize
    return errors


def binary_format_findings(artifacts: dict[str, Path], target: str | None) -> list[str]:
    if target not in ("x86_64-unknown-linux-musl", "aarch64-apple-darwin"):
        return []
    checker = check_elf_static_pie if target == "x86_64-unknown-linux-musl" else check_macho_arm64
    errors: list[str] = []
    for name, path in sorted(artifacts.items()):
        if not path.is_file():
            continue
        errors.extend(checker(name, path.read_bytes()))
    return errors


def verify_directory(directory: Path, target: str | None = None) -> tuple[list[str], str]:
    product_artifacts = {name: directory / name for name in PRODUCT_EXECUTABLES}
    product_errors, product_receipt = verify_artifact_linkage(product_artifacts)
    host_path = directory / HOST_EXECUTABLE
    host_errors, host_receipt = verify_host_linkage(host_path)
    all_artifacts = {**product_artifacts, HOST_EXECUTABLE: host_path}
    format_errors = binary_format_findings(all_artifacts, target)
    errors = [*product_errors, *host_errors, *format_errors]
    receipt = f"{product_receipt}, {host_receipt}"
    if target in ("x86_64-unknown-linux-musl", "aarch64-apple-darwin"):
        receipt = f"{receipt} ({target})"
    return errors, receipt


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n", 1)[0])
    parser.add_argument("directory", type=Path)
    parser.add_argument(
        "--target",
        default=None,
        help="target triple for binary format verification (default: $CARGO_BUILD_TARGET)",
    )
    args = parser.parse_args(argv)
    target = args.target or os.environ.get("CARGO_BUILD_TARGET") or None
    errors, receipt = verify_directory(args.directory, target)
    for error in errors:
        print(error, file=sys.stderr)
    if not errors:
        print(receipt)
    return 2 if errors else 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
