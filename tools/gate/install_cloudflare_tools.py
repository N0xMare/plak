"""Install the exact hosted gate binaries from verified release archives."""

import hashlib
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tarfile
import tempfile
from urllib.request import urlopen

PINS = Path(__file__).with_name("dev-tools.pins")
TARGETS = {
    ("Linux", "x86_64"): "x86_64-unknown-linux-gnu",
    ("Darwin", "arm64"): "aarch64-apple-darwin",
}


def install(prefix: Path, name: str, target: str, pins: list[list[str]]) -> None:
    [(_, version, _, digest, url)] = [
        pin for pin in pins if len(pin) == 5 and pin[0] == name and pin[2] == target
    ]
    member, expected = (
        ("package/bin/workerd", f"workerd {version}")
        if name == "workerd"
        else (
            f"binaryen-version_{version}/bin/wasm-opt",
            f"wasm-opt version {version} (version_{version})",
        )
    )
    destination = prefix / "bin" / name
    if destination.is_file():
        installed = subprocess.run([str(destination), "--version"], text=True, capture_output=True)
        if installed.returncode == 0 and installed.stdout.strip() == expected:
            return
    destination.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=destination.parent) as scratch:
        archive = Path(scratch) / "archive"
        with urlopen(url, timeout=60) as source, archive.open("wb") as output:
            shutil.copyfileobj(source, output)
        with archive.open("rb") as source:
            if hashlib.file_digest(source, "sha256").hexdigest() != digest:
                raise SystemExit(f"{name}: release archive checksum mismatch")
        binary = Path(scratch) / name
        with tarfile.open(archive, "r:gz") as release, binary.open("wb") as output:
            source = release.extractfile(member)
            if source is None:
                raise SystemExit(f"{name}: release archive is missing {member}")
            with source:
                shutil.copyfileobj(source, output)
        binary.chmod(0o755)
        actual = subprocess.check_output([str(binary), "--version"], text=True).strip()
        if actual != expected:
            raise SystemExit(f"{name}: expected {expected}, found {actual}")
        binary.replace(destination)


if __name__ == "__main__":
    target = TARGETS.get((platform.system(), platform.machine()))
    if target is None:
        raise SystemExit("no pinned Cloudflare tools for this platform")
    pins = [line.split() for line in PINS.read_text().splitlines()]
    for tool in ("workerd", "wasm-opt"):
        install(Path(sys.argv[1]), tool, target, pins)
