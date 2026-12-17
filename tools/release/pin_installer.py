"""Update the public install commands and Git dependency tags before qualifying a stable release."""

import argparse
import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
GUIDES = ("README.md", "docs/user-guide/getting-started.md")
EMBED_GUIDES = ("README.md", "docs/user-guide/embedding.md")
BASE = "https://raw.githubusercontent.com/N0xMare/plak"
REPO = "https://github.com/N0xMare/plak"
VERSION = r"(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)"
COMMAND = re.compile(
    rf"^{re.escape('curl -fsSL ' + BASE)}/v(?P<version>{VERSION})/install\.sh"
    r" \| PLAK_VERSION=(?P=version) sh$",
    re.MULTILINE,
)
CARGO_TAG_PREFIX = f'plakous = {{ git = "{REPO}", tag = "v'
CARGO_TAG = re.compile(rf'{re.escape(CARGO_TAG_PREFIX)}(?P<version>{VERSION})"')


def update(root: Path, version: str) -> None:
    if not re.fullmatch(VERSION, version):
        raise ValueError("expected a stable release version, such as 0.0.5")
    replacement = f"curl -fsSL {BASE}/v{version}/install.sh | PLAK_VERSION={version} sh"
    tag_replacement = f'plakous = {{ git = "{REPO}", tag = "v{version}"'
    pending: dict[Path, tuple[str, str]] = {}
    for name in GUIDES:
        path = root / name
        before = path.read_text()
        after, count = COMMAND.subn(replacement, before)
        if count != 1:
            raise ValueError(f"{name}: expected exactly one tagged installer command")
        pending[path] = (before, after)
    for name in EMBED_GUIDES:
        path = root / name
        before, current = pending.get(path, (path.read_text(), None))
        text = before if current is None else current
        after, count = CARGO_TAG.subn(tag_replacement, text)
        if count != 1:
            raise ValueError(f"{name}: expected exactly one tagged plakous Cargo dependency")
        pending[path] = (before, after)
    for path, (before, after) in pending.items():
        if before != after:
            path.write_text(after)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("version")
    args = parser.parse_args()
    try:
        update(ROOT, args.version)
    except (OSError, ValueError) as error:
        parser.exit(1, f"pin-installer: {error}\n")


if __name__ == "__main__":
    main()
