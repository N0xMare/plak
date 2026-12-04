"""Rehearse or publish the crates.io cohort."""

import argparse
import json
import os
import subprocess
from graphlib import TopologicalSorter
from pathlib import Path
from urllib.error import HTTPError
from urllib.request import urlopen

ROOT = Path(__file__).resolve().parents[2]


def cohort() -> list[dict]:
    metadata = json.loads(
        subprocess.check_output(
            ["cargo", "metadata", "--offline", "--locked", "--no-deps", "--format-version", "1"],
            cwd=ROOT,
        )
    )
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


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--publish", action="store_true", help="upload to crates.io (tag job only)")
    args = parser.parse_args()
    packages = cohort()
    if not packages:
        parser.error("no publishable workspace packages")
    if not args.publish:
        # A single invocation stages the selected crates in Cargo's local registry overlay,
        # then builds the extracted archives against that overlay, not workspace paths.
        subprocess.run(
            [
                "cargo",
                "package",
                "--offline",
                "--locked",
                "--all-features",
                *(arg for pkg in packages for arg in ("-p", pkg["name"])),
            ],
            cwd=ROOT,
            check=True,
        )
        return
    if not os.environ.get("CARGO_REGISTRY_TOKEN"):
        parser.error("CARGO_REGISTRY_TOKEN is required to publish")
    for pkg in packages:
        name, version = pkg["name"], pkg["version"]
        if indexed(name, version):
            print(f"Skipping {name} {version}: already on crates.io", flush=True)
            continue
        subprocess.run(
            ["cargo", "publish", "--registry", "crates-io", "--locked", "-p", name],
            cwd=ROOT,
            check=True,
        )


if __name__ == "__main__":
    main()
