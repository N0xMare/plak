"""Rehearse or publish the crates.io cohort."""

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from graphlib import TopologicalSorter
from pathlib import Path
from urllib.error import HTTPError
from urllib.request import urlopen

ROOT = Path(__file__).resolve().parents[2]
MAX_CRATE_BYTES = 10 * 1024 * 1024


def cohort(metadata: dict) -> list[dict]:
    packages = {
        pkg["name"]: pkg for pkg in metadata["packages"] if pkg["publish"] in (None, ["crates-io"])
    }
    dependencies = {
        name: sorted(
            {
                dep["name"]
                for dep in pkg["dependencies"]
                if dep["kind"] != "dev" and dep["name"] in packages
            }
        )
        for name, pkg in sorted(packages.items())
    }
    return [packages[name] for name in TopologicalSorter(dependencies).static_order()]


def indexed(name: str, version: str) -> bool:
    # The crates.io sparse index uses the crate name's lowercase prefix.
    name = name.lower()
    match len(name):
        case 1 | 2:
            path = f"{len(name)}/{name}"
        case 3:
            path = f"3/{name[0]}/{name}"
        case _:
            path = f"{name[:2]}/{name[2:4]}/{name}"
    try:
        with urlopen(f"https://index.crates.io/{path}", timeout=30) as response:
            return any(json.loads(line)["vers"] == version for line in response)
    except HTTPError as error:
        if error.code != 404:
            raise
        return False


def git_dependencies(pkg: dict) -> list[str]:
    return sorted(
        {
            dep["name"]
            for dep in pkg["dependencies"]
            if dep["kind"] != "dev" and (dep.get("source") or "").startswith("git+")
        }
    )


def rehearse(parser: argparse.ArgumentParser, packages: list[dict], target: Path) -> None:
    git_pinned = {pkg["name"]: git_dependencies(pkg) for pkg in packages if git_dependencies(pkg)}
    rehearsed = [pkg for pkg in packages if pkg["name"] not in git_pinned]
    for name, deps in sorted(git_pinned.items()):
        print(
            f"Skipping {name} packaging rehearsal: non-dev git dependencies ({', '.join(deps)})",
            flush=True,
        )
    if not rehearsed:
        return
    # Cargo keys the overlay's unpacked sources and its registry-package fingerprints by
    # name and version only, so a reused CARGO_HOME or target directory verifies against a
    # stale cohort once any rehearsal has packaged the same version. A fresh target
    # directory and a scratch CARGO_HOME that shares only the immutable registry cache keep
    # every verification on the cohort packaged by this run.
    target = target / "crates-rehearsal"
    shutil.rmtree(target, ignore_errors=True)
    cargo_home = Path(os.environ.get("CARGO_HOME") or Path.home() / ".cargo")
    with tempfile.TemporaryDirectory(prefix="crates-rehearsal-") as scratch:
        home = Path(scratch)
        for entry in ("config.toml", "config", "git", "registry/index", "registry/cache"):
            if (cargo_home / entry).exists():
                (home / entry).parent.mkdir(parents=True, exist_ok=True)
                (home / entry).symlink_to(cargo_home / entry)
        sources = home / "registry/src"
        sources.mkdir(parents=True)
        # Overlay sources are unpacked under a fresh name; published dependencies reuse theirs.
        for source in (cargo_home / "registry/src").glob("index.*"):
            (sources / source.name).symlink_to(source)
        # A single invocation stages the selected crates in Cargo's local registry overlay,
        # then builds the extracted archives against that overlay, not workspace paths.
        subprocess.run(
            [
                "cargo",
                "package",
                "--offline",
                "--locked",
                "--allow-dirty",
                "--all-features",
                "--target-dir",
                str(target),
                *(arg for pkg in rehearsed for arg in ("-p", pkg["name"])),
            ],
            cwd=ROOT,
            env=dict(os.environ, CARGO_HOME=str(home)),
            check=True,
        )
    for pkg in rehearsed:
        archive = target / "package" / f"{pkg['name']}-{pkg['version']}.crate"
        size = archive.stat().st_size
        if size > MAX_CRATE_BYTES:
            parser.exit(1, f"{archive.name}: {size} bytes exceeds crates.io's 10 MiB limit\n")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--publish", action="store_true", help="upload to crates.io (final tag only)"
    )
    args = parser.parse_args()
    metadata = json.loads(
        subprocess.check_output(
            ["cargo", "metadata", "--offline", "--locked", "--no-deps", "--format-version", "1"],
            cwd=ROOT,
        )
    )
    packages = cohort(metadata)
    if not packages:
        parser.error("no publishable workspace packages")
    if not args.publish:
        rehearse(parser, packages, Path(metadata["target_directory"]))
        return
    version = next(pkg["version"] for pkg in packages if pkg["name"] == "plakous")
    tag = f"v{version}"
    if os.environ.get("GITHUB_REF_NAME") != tag or not re.fullmatch(
        r"v[0-9]+\.[0-9]+\.[0-9]+", tag
    ):
        parser.error(f"publication requires the final tag {tag} in GITHUB_REF_NAME")
    git_pinned = {pkg["name"]: git_dependencies(pkg) for pkg in packages if git_dependencies(pkg)}
    if git_pinned:
        details = "; ".join(
            f"{name} ({', '.join(deps)})" for name, deps in sorted(git_pinned.items())
        )
        print(
            f"Skipping crates.io cohort publication while git dependencies remain: {details}",
            flush=True,
        )
        return
    if not os.environ.get("CARGO_REGISTRY_TOKEN"):
        parser.error("CARGO_REGISTRY_TOKEN is required to publish")
    if subprocess.check_output(["git", "status", "--porcelain"], cwd=ROOT):
        parser.error("publication requires a clean working tree")
    for pkg in packages:
        name, version = pkg["name"], pkg["version"]
        if indexed(name, version):
            print(f"Skipping {name} {version}: already on crates.io", flush=True)
            continue
        result = subprocess.run(
            ["cargo", "publish", "--registry", "crates-io", "--locked", "-p", name],
            cwd=ROOT,
            stderr=subprocess.PIPE,
            text=True,
            check=False,
        )
        sys.stderr.write(result.stderr)
        if result.returncode:
            # The upload endpoint can know about a version before the sparse CDN index does.
            diagnostics = [
                line.strip().removeprefix("error: ") for line in result.stderr.splitlines()
            ]
            if any(
                line == f"crate version `{version}` is already uploaded"
                or line.startswith(
                    (
                        f"crate {name}@{version} already exists on ",
                        f"crate {name} v{version} already exists on ",
                    )
                )
                for line in diagnostics
            ):
                print(f"Skipping {name} {version}: already on crates.io", flush=True)
                continue
            result.check_returncode()


if __name__ == "__main__":
    main()
