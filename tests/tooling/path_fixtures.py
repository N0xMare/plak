"""PATH fixtures for offline toolchain tests."""

import os
from pathlib import Path
import sys


def path_without_jj(path: str, directory: Path) -> str:
    entries = []
    for index, entry in enumerate(path.split(os.pathsep)):
        if not os.access(Path(entry) / "jj", os.X_OK):
            entries.append(entry)
            continue
        filtered = directory / str(index)
        filtered.mkdir(parents=True)
        for binary in Path(entry).iterdir():
            if binary.name != "jj":
                # Keep the command name for BusyBox applets; do not resolve it.
                (filtered / binary.name).symlink_to(binary.absolute())
        entries.append(str(filtered))
    return os.pathsep.join(entries)


def mock_wasm_tools(directory: Path, env: dict[str, str]) -> None:
    """Let the macOS compiler probe round-trip an object without a real toolchain."""
    if sys.platform != "darwin":
        return
    clang = directory / "clang"
    clang.write_text('#!/bin/sh\nwhile [ "$1" != -o ]; do shift; done\ncat > "$2"\n')
    ar = directory / "llvm-ar"
    ar.write_text('#!/bin/sh\ncase "$1" in crs) cp "$3" "$2" ;; p) cat "$2" ;; esac\n')
    for tool in (clang, ar):
        tool.chmod(0o700)
    env["CC_wasm32_unknown_unknown"] = str(clang)
    env["AR_wasm32_unknown_unknown"] = str(ar)
