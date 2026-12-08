import shutil
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools/build"))
import artifact_manifest as manifests  # noqa: E402

REVISION = "1" * 40
LINUX = "x86_64-unknown-linux-musl"
TOOLCHAIN = {
    "cargo": {"release": "1.100.0", "commit_hash": "a" * 9},
    "rustc": {
        "release": "1.100.0",
        "commit_hash": "b" * 40,
        "host": "x86_64-unknown-linux-gnu",
        "llvm_version": "23.1.5",
    },
}


def executable(name, version="0.0.2"):
    """A stand-in shipping executable: `--version` answers as clap prints it."""
    return (
        "#!/bin/sh\n"
        'case "$*" in\n'
        f'  --version) echo "{name} {version}" ;;\n'
        "  *) exit 2 ;;\n"
        "esac\n"
    )


def copy_emitter(repo, version="0.0.2"):
    relative = "tools/build/artifact_manifest.py"
    shutil.copy(ROOT / relative, repo / relative)
    (repo / "Cargo.toml").write_text(f'[workspace.package]\nversion = "{version}"\n')
    (repo / "Cargo.lock").write_text("fixture\n")


def manifest(directory):
    return manifests.make_manifest(directory, LINUX, REVISION, "0.0.2", "3" * 64, TOOLCHAIN)
