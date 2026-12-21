"""Build in isolation and publish only complete, identifiable Worker bundles."""

import hashlib
import os
import shlex
import subprocess
import sys
import tempfile
from pathlib import Path

HOST = Path(__file__).resolve().parent
ROOT = HOST.parents[2]
FILES = (
    "plakd_cloudflare_bg.wasm",
    "plakd_cloudflare.js",
    "worker.mjs",
    "adapters.mjs",
    "gateway.mjs",
    "src/ingress.mjs",
    "src/access.mjs",
    "src/home.mjs",
)
MARKER = ".plak-bundle"


def identity(directory: Path, flavor: str) -> tuple[str, str]:
    digest = hashlib.sha256()
    for name in FILES:
        image = (directory / name).read_bytes()
        if not image or (name.endswith(".wasm") and not image.startswith(b"\0asm")):
            sys.exit(f"invalid bundle member: {name}")
        digest.update(len(image).to_bytes(8, "big"))
        digest.update(image)
    binary = f'export const binaryId = "{digest.hexdigest()[:12]}";\n'
    digest.update(flavor.encode())
    return binary, f"{flavor} {digest.hexdigest()}\n"


def verify(directory: Path, release: bool = False) -> None:
    allowed = {
        *FILES,
        "src",
        MARKER,
        "binary-id.mjs",
        "plakd_cloudflare.d.ts",
        "plakd_cloudflare_bg.wasm.d.ts",
    }
    if directory.is_symlink() or any(
        p.is_symlink() or str(p.relative_to(directory)) not in allowed for p in directory.rglob("*")
    ):
        sys.exit(f"unexpected files in bundle: {directory}")
    marker = (directory / MARKER).read_text()
    flavor = marker.partition(" ")[0]
    if flavor not in ("release", "offline", "fixture") or (release and flavor != "release"):
        sys.exit("wrong bundle flavor")
    if ((directory / "binary-id.mjs").read_text(), marker) != identity(directory, flavor):
        sys.exit("bundle identity mismatch")


def build(output: Path) -> None:
    output.parent.mkdir(parents=True, exist_ok=True)
    if output.is_symlink():
        sys.exit("bundle output cannot be a symlink")
    if output.exists() and any(output.iterdir()):
        verify(output)
    env = os.environ.copy()
    release = env.get("PLAK_HOSTED_FLAVOR") == "release"
    if release:
        env.pop("PLAK_CLOUDFLARE_FEATURES", None)
    flavor = (
        "release" if release else "fixture" if env.get("PLAK_CLOUDFLARE_FEATURES") else "offline"
    )
    cargo = Path(env.get("CARGO_HOME", Path.home() / ".cargo")).resolve()
    target = Path(env.get("CARGO_TARGET_DIR", ROOT / "target")).resolve()
    flags = env.get("CARGO_ENCODED_RUSTFLAGS", "\x1f".join(env.get("RUSTFLAGS", "").split()))
    env["CC_SHELL_ESCAPED_FLAGS"] = "1"
    for path, dest in sorted(
        [(cargo, "/cargo"), (ROOT, "/plak"), (target, "/target")], key=lambda p: len(str(p[0]))
    ):
        mapping = f"{path}={dest}"
        flags += ("\x1f" if flags else "") + "--remap-path-prefix=" + mapping
        for key in ("CFLAGS_wasm32_unknown_unknown", "CXXFLAGS_wasm32_unknown_unknown"):
            env[key] = env.get(key, "") + " " + shlex.quote("-ffile-prefix-map=" + mapping)
    env["CARGO_ENCODED_RUSTFLAGS"] = flags
    with tempfile.TemporaryDirectory(dir=output.parent) as tmp:
        stage = Path(tmp) / "new"
        stage.mkdir()
        subprocess.run(["sh", HOST / "compile.sh", stage], cwd=ROOT, env=env, check=True)
        binary, marker = identity(stage, flavor)
        (stage / "binary-id.mjs").write_text(binary)
        (stage / MARKER).write_text(marker)
        verify(stage, release)
        old = Path(tmp) / "old"
        if output.exists():
            if any(output.iterdir()):
                verify(output)
            output.rename(old)
        try:
            stage.rename(output)
        except OSError:
            if old.exists() and not output.exists():
                old.rename(output)
            raise


if __name__ == "__main__":
    try:
        (build if sys.argv[1] == "build" else verify)(Path(sys.argv[2]).absolute())
    except (OSError, subprocess.CalledProcessError) as error:
        sys.exit(f"bundle refused: {error}")
