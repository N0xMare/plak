"""Compare the facade and its first-party dependency APIs with reviewed snapshots."""

from __future__ import annotations

import argparse
import difflib
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
BASELINES = ROOT / "tests" / "fixtures" / "facade-api"
TOOL = "cargo-public-api"
PROFILES = (
    ("native-empty", "", None),
    ("native-openai", "openai", None),
    ("native-full", "full", None),
    ("wasm-worker", "openai,store", "wasm32-unknown-unknown"),
    (
        "wasm-gateway-client",
        "gateway-client,anthropic,openai,openai-compat,openrouter,xai",
        "wasm32-unknown-unknown",
    ),
)


def tool_version(tool: str) -> str:
    return subprocess.check_output([tool, "--version"], text=True).strip()


def pinned_tool() -> str:
    pins = (ROOT / "tools/gate/dev-tools.pins").read_text(encoding="utf-8")
    (version,) = [row.split()[1] for row in pins.splitlines() if row.startswith(f"{TOOL} ")]
    prefix = subprocess.check_output(
        [
            "bash",
            "-c",
            'source "$1"; plak_dev_tools_prefix "$2"',
            "prefix",
            str(ROOT / "tools/gate/dev-tools-prefix.sh"),
            str(ROOT),
        ],
        cwd=ROOT,
        text=True,
    ).strip()
    tool = shutil.which(TOOL, path=f"{prefix}/bin{os.pathsep}{os.environ.get('PATH', '')}")
    if tool is None or tool_version(tool) != f"{TOOL} {version}":
        raise SystemExit(f"{TOOL} {version} is required; run just dev-tools install-public-api")
    return tool


def render(portable_only: bool = False) -> dict[Path, str]:
    tool = pinned_tool()

    dest = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target")).resolve() / "public-api"
    environment = os.environ.copy()
    environment.pop("CARGO_BUILD_TARGET", None)
    metadata = json.loads(
        subprocess.check_output(
            ["cargo", "metadata", "--locked", "--offline", "--format-version", "1", "--no-deps"],
            cwd=ROOT,
            env=environment,
            text=True,
        )
    )
    libraries = {
        package["name"]: target["name"]
        for package in metadata["packages"]
        if package["source"] is None
        for target in package["targets"]
        if "lib" in target["kind"]
    }
    snapshots = {}
    for name, features, target in PROFILES:
        if portable_only and target is None:
            continue
        options = ["--locked", "--offline", "--no-default-features"]
        if features:
            options += ["--features", ",".join(f"plakous/{flag}" for flag in features.split(","))]
        if target:
            options += ["--target", target]
        print(f"== public facade API: {name} ==", flush=True)
        tree = subprocess.check_output(
            ["cargo", "tree", "-p", "plakous", "-e", "normal", "--prefix", "none", *options],
            cwd=ROOT,
            env=environment,
            text=True,
        )
        packages = sorted(
            libraries.keys() & {line.split()[0] for line in tree.splitlines() if line}
        )
        crates = [libraries[package] for package in packages]
        # Document the selected library roots together to preserve the facade's
        # feature unification. Do not document registry dependency APIs.
        doc_environment = dict(
            environment,
            RUSTC_BOOTSTRAP=",".join(crates),
            RUSTDOCFLAGS=(
                "-Z unstable-options --output-format json --document-hidden-items --cap-lints warn"
            ),
        )
        doc_environment.pop("CARGO_ENCODED_RUSTDOCFLAGS", None)
        subprocess.run(
            [
                "cargo",
                "doc",
                "--lib",
                "--no-deps",
                "--target-dir",
                str(dest),
                *(arg for package in packages for arg in ("-p", package)),
                *options,
            ],
            cwd=ROOT,
            env=doc_environment,
            check=True,
        )
        doc = (dest / target if target else dest) / "doc"
        sections = []
        for package, crate in zip(packages, crates, strict=True):
            api = subprocess.check_output(
                [
                    tool,
                    "public-api",
                    "--rustdoc-json",
                    str(doc / f"{crate}.json"),
                    "--color",
                    "never",
                    "-s",
                ],
                cwd=ROOT,
                text=True,
            )
            sections.append(f"# {package}\n{api}")
        snapshots[BASELINES / f"{name}.txt"] = "\n".join(sections)
    return snapshots


def regenerate() -> None:
    if sys.platform != "linux":
        raise SystemExit("Regenerate facade API snapshots on Linux.")
    for path, content in render().items():
        path.parent.mkdir(parents=True, exist_ok=True)
        if not path.exists() or path.read_text(encoding="utf-8") != content:
            path.write_text(content, encoding="utf-8")


def check(portable_only: bool = False) -> int:
    clean = True
    for path, actual in render(portable_only).items():
        if not path.is_file():
            print(f"Missing public API baseline: {path.relative_to(ROOT)}", file=sys.stderr)
            clean = False
            continue
        expected = path.read_text(encoding="utf-8")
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
    parser.add_argument("--portable-only", action="store_true")
    args = parser.parse_args()
    return check(args.portable_only or sys.platform == "darwin")


if __name__ == "__main__":
    raise SystemExit(main())
