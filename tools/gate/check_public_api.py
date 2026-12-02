"""Compare the documented facade API with its reviewed, derived snapshots."""

from __future__ import annotations

import argparse
import difflib
import os
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
BASELINES = ROOT / "tests" / "fixtures" / "facade-api"
TOOL = "cargo-public-api"
VERSION = "0.53.0"
PROFILES = (
    ("native-empty", "", None),
    ("native-openai", "openai", None),
    ("native-full", "full", None),
    ("wasm-worker", "openai,store", "wasm32-unknown-unknown"),
)


def tool_version(tool: str) -> str:
    return subprocess.check_output([tool, "--version"], text=True).strip()


def install(prefix: Path) -> None:
    tool = prefix / "bin" / TOOL
    if tool.is_file() and tool_version(str(tool)) == f"{TOOL} {VERSION}":
        return
    subprocess.run(
        ["cargo", "install", "--locked", "--version", VERSION, "--root", str(prefix), TOOL],
        cwd=ROOT,
        env=dict(os.environ, CARGO_TARGET_DIR=str(prefix / "build")),
        check=True,
    )


def render() -> dict[Path, str]:
    local = ROOT / ".dev-tools" / "bin" / TOOL
    tool = str(local) if local.is_file() else shutil.which(TOOL)
    if tool is None or tool_version(tool) != f"{TOOL} {VERSION}":
        raise SystemExit(f"{TOOL} {VERSION} is required; run just dev-tools install-public-api")

    dest = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target")).resolve() / "public-api"
    environment = os.environ.copy()
    # Use the repository Rust pin for the build and its unstable JSON format
    # only when documenting the facade. Dependencies get no feature bypass.
    environment.pop("CARGO_BUILD_TARGET", None)
    environment["RUSTC_BOOTSTRAP"] = "plakous"
    snapshots = {}
    for name, features, target in PROFILES:
        command = [
            "cargo",
            "rustdoc",
            "--locked",
            "--offline",
            "--lib",
            "-p",
            "plakous",
            "--target-dir",
            str(dest),
            "--no-default-features",
        ]
        if features:
            command += ["--features", features]
        if target:
            command += ["--target", target]
        print(f"== public facade API: {name} ==", flush=True)
        subprocess.run(
            [*command, "--", "-Z", "unstable-options", "--output-format", "json"],
            cwd=ROOT,
            env=environment,
            check=True,
        )
        rustdoc = (dest / target if target else dest) / "doc" / "plakous.json"
        api = subprocess.check_output(
            [tool, "public-api", "--rustdoc-json", str(rustdoc), "--color", "never", "-s"],
            cwd=ROOT,
            text=True,
        )
        snapshots[BASELINES / f"{name}.txt"] = api
    return snapshots


def regenerate() -> None:
    for path, content in render().items():
        path.parent.mkdir(parents=True, exist_ok=True)
        if not path.exists() or path.read_text(encoding="utf-8") != content:
            path.write_text(content, encoding="utf-8")


def check() -> int:
    clean = True
    for path, actual in render().items():
        expected = path.read_text(encoding="utf-8") if path.exists() else ""
        if expected == actual:
            continue
        clean = False
        sys.stderr.writelines(
            difflib.unified_diff(
                expected.splitlines(keepends=True),
                actual.splitlines(keepends=True),
                fromfile=str(path.relative_to(ROOT)),
                tofile="current facade",
                n=0,
            )
        )
    if not clean:
        print("Review the API changes, then run just regenerate public-api.", file=sys.stderr)
    return 0 if clean else 1


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--install", type=Path, metavar="PREFIX")
    args = parser.parse_args()
    if args.install is not None:
        install(args.install)
        return 0
    return check()


if __name__ == "__main__":
    raise SystemExit(main())
