"""Resolve the gateway used by the hosted offline smoke test."""

import json
import os
import sys
from pathlib import Path


def gateway() -> Path:
    value = os.environ.get("PLAK_TEST_BINARY")
    if value is None:
        paths = {
            row["executable"]
            for row in map(json.loads, sys.stdin)
            if row.get("reason") == "compiler-artifact"
            and row.get("target", {}).get("name") == "plak-gateway"
            and "bin" in row.get("target", {}).get("kind", [])
            and row.get("executable")
            and not row.get("profile", {}).get("test")
        }
        if len(paths) != 1:
            raise SystemExit("expected exactly one built plak-gateway executable")
        value = paths.pop()
    path = Path(value).resolve()
    if not path.is_file() or not os.access(path, os.X_OK):
        raise SystemExit(f"PLAK_TEST_BINARY requires a built executable: {path}")
    return path


if __name__ == "__main__":
    print(gateway())
