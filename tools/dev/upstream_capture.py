"""Compare pinned and current native CLI request shapes using the local recorder."""

import difflib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from upstream_currency import GROK_ARTIFACTS, OUTPUT, ROOT, load, request, version_key


def capture_surface(directory, expected):
    pin = load(directory / "pin.json")
    if not re.search(rf"(?<![\d.]){re.escape(expected)}(?![\d.\w-])", pin["version"]):
        raise ValueError(f"expected native CLI {expected}, recorded {pin['version']}")
    if pin["credential_source"] != "synthetic isolated config; no existing login read":
        raise ValueError("only synthetic local captures can be compared")
    body = load(directory / "hello.request.json")
    headers = load(directory / "hello.headers.json")["headers"]
    return {
        "method": pin["request_method"],
        "path": pin["request_path"],
        "headers": sorted(
            [
                header["name"].lower(),
                re.sub(r"(127\.0\.0\.1|localhost):\d+", r"\1:<port>", header["value"]),
            ]
            for header in headers
            if header["name"].lower() not in {"content-length", "date"}
        ),
        "tools": body.get("tools", []),
        "system": body.get("system"),
        "instructions": body.get("instructions"),
        "system_messages": [
            message
            for key in ("messages", "input")
            if isinstance(body.get(key), list)
            for message in body[key]
            if isinstance(message, dict) and message.get("role") in {"system", "developer"}
        ],
    }


def surface_diff(before, after, left, right):
    def lines(surface):
        return (
            json.dumps(surface, indent=2, ensure_ascii=False, sort_keys=True) + "\n"
        ).splitlines(True)

    return "".join(difflib.unified_diff(lines(before), lines(after), left, right))


def install(ref, version, directory):
    version_key(version)
    home = directory / "home"
    home.mkdir(parents=True)
    env = {key: os.environ[key] for key in ("PATH", "LANG", "LC_ALL") if key in os.environ}
    env["HOME"] = str(home)
    source = ref["source"]
    if source["kind"] == "grok-channel":
        system = {"Linux": "linux", "Darwin": "macos"}[platform.system()]
        arch = {"x86_64": "x86_64", "arm64": "aarch64", "aarch64": "aarch64"}[platform.machine()]
        binary = directory / "bin/grok"
        binary.parent.mkdir()
        with (
            request(f"{GROK_ARTIFACTS}/grok-{version}-{system}-{arch}") as response,
            binary.open("wb") as dest,
        ):
            shutil.copyfileobj(response, dest)
        binary.chmod(0o755)
        return binary.parent
    package = ref.get("install_package") or source["package"]
    # Claude supplies a postinstall shim for the platform binary. Use the
    # platform package directly so no install scripts run for any vertical.
    if package == "@anthropic-ai/claude-code":
        system = {"Linux": "linux", "Darwin": "darwin"}[platform.system()]
        arch = {"x86_64": "x64", "arm64": "arm64", "aarch64": "arm64"}[platform.machine()]
        package = f"{package}-{system}-{arch}"
        if system == "linux" and platform.libc_ver()[0] != "glibc":
            package += "-musl"
    subprocess.run(
        [
            "npm",
            "install",
            "--ignore-scripts",
            "--no-audit",
            "--no-fund",
            "--registry=https://registry.npmjs.org",
            "--userconfig=/dev/null",
            f"--globalconfig={home / 'npmrc'}",
            "--prefix",
            str(directory),
            f"{package}@{version}",
        ],
        cwd=home,
        env=env,
        check=True,
        timeout=240,
    )
    modules = directory / "node_modules"
    if package.startswith("@anthropic-ai/claude-code-"):
        bin_dir = directory / "bin"
        bin_dir.mkdir()
        (bin_dir / "claude").symlink_to(modules / package / "claude")
        return bin_dir
    return modules / ".bin"


def record(name, ref, version, scratch, label):
    prefix = scratch / label
    binaries = install(ref, version, prefix)
    output = prefix / "capture"
    subprocess.run(
        [
            sys.executable,
            str(ROOT / "tools/prompts/native_compare_prompts.py"),
            name,
            "--output",
            str(output),
            "--workspace",
            str(scratch / "workspace"),
        ],
        env={"PATH": os.pathsep.join((str(binaries), os.environ.get("PATH", os.defpath)))},
        check=True,
        timeout=240,
    )
    return capture_surface(output / name, version)


def compare_captures(manifest, latest_versions, baseline):
    report = OUTPUT / "native.diff"
    failed = False
    with report.open("w") as dest:
        for name, ref in manifest.items():
            pinned = ref["version"]
            latest = latest_versions[name]
            dest.write(f"## {name} {pinned} -> {latest}\n")
            try:
                with tempfile.TemporaryDirectory(prefix="plak-upstream-") as tmp:
                    scratch = Path(tmp)
                    current = record(name, ref, latest, scratch, "latest")
                    if baseline is not None:
                        before = capture_surface(baseline / name, pinned)
                    elif pinned == latest:
                        before = current
                    else:
                        before = record(name, ref, pinned, scratch, "pinned")
                diff = surface_diff(before, current, f"{name}/{pinned}", f"{name}/{latest}")
                dest.write(diff or "No request-shape difference.\n")
            except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
                dest.write(f"Comparison failed: {error}\n")
                print(f"{name}: comparison failed: {error}", file=sys.stderr)
                failed = True
    print(f"local comparison: {report.relative_to(ROOT)}")
    return int(failed)
