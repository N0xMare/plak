"""Release tarballs, the release build scripts and install.sh.

The suite does not compile Rust. One test reads the locked offline `cargo tree`
closures of the release builds; nothing here uses the network.

install.sh runs under /bin/sh against a local HTTP server laid out like GitHub
Releases, with `uname` and `gh` stubbed so the selected triple and the
attestation step are deterministic on every host.
"""

from __future__ import annotations

import hashlib
import http.server
import json
import os
import pathlib
import shlex
import shutil
import struct
import subprocess
import sys
import tarfile
import tempfile
import threading
import unittest
from unittest.mock import patch

from tests.tooling.shipping_fixture import REVISION, copy_emitter, executable

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools/release"))
import crates_registry
import pin_installer
import release_tarball

VERSION = "0.0.2"
LINUX = "x86_64-unknown-linux-musl"
DARWIN = "aarch64-apple-darwin"
EXECUTABLES = ("plak", "plak-gateway", "plak-runner")
HOST_EXECUTABLES = ("plak-host",)
ALL_EXECUTABLES = (*EXECUTABLES, *HOST_EXECUTABLES)


def sha(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def executable_bytes(name: str, tag: str = "one") -> bytes:
    return f'#!/bin/sh\necho "{name} {tag}"\n'.encode()


def write_executables(directory: pathlib.Path, tag: str = "one") -> None:
    directory.mkdir(parents=True, exist_ok=True)
    for name in ALL_EXECUTABLES:
        (directory / name).write_bytes(executable_bytes(name, tag))
        (directory / name).chmod(0o755)
    (directory / "manifest.json").write_text(f'{{"fixture":"{tag}"}}\n')


def fake_metadata(base: pathlib.Path) -> dict:
    """plak-gateway -> plakous; plak-runner -> registry
    `left`; `left` -> `deep`; plak -> `left`.

    `testonly` is a dev edge and `buildonly` is a build edge; neither is linked.
    """

    def package(
        name: str, directory: pathlib.Path, source: str | None, license_: str, files: dict[str, str]
    ) -> dict:
        directory.mkdir(parents=True, exist_ok=True)
        (directory / "Cargo.toml").write_text("")
        for file, text in files.items():
            path = directory / file
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text)
        return {
            "id": f"{name}-id",
            "name": name,
            "version": "1.0.0",
            "source": source,
            "license": license_,
            "repository": f"https://example.invalid/{name}",
            "manifest_path": str(directory / "Cargo.toml"),
        }

    registry = "registry+https://github.com/rust-lang/crates.io-index"
    packages = [
        package("plak-gateway", base / "ws/bin/plak-gateway", None, "MIT", {"LICENSE": "ours"}),
        package("plak-runner", base / "ws/bin/plak-runner", None, "MIT", {"LICENSE": "ours"}),
        package("plak-host", base / "ws/bin/plak-host", None, "MIT", {"LICENSE": "ours"}),
        package("plak", base / "ws/bin/plak", None, "MIT", {"LICENSE": "ours"}),
        package(
            "plakous",
            base / "ws/crates/plakous",
            None,
            "MIT",
            {
                "LICENSE": "facade MIT",
                "NOTICE": "pi 1.1.0; Copyright (c) 2025 Mario Zechner",
            },
        ),
        package(
            "left",
            base / "registry/left",
            registry,
            "MIT OR Apache-2.0",
            {"LICENSE-MIT": "mit", "LICENSE-APACHE": "apache", "src.rs": ""},
        ),
        package("deep", base / "registry/deep", registry, "BSD-3-Clause", {"COPYING": "bsd"}),
        package(
            "micro-monty",
            base / "registry/micro-monty",
            registry,
            "MIT",
            {"LICENSE": "monty mit"},
        ),
        package("testonly", base / "registry/testonly", registry, "MIT", {"LICENSE": "x"}),
        package("buildonly", base / "registry/buildonly", registry, "MIT", {"LICENSE": "x"}),
    ]
    normal = [{"kind": None, "target": None}]

    def node(id_: str, *deps: tuple[str, list]) -> dict:
        return {"id": id_, "deps": [{"pkg": dep, "dep_kinds": kinds} for dep, kinds in deps]}

    nodes = [
        node(
            "plak-gateway-id",
            ("plakous-id", normal),
            ("testonly-id", [{"kind": "dev", "target": None}]),
            ("buildonly-id", [{"kind": "build", "target": None}]),
        ),
        node("plak-runner-id", ("left-id", normal)),
        node("plak-host-id", ("plakous-id", normal), ("micro-monty-id", normal)),
        node("plak-id", ("left-id", normal)),
        node("plakous-id"),
        node("left-id", ("deep-id", normal)),
        node("deep-id"),
        node("micro-monty-id"),
        node("testonly-id"),
        node("buildonly-id"),
    ]
    members = [
        "plak-gateway-id",
        "plak-runner-id",
        "plak-host-id",
        "plak-id",
        "plakous-id",
    ]
    return {
        "packages": packages,
        "resolve": {"nodes": nodes},
        "workspace_members": members,
        "workspace_root": str(base / "ws"),
    }


def make_release(
    base: pathlib.Path,
    triple: str = LINUX,
    tag: str = "one",
    *,
    include_host: bool = False,
    version: str = VERSION,
) -> pathlib.Path:
    """A release directory with releases/download/v<version>/{tarball(s),SHA256SUMS}."""
    artifacts = base / f"artifacts-{version}-{triple}-{tag}"
    write_executables(artifacts, tag)
    out = base / "site/releases/download" / f"v{version}"
    metadata = fake_metadata(base / "meta")
    release_tarball.pack(version, triple, artifacts, out, 1_700_000_000, metadata, static=False)
    if include_host:
        release_tarball.pack_host(
            version, triple, artifacts, out, 1_700_000_000, metadata, static=False
        )
    return out


class Server:
    """Serves `site/`; /releases/latest redirects to /releases/tag/v<VERSION>."""

    def __init__(self, root: pathlib.Path) -> None:
        class Handler(http.server.SimpleHTTPRequestHandler):
            def __init__(self, *args, **kwargs):
                super().__init__(*args, directory=str(root), **kwargs)

            def do_GET(self):
                if self.path == "/releases/latest":
                    self.send_response(302)
                    self.send_header("Location", f"/releases/tag/v{VERSION}")
                    self.end_headers()
                elif self.path == f"/releases/tag/v{VERSION}":
                    self.send_response(200)
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                else:
                    super().do_GET()

            def log_message(self, *args):
                pass

        self.httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.httpd.server_address[1]}"
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)
        self.thread.start()

    def close(self) -> None:
        self.httpd.shutdown()
        self.httpd.server_close()


class ReleaseTarballTests(unittest.TestCase):
    def setUp(self) -> None:
        self.base = pathlib.Path(tempfile.mkdtemp()).resolve()
        self.addCleanup(shutil.rmtree, self.base)

    def test_tarball_layout_licenses_and_determinism(self) -> None:
        out = make_release(self.base)
        tarball = out / f"plak-{VERSION}-{LINUX}.tar.gz"
        first = tarball.read_bytes()
        make_release(self.base)
        self.assertEqual(tarball.read_bytes(), first)
        stem = f"plak-{VERSION}-{LINUX}"
        with tarfile.open(tarball) as archive:
            members = {member.name: member for member in archive.getmembers()}
            self.assertEqual(
                sorted(members),
                sorted(
                    [
                        stem,
                        f"{stem}/LICENSE",
                        f"{stem}/THIRD-PARTY",
                        f"{stem}/plak",
                        f"{stem}/plak-gateway",
                        f"{stem}/plak-runner",
                        f"{stem}/manifest.json",
                        f"{stem}/licenses",
                        f"{stem}/licenses/deep-1.0.0",
                        f"{stem}/licenses/deep-1.0.0/COPYING",
                        f"{stem}/licenses/left-1.0.0",
                        f"{stem}/licenses/left-1.0.0/LICENSE-APACHE",
                        f"{stem}/licenses/left-1.0.0/LICENSE-MIT",
                        f"{stem}/licenses/plakous-1.0.0",
                        f"{stem}/licenses/plakous-1.0.0/LICENSE",
                        f"{stem}/licenses/plakous-1.0.0/NOTICE",
                    ]
                ),
            )
            for name in EXECUTABLES:
                self.assertEqual(members[f"{stem}/{name}"].mode, 0o755)
                self.assertEqual(
                    archive.extractfile(f"{stem}/{name}").read(), executable_bytes(name)
                )
            self.assertEqual(
                {(m.uid, m.gid, m.uname, m.mtime) for m in members.values()},
                {(0, 0, "", 1_700_000_000)},
            )
            facade = f"{stem}/licenses/plakous-1.0.0"
            for name, expected in {
                "LICENSE": b"facade MIT",
                "NOTICE": b"pi 1.1.0; Copyright (c) 2025 Mario Zechner",
            }.items():
                self.assertEqual(archive.extractfile(f"{facade}/{name}").read(), expected)
            third_party = archive.extractfile(f"{stem}/THIRD-PARTY").read().decode()
            self.assertEqual(
                archive.extractfile(f"{stem}/LICENSE").read(), (ROOT / "LICENSE").read_bytes()
            )
        listed = [line.split()[0] for line in third_party.splitlines()[3:]]
        self.assertEqual(listed, ["deep", "left", "plakous"])
        self.assertIn("left 1.0.0  MIT OR Apache-2.0  https://example.invalid/left", third_party)
        self.assertIn("plakous 1.0.0  MIT", third_party)
        self.assertEqual(
            (out / "SHA256SUMS").read_text(), f"{sha(first)}  plak-{VERSION}-{LINUX}.tar.gz\n"
        )

    def test_sums_cover_every_tarball_and_wire_schema_in_the_directory(self) -> None:
        make_release(self.base)
        out = make_release(self.base, "aarch64-apple-darwin")
        names = [line.split()[1] for line in (out / "SHA256SUMS").read_text().splitlines()]
        self.assertEqual(
            names,
            [f"plak-{VERSION}-aarch64-apple-darwin.tar.gz", f"plak-{VERSION}-{LINUX}.tar.gz"],
        )
        schema = out / f"plak-{VERSION}-{LINUX}-wire-schema.json"
        schema.write_text('{"wire_version":9,"binary_id":"release-fixture"}\n')
        release_tarball.write_sums(out)
        sums = (out / "SHA256SUMS").read_text()
        self.assertIn(f"{hashlib.sha256(schema.read_bytes()).hexdigest()}  {schema.name}\n", sums)

    def test_separate_host_tarball_layout_determinism_and_shared_sums(self) -> None:
        out = make_release(self.base, include_host=True)
        primary = out / f"plak-{VERSION}-{LINUX}.tar.gz"
        host = out / f"plak-host-{VERSION}-{LINUX}.tar.gz"
        first_host = host.read_bytes()
        make_release(self.base, include_host=True)
        self.assertEqual(host.read_bytes(), first_host)
        stem = f"plak-host-{VERSION}-{LINUX}"
        with tarfile.open(host) as archive:
            members = {member.name: member for member in archive.getmembers()}
            self.assertEqual(
                sorted(members),
                sorted(
                    [
                        stem,
                        f"{stem}/LICENSE",
                        f"{stem}/THIRD-PARTY",
                        f"{stem}/plak-host",
                        f"{stem}/manifest.json",
                        f"{stem}/licenses",
                        f"{stem}/licenses/micro-monty-1.0.0",
                        f"{stem}/licenses/micro-monty-1.0.0/LICENSE",
                        f"{stem}/licenses/micro-monty-1.0.0/LICENSE-PSF-2.0",
                        f"{stem}/licenses/micro-monty-1.0.0/LICENSE-Unicode-3.0",
                        f"{stem}/licenses/micro-monty-1.0.0/NOTICE",
                        f"{stem}/licenses/plakous-1.0.0",
                        f"{stem}/licenses/plakous-1.0.0/LICENSE",
                        f"{stem}/licenses/plakous-1.0.0/NOTICE",
                    ]
                ),
            )
            self.assertEqual(members[f"{stem}/plak-host"].mode, 0o755)
            self.assertEqual(
                archive.extractfile(f"{stem}/plak-host").read(), executable_bytes("plak-host")
            )
            third_party = archive.extractfile(f"{stem}/THIRD-PARTY").read().decode()
        self.assertIn(f"linked into plak-host for {LINUX}.", third_party)
        listed = [line.split()[0] for line in third_party.splitlines()[3:]]
        self.assertEqual(listed, ["micro-monty", "plakous"])
        # Primary tarball remains lean: no plak-host binary or micro-monty notices.
        with tarfile.open(primary) as archive:
            names = archive.getnames()
            self.assertFalse(any("plak-host" in name or "micro-monty" in name for name in names))
        sums = (out / "SHA256SUMS").read_text()
        self.assertEqual(
            sums,
            f"{sha(primary.read_bytes())}  {primary.name}\n{sha(first_host)}  {host.name}\n",
        )

    def test_require_static_refuses_an_elf_with_a_program_interpreter(self) -> None:
        def elf(interp: bool) -> bytes:
            header = bytearray(64)
            header[:6] = b"\x7fELF\x02\x01"
            struct.pack_into("<Q", header, 0x20, 64)
            struct.pack_into("<HH", header, 0x36, 56, 2)
            phdrs = struct.pack("<I52x", 1) + struct.pack("<I52x", 3 if interp else 6)
            return bytes(header) + phdrs

        artifacts = self.base / "artifacts"
        write_executables(artifacts)
        metadata = fake_metadata(self.base / "meta")
        for name in ALL_EXECUTABLES:
            (artifacts / name).write_bytes(elf(False))
        release_tarball.pack(VERSION, LINUX, artifacts, self.base / "ok", 0, metadata, static=True)
        release_tarball.pack_host(
            VERSION, LINUX, artifacts, self.base / "ok", 0, metadata, static=True
        )
        (artifacts / "plak-runner").write_bytes(elf(True))
        with self.assertRaisesRegex(
            release_tarball.ReleaseError, "plak-runner: dynamically linked"
        ):
            release_tarball.pack(
                VERSION, LINUX, artifacts, self.base / "no", 0, metadata, static=True
            )
        (artifacts / "plak-host").write_bytes(elf(True))
        with self.assertRaisesRegex(release_tarball.ReleaseError, "plak-host: dynamically linked"):
            release_tarball.pack_host(
                VERSION, LINUX, artifacts, self.base / "no", 0, metadata, static=True
            )
        truncated = bytearray(64)
        truncated[:6] = b"\x7fELF\x02\x01"
        struct.pack_into("<Q", truncated, 0x20, 64)
        struct.pack_into("<HH", truncated, 0x36, 56, 2)
        (artifacts / "plak-host").write_bytes(bytes(truncated))
        with self.assertRaisesRegex(
            release_tarball.ReleaseError, "plak-host: truncated or invalid ELF"
        ):
            release_tarball.pack_host(
                VERSION, LINUX, artifacts, self.base / "no", 0, metadata, static=True
            )
        self.assertFalse((self.base / "no").exists())

    def test_tree_lines_keep_name_and_version_and_drop_suffixes(self) -> None:
        text = "\n".join(
            [
                "plak-gateway v0.0.2 (/tmp/plak-gateway)",
                "serde v1.0.229",
                "serde v1.0.229 (*)",
                "clap_derive v4.6.7 (proc-macro)",
                "toml v1.1.8+spec-1.1.0",
                "left v1.0.0 (/tmp/left) (*)",
                "",
            ]
        )
        self.assertEqual(
            release_tarball.parse_tree_packages(text),
            {
                ("plak-gateway", "0.0.2"),
                ("serde", "1.0.229"),
                ("clap_derive", "4.6.7"),
                ("toml", "1.1.8+spec-1.1.0"),
                ("left", "1.0.0"),
            },
        )
        with self.assertRaisesRegex(release_tarball.ReleaseError, "unparsed"):
            release_tarball.parse_tree_package("not a package")

    def test_exact_closure_drops_unified_edges(self) -> None:
        metadata = fake_metadata(self.base / "meta")
        registry = "registry+https://github.com/rust-lang/crates.io-index"
        for name in ("jj-lib", "gix"):
            directory = self.base / "meta" / "registry" / name
            directory.mkdir(parents=True)
            (directory / "Cargo.toml").write_text("")
            (directory / "LICENSE").write_text(name)
            metadata["packages"].append(
                {
                    "id": f"{name}-id",
                    "name": name,
                    "version": "1.0.0",
                    "source": registry,
                    "license": "Apache-2.0",
                    "repository": f"https://example.invalid/{name}",
                    "manifest_path": str(directory / "Cargo.toml"),
                }
            )
            metadata["resolve"]["nodes"].append({"id": f"{name}-id", "deps": []})
            for node in metadata["resolve"]["nodes"]:
                if node["id"] == "plak-gateway-id":
                    node["deps"].append(
                        {"pkg": f"{name}-id", "dep_kinds": [{"kind": None, "target": None}]}
                    )
        unified = [package["name"] for package in release_tarball.third_party(metadata)]
        self.assertEqual(unified, ["deep", "gix", "jj-lib", "left", "plakous"])
        linked = {
            ("plak-gateway", "1.0.0"),
            ("plak-runner", "1.0.0"),
            ("plak", "1.0.0"),
            ("plakous", "1.0.0"),
            ("left", "1.0.0"),
            ("deep", "1.0.0"),
        }
        exact = [package["name"] for package in release_tarball.third_party(metadata, linked)]
        self.assertEqual(exact, ["deep", "left", "plakous"])
        metadata["packages"].append(dict(metadata["packages"][-1], id="gix-other"))
        with self.assertRaisesRegex(release_tarball.ReleaseError, "ambiguous package gix"):
            release_tarball.third_party(metadata, linked | {("gix", "1.0.0")})
        with self.assertRaisesRegex(release_tarball.ReleaseError, "not in metadata"):
            release_tarball.third_party(metadata, linked | {("missing", "9.9.9")})

    def test_release_tree_commands_match_the_artifacts_build(self) -> None:
        commands = [
            release_tarball.release_tree_command(DARWIN, packages)
            for packages in release_tarball.RELEASE_RESOLUTIONS
        ]
        # One Cargo resolution per executable, as shipping-artifacts.sh builds them.
        self.assertEqual(
            commands,
            [
                [
                    "cargo",
                    "tree",
                    "--locked",
                    "--offline",
                    "-e",
                    "normal",
                    "--target",
                    DARWIN,
                    "--prefix",
                    "none",
                    "--charset",
                    "ascii",
                    "-f",
                    "{p}",
                    "-p",
                    name,
                ]
                for name in ("plak", "plak-gateway", "plak-runner")
            ],
        )
        for command in commands:
            self.assertNotIn("--features", command)
            self.assertNotIn("--all-features", command)
            self.assertNotIn("--no-default-features", command)
        host_commands = [
            release_tarball.release_tree_command(DARWIN, packages)
            for packages in release_tarball.HOST_RELEASE_RESOLUTIONS
        ]
        self.assertEqual(
            host_commands,
            [
                [
                    "cargo",
                    "tree",
                    "--locked",
                    "--offline",
                    "-e",
                    "normal",
                    "--target",
                    DARWIN,
                    "--prefix",
                    "none",
                    "--charset",
                    "ascii",
                    "-f",
                    "{p}",
                    "-p",
                    "plak-host",
                ]
            ],
        )


class ReleaseClosureTests(unittest.TestCase):
    """Published package lists omit fixture data and keep the facade notices."""

    def test_package_lists_exclude_fixture_data_and_keep_facade_notices(self) -> None:
        def files(package):
            return set(
                subprocess.check_output(
                    [
                        "cargo",
                        "package",
                        "--list",
                        "--locked",
                        "--offline",
                        "--allow-dirty",
                        "-p",
                        package,
                    ],
                    cwd=ROOT,
                    text=True,
                ).splitlines()
            )

        for package, fixture in (
            ("plakous-providers", "src/gateway/protocol/pinned/v1.jsonl"),
            ("plakous-runner", "src/protocol/pinned/v11.jsonl"),
            ("plakous-tools", "src/environment/backend/changes/pinned/v11.jsonl"),
            (
                "plakous-agent",
                "src/runtime/durable/tests/pending_decisions/base_files_descriptions.json",
            ),
        ):
            self.assertNotIn(fixture, files(package), package)
        facade = files("plakous")
        self.assertIn("NOTICE", facade)


class InstallScriptTests(unittest.TestCase):
    def setUp(self) -> None:
        self.base = pathlib.Path(tempfile.mkdtemp()).resolve()
        self.addCleanup(shutil.rmtree, self.base)
        self.release = make_release(self.base)
        self.server = Server(self.base / "site")
        self.addCleanup(self.server.close)
        self.home = self.base / "home"
        self.home.mkdir(mode=0o755)
        self.stubs = self.base / "stubs"
        self.stubs.mkdir()
        self.gh_log = self.base / "gh.log"
        self.stub(
            "uname",
            'case "$1" in -s) echo "${FAKE_OS:-Linux}" ;; -m) echo "${FAKE_ARCH:-x86_64}" ;; esac',
        )
        # Not signed in unless FAKE_GH is set; `verify` exits FAKE_GH_VERIFY.
        self.stub(
            "gh",
            f'echo "$*" >>{self.gh_log}\n[ -n "${{FAKE_GH:-}}" ] || exit 1\n'
            'case "$1" in attestation) exit "${FAKE_GH_VERIFY:-0}" ;; esac',
        )
        self.env = {key: value for key, value in os.environ.items() if not key.startswith("PLAK_")}
        self.env.update(
            HOME=str(self.home),
            PLAK_RELEASE_BASE=self.server.url,
            TMPDIR=str(self.base),
            PATH=f"{self.stubs}{os.pathsep}{os.environ['PATH']}",
        )
        self.lib = self.home / ".local/lib/plak/release"
        self.bin = self.home / ".local/bin"

    def assert_installed(self, triple: str, tag: str, *, with_host: bool = False) -> None:
        expected = ALL_EXECUTABLES if with_host else EXECUTABLES
        directory = self.lib / f"{VERSION}-{triple}"
        self.assertEqual(
            sorted(path.name for path in directory.iterdir()),
            sorted(["manifest.json", *expected]),
        )
        self.assertEqual(sorted(path.name for path in self.bin.iterdir()), sorted(expected))
        for name in expected:
            link = self.bin / name
            self.assertEqual(os.readlink(link), str(directory / name))
            ran = subprocess.run([link], capture_output=True, text=True, check=True)
            self.assertEqual(ran.stdout, f"{name} {tag}\n")

    def stub(self, name: str, body: str) -> None:
        path = self.stubs / name
        path.write_text(f"#!/bin/sh\n{body}\n")
        path.chmod(0o755)

    def install(self, *args: str, **env: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            ["/bin/sh", str(ROOT / "install.sh"), *args],
            env={**self.env, **env},
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )

    def test_checksum_mismatch_and_missing_entry_install_nothing(self) -> None:
        sums = self.release / "SHA256SUMS"
        good = sums.read_text()
        sums.write_text("0" * 64 + good[64:])
        result = self.install()
        self.assertEqual(result.returncode, 1)
        self.assertIn("checksum mismatch", result.stderr)
        sums.write_text(good.replace(LINUX, "other"))
        result = self.install()
        self.assertEqual(result.returncode, 1)
        self.assertIn("no entry", result.stderr)
        self.assertFalse((self.home / ".local").exists())

    def test_latest_install_unpacks_the_checked_release_and_links_both_executables(self) -> None:
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("attestation not checked", result.stderr)
        self.assert_installed(LINUX, "one")
        # Reinstalling a rebuilt release replaces its directory whole.
        make_release(self.base, LINUX, "two")
        result = self.install(PLAK_VERSION=f"v{VERSION}")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assert_installed(LINUX, "two")
        self.assertEqual([path.name for path in self.lib.iterdir()], [f"{VERSION}-{LINUX}"])

    def test_a_release_lacking_an_executable_installs_nothing(self) -> None:
        stem = f"plak-{VERSION}-{LINUX}"
        with tarfile.open(self.release / f"{stem}.tar.gz", "w:gz") as archive:
            for name in ("plak-gateway", "manifest.json"):
                archive.add(
                    self.base / f"artifacts-{VERSION}-{LINUX}-one" / name, arcname=f"{stem}/{name}"
                )
        release_tarball.write_sums(self.release)
        result = self.install()
        self.assertEqual(result.returncode, 1)
        self.assertIn("cannot extract the release executables", result.stderr)
        self.assertFalse((self.home / ".local").exists())

    def test_a_plakd_release_names_its_own_tagged_installer(self) -> None:
        for path in self.release.iterdir():
            path.unlink()
        (self.release / "SHA256SUMS").write_text(f"{'0' * 64}  plakd-{VERSION}-{LINUX}.tar.gz\n")
        result = self.install()
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"release v{VERSION} ships plakd", result.stderr)
        self.assertIn(f"/v{VERSION}/install.sh", result.stderr)
        self.assertFalse((self.home / ".local").exists())

    def test_signed_in_gh_verifies_the_attestation(self) -> None:
        result = self.install(FAKE_GH="1", FAKE_GH_VERIFY="1")
        self.assertEqual(result.returncode, 1)
        self.assertIn("attestation verification failed", result.stderr)
        self.assertFalse((self.home / ".local").exists())
        self.gh_log.write_text("")
        result = self.install(FAKE_GH="1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("attestation verified", result.stderr)
        verify = self.gh_log.read_text().splitlines()[-1].split()
        self.assertEqual(verify[:2], ["attestation", "verify"])
        self.assertTrue(verify[2].endswith(f"plak-{VERSION}-{LINUX}.tar.gz"))
        self.assertEqual(verify[3:], ["--repo", "N0xMare/plak"])
        self.gh_log.write_text("")
        result = self.install(FAKE_GH="1", PLAK_SKIP_ATTESTATION="1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.gh_log.read_text(), "")

    def test_unsupported_platforms_point_at_a_source_build(self) -> None:
        for os_name, arch in (("Linux", "aarch64"), ("FreeBSD", "amd64")):
            with self.subTest(os=os_name, arch=arch):
                result = self.install(FAKE_OS=os_name, FAKE_ARCH=arch)
                self.assertEqual(result.returncode, 1)
                self.assertIn("build from source", result.stderr)
        self.stub("sysctl", "echo 0")
        result = self.install(FAKE_OS="Darwin", FAKE_ARCH="x86_64")
        self.assertIn("Intel macOS is not supported", result.stderr)
        self.assertFalse((self.home / ".local").exists())

    def test_apple_silicon_selects_the_darwin_tarball(self) -> None:
        make_release(self.base, "aarch64-apple-darwin", "mac")
        self.stub("sysctl", "echo 1")  # an x86_64 shell under Rosetta
        result = self.install(FAKE_OS="Darwin", FAKE_ARCH="x86_64")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assert_installed(DARWIN, "mac")

    def test_default_install_does_not_require_or_install_plak_host_even_when_published(
        self,
    ) -> None:
        # Without plak-host published, default install succeeds.
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assert_installed(LINUX, "one", with_host=False)
        # With plak-host published in SHA256SUMS, default install still stays lean.
        make_release(self.base, LINUX, "two", include_host=True)
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assert_installed(LINUX, "two", with_host=False)
        self.assertFalse((self.bin / "plak-host").exists())

    def test_with_host_flag_and_env_install_verify_and_uninstall_plak_host(self) -> None:
        make_release(self.base, LINUX, "host-one", include_host=True)
        for label, args, env in (
            ("--with-host", ("--with-host",), {}),
            ("install --with-host", ("install", "--with-host"), {}),
            ("PLAK_WITH_HOST=1", (), {"PLAK_WITH_HOST": "1"}),
        ):
            with self.subTest(mode=label):
                self.gh_log.write_text("")
                result = self.install(*args, FAKE_GH="1", **env)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assert_installed(LINUX, "host-one", with_host=True)
                verified = [
                    line.split()[2]
                    for line in self.gh_log.read_text().splitlines()
                    if line.startswith("attestation verify ")
                ]
                self.assertEqual(len(verified), 2, verified)
                self.assertTrue(verified[0].endswith(f"plak-{VERSION}-{LINUX}.tar.gz"))
                self.assertTrue(verified[1].endswith(f"plak-host-{VERSION}-{LINUX}.tar.gz"))
                # Same-version reinstall without --with-host preserves matching plak-host.
                if label == "PLAK_WITH_HOST=1":
                    plain = self.install()
                    self.assertEqual(plain.returncode, 0, plain.stderr)
                    self.assertIn(f"preserved installed plak-host {VERSION}", plain.stderr)
                    self.assert_installed(LINUX, "host-one", with_host=True)
                    # Rebuilt same-version release (distinct manifest) refuses without --with-host
                    # and leaves the existing working install untouched with no leftover staging dir.
                    make_release(self.base, LINUX, "host-rebuilt", include_host=True)
                    rebuilt_plain = self.install()
                    self.assertEqual(rebuilt_plain.returncode, 1)
                    self.assertIn(
                        f"rebuilt release {VERSION} replaces installed plak-host",
                        rebuilt_plain.stderr,
                    )
                    self.assert_installed(LINUX, "host-one", with_host=True)
                    self.assertEqual([p.name for p in self.lib.iterdir()], [f"{VERSION}-{LINUX}"])
                    # Rerunning with --with-host updates all 4 executables to the rebuilt release.
                    rebuilt_host = self.install("--with-host")
                    self.assertEqual(rebuilt_host.returncode, 0, rebuilt_host.stderr)
                    self.assert_installed(LINUX, "host-rebuilt", with_host=True)
                    # Upgrading to a newer release without --with-host warns about older plak-host.
                    next_version = "0.0.3"
                    make_release(self.base, LINUX, "next", include_host=True, version=next_version)
                    upgrade = self.install(PLAK_VERSION=f"v{next_version}")
                    self.assertEqual(upgrade.returncode, 0, upgrade.stderr)
                    self.assertIn("still points to", upgrade.stderr)
                    self.assertIn("--with-host", upgrade.stderr)
                    self.assertEqual(
                        os.readlink(self.bin / "plak-host"),
                        str(self.lib / f"{VERSION}-{LINUX}/plak-host"),
                    )
                    # Piped stdin (curl ... | PLAK_WITH_HOST=1 sh) works even when gh drains stdin.
                    self.stub(
                        "gh",
                        f'cat >/dev/null\necho "$*" >>{self.gh_log}\n'
                        '[ -n "${FAKE_GH:-}" ] || exit 1\n'
                        'case "$1" in attestation) exit "${FAKE_GH_VERIFY:-0}" ;; esac',
                    )
                    piped = subprocess.run(
                        ["/bin/sh"],
                        input=(ROOT / "install.sh").read_text(),
                        env={**self.env, "PLAK_WITH_HOST": "1", "FAKE_GH": "1"},
                        capture_output=True,
                        text=True,
                        timeout=60,
                        check=False,
                    )
                    self.assertEqual(piped.returncode, 0, piped.stderr)
                    self.assert_installed(LINUX, "host-rebuilt", with_host=True)
                # Uninstall --dry-run reports plak-host link without removing anything.
                dry = self.install("uninstall", "--dry-run")
                self.assertEqual(dry.returncode, 0, dry.stderr)
                self.assertIn(str(self.bin / "plak-host"), dry.stderr)
                self.assertTrue((self.bin / "plak-host").is_symlink())
                # Real uninstall removes plak-host link and release snapshot cleanly.
                un = self.install("uninstall")
                self.assertEqual(un.returncode, 0, un.stderr)
                self.assertEqual(list(self.bin.iterdir()), [])
                self.assertFalse(self.lib.exists())

    def test_with_host_refuses_missing_archive_checksum_mismatch_or_bad_manifest(self) -> None:
        # 1. Missing plak-host entry in SHA256SUMS fails fast (before downloading primary tarball)
        #    and installs nothing.
        primary_tarball = self.release / f"plak-{VERSION}-{LINUX}.tar.gz"
        saved_primary = primary_tarball.read_bytes()
        primary_tarball.unlink()
        result = self.install("--with-host")
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"no entry for plak-host-{VERSION}-{LINUX}.tar.gz", result.stderr)
        self.assertFalse((self.home / ".local").exists())
        primary_tarball.write_bytes(saved_primary)

        # 2. Checksum mismatch on plak-host archive installs nothing.
        make_release(self.base, LINUX, "one", include_host=True)
        sums = self.release / "SHA256SUMS"
        good = sums.read_text()
        bad_lines = [
            f"{'0' * 64}  plak-host-{VERSION}-{LINUX}.tar.gz"
            if line.endswith(f"plak-host-{VERSION}-{LINUX}.tar.gz")
            else line
            for line in good.splitlines()
        ]
        sums.write_text("\n".join(bad_lines) + "\n")
        result = self.install(PLAK_WITH_HOST="1")
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"checksum mismatch for plak-host-{VERSION}-{LINUX}.tar.gz", result.stderr)
        self.assertFalse((self.home / ".local").exists())

        # 3. Missing plak-host tarball on server (present in SHA256SUMS) installs nothing.
        sums.write_text(good)
        host_tarball = self.release / f"plak-host-{VERSION}-{LINUX}.tar.gz"
        saved_host = host_tarball.read_bytes()
        host_tarball.unlink()
        result = self.install("--with-host")
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"could not download plak-host-{VERSION}-{LINUX}.tar.gz", result.stderr)
        self.assertFalse((self.home / ".local").exists())

        # 4. Attestation failure on plak-host archive installs nothing.
        host_tarball.write_bytes(saved_host)
        self.stub(
            "gh",
            f'echo "$*" >>{self.gh_log}\n'
            'case "$1:$3" in attestation:*plak-host-*) exit 1 ;; *) exit 0 ;; esac',
        )
        result = self.install("--with-host")
        self.assertEqual(result.returncode, 1)
        self.assertIn(
            f"GitHub attestation verification failed for plak-host-{VERSION}-{LINUX}.tar.gz",
            result.stderr,
        )
        self.assertFalse((self.home / ".local").exists())

        # 5. Refuses to overwrite a non-symlink regular file at ~/.local/bin/plak-host.
        self.bin.mkdir(parents=True, exist_ok=True)
        hand_built = self.bin / "plak-host"
        hand_built.write_text("#!/bin/sh\necho custom\n")
        hand_built.chmod(0o755)
        result = self.install("--with-host", PLAK_SKIP_ATTESTATION="1")
        self.assertEqual(result.returncode, 1)
        self.assertIn("refusing to overwrite non-symlink file", result.stderr)
        self.assertTrue(hand_built.is_file() and not hand_built.is_symlink())
        self.assertEqual(hand_built.read_text(), "#!/bin/sh\necho custom\n")
        self.assertFalse(self.lib.exists())
        shutil.rmtree(self.home / ".local")

        # 6. Manifest mismatch between primary and plak-host tarballs installs nothing.
        host_stem = f"plak-host-{VERSION}-{LINUX}"
        alt_manifest = self.base / "alt-manifest.json"
        alt_manifest.write_text('{"fixture":"mismatched"}\n')
        with tarfile.open(host_tarball, "w:gz") as archive:
            archive.add(
                self.base / f"artifacts-{VERSION}-{LINUX}-one/plak-host",
                arcname=f"{host_stem}/plak-host",
            )
            archive.add(alt_manifest, arcname=f"{host_stem}/manifest.json")
        release_tarball.write_sums(self.release)
        result = self.install("--with-host", PLAK_SKIP_ATTESTATION="1")
        self.assertEqual(result.returncode, 1)
        self.assertIn("plak-host manifest does not match release manifest", result.stderr)
        self.assertFalse((self.home / ".local").exists())

        # 7. Invalid PLAK_WITH_HOST value or extra CLI args fail before touching ~/.local.
        result = self.install(PLAK_WITH_HOST="yes")
        self.assertEqual(result.returncode, 1)
        self.assertIn("PLAK_WITH_HOST must be 0 or 1", result.stderr)
        result = self.install("uninstall", "--with-host")
        self.assertEqual(result.returncode, 1)
        self.assertFalse((self.home / ".local").exists())


class PinInstallerTests(unittest.TestCase):
    def test_updates_both_commands_and_refuses_a_partial_edit(self) -> None:
        sample = f"curl -fsSL {pin_installer.BASE}/v0.0.4/install.sh | PLAK_VERSION=0.0.4 sh\n"
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            first, second = [root / name for name in pin_installer.GUIDES]
            second.parent.mkdir(parents=True)
            first.write_text(sample)
            second.write_text(sample.replace("PLAK_VERSION=0.0.4", "PLAK_VERSION=wrong"))
            with self.assertRaisesRegex(ValueError, "exactly one tagged installer"):
                pin_installer.update(root, "0.0.5")
            self.assertEqual(first.read_text(), sample)
            second.write_text(sample)
            with self.assertRaisesRegex(ValueError, "stable release"):
                pin_installer.update(root, "0.0.5-rc.1")
            pin_installer.update(root, "0.0.5")
            self.assertEqual(first.read_text(), sample.replace("0.0.4", "0.0.5"))
            self.assertEqual(second.read_text(), sample.replace("0.0.4", "0.0.5"))

    def test_repinning_copies_of_real_guides_succeeds(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            for name in pin_installer.GUIDES:
                target = root / name
                target.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(ROOT / name, target)
            pin_installer.update(root, "0.9.9")
            expected = f"curl -fsSL {pin_installer.BASE}/v0.9.9/install.sh | PLAK_VERSION=0.9.9 sh"
            for name in pin_installer.GUIDES:
                self.assertIn(expected, (root / name).read_text())


class PackageReleaseTests(unittest.TestCase):
    """package-release.sh over stub git, cargo and uname in a copied tree."""

    def setUp(self) -> None:
        self.base = pathlib.Path(tempfile.mkdtemp()).resolve()
        self.addCleanup(shutil.rmtree, self.base)
        self.repo = self.base / "repo"
        for path in (
            "tools/release/package-release.sh",
            "tools/release/release_tarball.py",
            "tools/release/micro-monty/NOTICE",
            "tools/release/micro-monty/LICENSE-PSF-2.0",
            "tools/release/micro-monty/LICENSE-Unicode-3.0",
            "tools/build/shipping-artifacts.sh",
            "tools/musl/musl-toolchain.sh",
            "LICENSE",
        ):
            (self.repo / path).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy(ROOT / path, self.repo / path)
        copy_emitter(self.repo, VERSION)
        # The real check prints a report; stdout must stay the output directory.
        (self.repo / "tools/build/check-artifact-linkage.py").write_text(
            "print('artifact linkage checked')\n"
        )
        self.stubs = self.base / "stubs"
        self.stubs.mkdir()
        self.log = self.base / "calls.log"
        self.metadata = self.base / "metadata.json"
        # Workspace unification adds jj-lib as a normal edge. The cargo tree
        # stub below is each executable's own closure and does not report it.
        metadata = fake_metadata(self.base / "meta")
        directory = self.base / "meta" / "registry" / "jj-lib"
        directory.mkdir(parents=True)
        (directory / "Cargo.toml").write_text("")
        (directory / "LICENSE").write_text("jj")
        metadata["packages"].append(
            {
                "id": "jj-lib-id",
                "name": "jj-lib",
                "version": "1.0.0",
                "source": "registry+https://github.com/rust-lang/crates.io-index",
                "license": "Apache-2.0",
                "repository": "https://example.invalid/jj-lib",
                "manifest_path": str(directory / "Cargo.toml"),
            }
        )
        metadata["resolve"]["nodes"].append({"id": "jj-lib-id", "deps": []})
        for node in metadata["resolve"]["nodes"]:
            if node["id"] == "plak-runner-id":
                node["deps"].append(
                    {"pkg": "jj-lib-id", "dep_kinds": [{"kind": None, "target": None}]}
                )
        self.metadata.write_text(json.dumps(metadata))
        self.stub(
            "uname",
            'case "$1" in -s) echo "${FAKE_OS:-Linux}" ;; -m) echo "${FAKE_ARCH:-x86_64}" ;; esac',
        )
        self.stub("rustup", "echo x86_64-unknown-linux-musl")
        self.stub(
            "rustc",
            "printf '%s\\n' 'host: x86_64-unknown-linux-gnu' 'release: 1.100.0' "
            f"'commit-hash: {'b' * 40}' 'LLVM version: 23.1.5'",
        )
        self.stub("musl-gcc", "true")
        self.stub("strip", "true")  # Cargo writes shell-script executables in this fixture.
        self.stub(
            "git",
            'case "$1" in status) printf "%s" "${FAKE_DIRTY:-}" ;; '
            f'tag) echo "${{FAKE_TAG:-}}" ;; log) echo 1700000000 ;; rev-parse) echo {REVISION} ;; esac',
        )
        # Each `cargo build -p <name>` writes that executable, which reports
        # the workspace version as clap prints it.
        writer = "; ".join(
            f'[[ "$*" != *"-p {name} "* ]] || {{ printf %s {shlex.quote(executable(name, VERSION))} '
            f'>"$out/{name}"; chmod 755 "$out/{name}"; }}'
            for name in ALL_EXECUTABLES
        )
        self.stub(
            "cargo",
            f"""cflags="CFLAGS_${{CARGO_BUILD_TARGET//-/_}}"
printf 'cargo %s target=%s dist_strip=%s flags=%s cflags=%s\\n' "$*" "$CARGO_BUILD_TARGET" \
"${{CARGO_PROFILE_DIST_STRIP:-}}" \
"$(printf '%s' "${{CARGO_ENCODED_RUSTFLAGS:-}}" | tr '\\037' ' ')" "${{!cflags:-}}" >>{self.log}
case "$1" in
  -V) echo 'cargo 1.100.0 (aaaaaaaaa 2026-11-09)' ;;
  metadata)
    case "$*" in *--no-deps*) echo '{{"packages":[{{"name":"plak-gateway","version":"{VERSION}"}}]}}' ;;
      *) cat {self.metadata} ;; esac ;;
  tree)
    case "$*" in
      *"-p plak-gateway"*) printf '%s\\n' 'plak-gateway v1.0.0' 'plakous v1.0.0' ;;
      *"-p plak-host"*) printf '%s\\n' 'plak-host v1.0.0' 'plakous v1.0.0' 'micro-monty v1.0.0' ;;
      *"-p plak") printf '%s\\n' 'plak v1.0.0' 'left v1.0.0' 'deep v1.0.0' ;;
      *) printf '%s\\n' 'plak-runner v1.0.0' 'left v1.0.0' 'deep v1.0.0' ;;
    esac ;;
  run) echo '{{"wire_version":14,"binary_id":null}}' ;;
  build) out="$CARGO_TARGET_DIR/$CARGO_BUILD_TARGET/dist"; mkdir -p "$out"; {writer};;
esac""",
        )
        self.env = {
            key: value
            for key, value in os.environ.items()
            if not key.startswith(("CARGO_", "RUSTFLAGS", "CC_"))
        }
        self.env.update(
            PATH=f"{self.stubs}{os.pathsep}{os.environ['PATH']}",
            CARGO_TARGET_DIR=str(self.base / "target"),
            CARGO_HOME=str(self.base),
            HOME=str(self.base / "home"),
        )

    def stub(self, name: str, body: str) -> None:
        (self.stubs / name).write_text(f"#!/usr/bin/env bash\n{body}\n")
        (self.stubs / name).chmod(0o755)

    def run_script(self, *args: str, **env: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            ["bash", str(self.repo / "tools/release/package-release.sh"), *args],
            env={**self.env, **env},
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )

    def test_refuses_a_dirty_tree_a_missing_tag_and_unsupported_hosts(self) -> None:
        result = self.run_script("--untagged", FAKE_DIRTY=" M Cargo.toml")
        self.assertEqual(result.returncode, 2)
        self.assertIn("not clean", result.stderr)
        result = self.run_script(FAKE_TAG="v0.0.0")
        self.assertEqual(result.returncode, 2)
        self.assertIn(f"not tagged v{VERSION}", result.stderr)
        result = self.run_script("--untagged", FAKE_OS="Darwin", FAKE_ARCH="x86_64")
        self.assertEqual(result.returncode, 2)
        self.assertIn("Apple Silicon", result.stderr)
        result = self.run_script("--untagged", RUSTFLAGS="-Copt-level=1")
        self.assertEqual(result.returncode, 2)
        self.assertIn("CARGO_ENCODED_RUSTFLAGS", result.stderr)
        self.assertFalse((self.base / "target").exists())

    def test_tagged_linux_and_darwin_builds_pack_with_remapped_paths(self) -> None:
        for os_name, arch, triple in (
            ("Linux", "x86_64", LINUX),
            ("Darwin", "arm64", "aarch64-apple-darwin"),
        ):
            with self.subTest(triple=triple):
                self.log.write_text("")
                result = self.run_script(FAKE_TAG=f"v{VERSION}", FAKE_OS=os_name, FAKE_ARCH=arch)
                self.assertEqual(result.returncode, 0, result.stderr)
                dist = self.base / "target/release-dist"
                tarball = dist / f"plak-{VERSION}-{triple}.tar.gz"
                host_tarball = dist / f"plak-host-{VERSION}-{triple}.tar.gz"
                self.assertEqual(
                    result.stdout.strip().splitlines(), [str(tarball), str(host_tarball)]
                )
                schema = dist / f"plak-{VERSION}-{triple}-wire-schema.json"
                artifact_manifest = dist / f"plak-{VERSION}-{triple}-manifest.json"
                self.assertEqual(json.loads(artifact_manifest.read_bytes())["platform"], triple)
                self.assertEqual(
                    json.loads(schema.read_text()), {"wire_version": 14, "binary_id": None}
                )
                sums_text = (dist / "SHA256SUMS").read_text()
                self.assertIn(
                    f"{hashlib.sha256(schema.read_bytes()).hexdigest()}  {schema.name}",
                    sums_text,
                )
                self.assertIn(
                    f"{hashlib.sha256(host_tarball.read_bytes()).hexdigest()}  {host_tarball.name}",
                    sums_text,
                )
                with tarfile.open(tarball) as archive:
                    self.assertEqual(
                        archive.extractfile(f"plak-{VERSION}-{triple}/manifest.json").read(),
                        artifact_manifest.read_bytes(),
                    )
                    third_party = (
                        archive.extractfile(f"plak-{VERSION}-{triple}/THIRD-PARTY").read().decode()
                    )
                listed = [line.split()[0] for line in third_party.splitlines()[3:]]
                self.assertEqual(listed, ["deep", "left", "plakous"])
                self.assertNotIn("jj-lib", third_party)
                self.assertNotIn("micro-monty", third_party)
                with tarfile.open(host_tarball) as archive:
                    self.assertEqual(
                        archive.extractfile(f"plak-host-{VERSION}-{triple}/manifest.json").read(),
                        artifact_manifest.read_bytes(),
                    )
                    packed_host = archive.extractfile(
                        f"plak-host-{VERSION}-{triple}/plak-host"
                    ).read()
                    self.assertEqual(packed_host.decode(), executable("plak-host", VERSION))
                    host_third_party = (
                        archive.extractfile(f"plak-host-{VERSION}-{triple}/THIRD-PARTY")
                        .read()
                        .decode()
                    )
                host_listed = [line.split()[0] for line in host_third_party.splitlines()[3:]]
                self.assertEqual(host_listed, ["micro-monty", "plakous"])
                calls = self.log.read_text().splitlines()
                builds = [line for line in calls if line.startswith("cargo build")]
                self.assertEqual(len(builds), len(ALL_EXECUTABLES))
                for name, line in zip(ALL_EXECUTABLES, builds):
                    self.assertIn(f"cargo build --locked -p {name} --profile dist ", line)
                # The schema emitter runs for the host, without the shipping target or flags.
                (emitter,) = [line for line in calls if line.startswith("cargo run")]
                self.assertIn(
                    "-p plakd-wire-types --features schema --bin plak-wire-schema target= dist_strip= flags= ",
                    emitter,
                )
                with tarfile.open(tarball) as archive:
                    for name in EXECUTABLES:
                        packed = archive.extractfile(f"plak-{VERSION}-{triple}/{name}").read()
                        self.assertEqual(packed.decode(), executable(name, VERSION))
                manifest = json.loads(artifact_manifest.read_bytes())
                self.assertEqual(sorted(manifest["files"]), sorted(ALL_EXECUTABLES))
                maps = (f"{self.base}=/cargo", f"{self.repo}=/plak", f"{self.base}/target=/target")
                maps = sorted(maps, key=lambda mapping: len(mapping.split("=")[0]))
                rust = " ".join(f"--remap-path-prefix={m}" for m in maps)
                c = " ".join(f"-ffile-prefix-map={m}" for m in maps)
                for line in builds:
                    self.assertIn(
                        f"--profile dist target={triple} dist_strip=debuginfo flags={rust} cflags={c}",
                        line,
                    )
                    self.assertNotIn("maintainer", line)
        sums = (self.base / "target/release-dist/SHA256SUMS").read_text().splitlines()
        self.assertEqual(len(sums), 6)

    def test_a_missing_cargo_home_is_created_and_remapped(self) -> None:
        env = {key: value for key, value in self.env.items() if key != "CARGO_HOME"}
        home = self.base / "fresh-home"
        env["HOME"] = str(home)
        result = subprocess.run(
            ["bash", str(self.repo / "tools/release/package-release.sh")],
            env={**env, "FAKE_TAG": f"v{VERSION}"},
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((home / ".cargo").is_dir())
        builds = [
            line for line in self.log.read_text().splitlines() if line.startswith("cargo build")
        ]
        self.assertTrue(builds)
        for line in builds:
            self.assertIn(f"--remap-path-prefix={(home / '.cargo').resolve()}=/cargo", line)

    def test_a_release_candidate_tag_names_the_tarball_and_other_tags_are_refused(self) -> None:
        result = self.run_script("--tag", f"v{VERSION}-rc.2", FAKE_TAG=f"v{VERSION}-rc.2")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            result.stdout.strip().splitlines(),
            [
                str(self.base / f"target/release-dist/plak-{VERSION}-rc.2-{LINUX}.tar.gz"),
                str(self.base / f"target/release-dist/plak-host-{VERSION}-rc.2-{LINUX}.tar.gz"),
            ],
        )
        for tag, head_tag, message in (
            (f"v{VERSION}", "v" + VERSION.replace(".", "x"), "not tagged"),
            (f"v{VERSION}-rc.0", f"v{VERSION}-rc.0", "is neither"),
            (f"v{VERSION}-beta.1", f"v{VERSION}-beta.1", "is neither"),
            ("v9.9.9", "v9.9.9", "is neither"),
            (f"v{VERSION}-rc.3", f"v{VERSION}-rc.2", f"not tagged v{VERSION}-rc.3"),
        ):
            with self.subTest(tag=tag):
                result = self.run_script("--tag", tag, FAKE_TAG=head_tag)
                self.assertEqual(result.returncode, 2)
                self.assertIn(message, result.stderr)
        result = self.run_script("--untagged", "--tag", f"v{VERSION}")
        self.assertEqual(result.returncode, 2)
        self.assertIn("exclude each other", result.stderr)


class CratesRegistryTests(unittest.TestCase):
    def setUp(self) -> None:
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.target = pathlib.Path(temp.name)
        self.metadata = json.dumps(
            {
                "target_directory": str(self.target),
                "packages": [
                    {
                        "name": "plakous",
                        "version": VERSION,
                        "publish": None,
                        "dependencies": [{"name": "vendor", "kind": None}],
                    },
                    {"name": "vendor", "version": "1.2.3", "publish": None, "dependencies": []},
                ],
            }
        ).encode()

    def test_rehearsal_accepts_dirty_sources_and_checks_compressed_archive_sizes(self) -> None:
        package_dir = self.target / "crates-rehearsal/package"
        archive = package_dir / f"plakous-{VERSION}.crate"
        size = crates_registry.MAX_CRATE_BYTES

        def package(command: list[str], **_: object) -> None:
            package_dir.mkdir(parents=True)
            (package_dir / "vendor-1.2.3.crate").touch()
            with archive.open("wb") as stream:
                stream.truncate(size)

        with (
            patch.object(sys, "argv", ["crates_registry.py"]),
            patch.object(crates_registry.subprocess, "check_output", return_value=self.metadata),
            patch.object(crates_registry.subprocess, "run", side_effect=package) as cargo,
            patch.object(sys, "stderr"),
        ):
            crates_registry.main()
            command = cargo.call_args.args[0]
            self.assertEqual(command[:2], ["cargo", "package"])
            self.assertIn("--allow-dirty", command)
            size += 1
            with self.assertRaises(SystemExit) as failure:
                crates_registry.main()
            self.assertEqual(failure.exception.code, 1)

    def test_rehearsal_never_reuses_cargo_state_keyed_by_published_versions(self) -> None:
        # Cargo reuses unpacked overlay sources and registry-package fingerprints by name and
        # version, so a rerun at an already packaged version must start from neither.
        cargo_home = self.target / "cargo-home"
        for entry in ("registry/index", "registry/cache", "registry/src/index.crates.io-x", "git"):
            (cargo_home / entry).mkdir(parents=True)
        (cargo_home / "config.toml").touch()
        (cargo_home / "credentials.toml").touch()
        stale = cargo_home / "registry/src/-overlay/plakous-0.0.2"
        stale.mkdir(parents=True)
        rehearsal = self.target / "crates-rehearsal"
        (rehearsal / "debug").mkdir(parents=True)
        seen: dict[str, object] = {}

        def package(command: list[str], *, env: dict[str, str], **_: object) -> None:
            home = pathlib.Path(env["CARGO_HOME"])
            seen["target"] = command[command.index("--target-dir") + 1]
            seen["stale target"] = (rehearsal / "debug").exists()
            seen["home"] = sorted(
                str(path.relative_to(home)) for path in home.rglob("*") if path.is_symlink()
            )
            seen["src"] = sorted(path.name for path in (home / "registry/src").iterdir())
            package_dir = rehearsal / "package"
            package_dir.mkdir(parents=True)
            for name in (f"plakous-{VERSION}", "vendor-1.2.3"):
                (package_dir / f"{name}.crate").touch()

        with (
            patch.object(sys, "argv", ["crates_registry.py"]),
            patch.dict(os.environ, {"CARGO_HOME": str(cargo_home)}),
            patch.object(crates_registry.subprocess, "check_output", return_value=self.metadata),
            patch.object(crates_registry.subprocess, "run", side_effect=package),
        ):
            crates_registry.main()
        self.assertEqual(seen["target"], str(rehearsal))
        self.assertFalse(seen["stale target"])
        self.assertEqual(
            seen["home"],
            [
                "config.toml",
                "git",
                "registry/cache",
                "registry/index",
                "registry/src/index.crates.io-x",
            ],
        )
        self.assertEqual(seen["src"], ["index.crates.io-x"])
        self.assertTrue(stale.exists())

    def test_publish_requires_the_exact_final_facade_tag(self) -> None:
        for tag in ("", f"v{VERSION}-rc.1", "v9.9.9"):
            with (
                self.subTest(tag=tag),
                patch.object(sys, "argv", ["crates_registry.py", "--publish"]),
                patch.dict(os.environ, {"GITHUB_REF_NAME": tag, "CARGO_REGISTRY_TOKEN": "unused"}),
                patch.object(
                    crates_registry.subprocess, "check_output", return_value=self.metadata
                ),
                patch.object(crates_registry, "indexed") as indexed,
                patch.object(crates_registry.subprocess, "run") as cargo,
                patch.object(sys, "stderr"),
                self.assertRaises(SystemExit) as failure,
            ):
                crates_registry.main()
            self.assertEqual(failure.exception.code, 2)
            indexed.assert_not_called()
            cargo.assert_not_called()

    def test_publish_skips_confirmed_duplicates_but_fails_other_upload_errors(self) -> None:
        for diagnostic in (
            "crate version `1.2.3` is already uploaded",
            "error: crate vendor@1.2.3 already exists on crates.io index",
            "error: the file already exists",
        ):
            with (
                self.subTest(diagnostic=diagnostic),
                patch.object(sys, "argv", ["crates_registry.py", "--publish"]),
                patch.dict(
                    os.environ, {"GITHUB_REF_NAME": f"v{VERSION}", "CARGO_REGISTRY_TOKEN": "unused"}
                ),
                patch.object(
                    crates_registry.subprocess, "check_output", side_effect=[self.metadata, b""]
                ),
                patch.object(crates_registry, "indexed", return_value=False),
                patch.object(
                    crates_registry.subprocess,
                    "run",
                    side_effect=[
                        subprocess.CompletedProcess(["cargo"], 101, stderr=diagnostic + "\n"),
                        subprocess.CompletedProcess(["cargo"], 0, stderr=""),
                    ],
                ) as cargo,
                patch.object(sys, "stdout"),
                patch.object(sys, "stderr"),
            ):
                if "the file" in diagnostic:
                    with self.assertRaises(subprocess.CalledProcessError):
                        crates_registry.main()
                    self.assertEqual(cargo.call_count, 1)
                else:
                    crates_registry.main()
                    commands = [call.args[0] for call in cargo.call_args_list]
                    self.assertEqual([command[-1] for command in commands], ["vendor", "plakous"])
                    self.assertTrue(all("--allow-dirty" not in command for command in commands))

    def test_git_dependencies_skip_git_pinned_rehearsal_and_pause_cohort_publish(self) -> None:
        metadata = json.dumps(
            {
                "target_directory": str(self.target),
                "packages": [
                    {
                        "name": "plakous",
                        "version": VERSION,
                        "publish": None,
                        "dependencies": [
                            {"name": "vendor", "kind": None, "source": None},
                            {
                                "name": "djs-core",
                                "kind": None,
                                "source": "git+https://github.com/earendil-works/djs?rev=abc#abc",
                            },
                        ],
                    },
                    {"name": "vendor", "version": "1.2.3", "publish": None, "dependencies": []},
                ],
            }
        ).encode()
        package_dir = self.target / "crates-rehearsal/package"

        def package(command: list[str], **_: object) -> None:
            package_dir.mkdir(parents=True)
            (package_dir / "vendor-1.2.3.crate").touch()

        with (
            patch.object(sys, "argv", ["crates_registry.py"]),
            patch.object(crates_registry.subprocess, "check_output", return_value=metadata),
            patch.object(crates_registry.subprocess, "run", side_effect=package) as cargo,
            patch.object(sys, "stdout"),
        ):
            crates_registry.main()
        command = cargo.call_args.args[0]
        self.assertIn("vendor", command)
        self.assertNotIn("plakous", command)

        with (
            patch.object(sys, "argv", ["crates_registry.py", "--publish"]),
            patch.dict(os.environ, {"GITHUB_REF_NAME": f"v{VERSION}"}, clear=True),
            patch.object(crates_registry.subprocess, "check_output", return_value=metadata),
            patch.object(crates_registry, "indexed") as indexed,
            patch.object(crates_registry.subprocess, "run") as cargo,
            patch.object(sys, "stdout"),
        ):
            crates_registry.main()
        indexed.assert_not_called()
        cargo.assert_not_called()


class ProtocolPinTests(unittest.TestCase):
    def test_documented_schema_digest(self) -> None:
        schema = (
            ROOT / "crates/hosting/plakd-wire-types/tests/fixtures/protocol-14-wire-schema.json"
        )
        digest = hashlib.sha256(schema.read_bytes()).hexdigest()
        self.assertIn(f"`{digest}`", (ROOT / "docs/protocol/14/README.md").read_text())


class ReleaseWorkflowTests(unittest.TestCase):
    def test_release_tag_and_installer_pin(self) -> None:
        workflow = (ROOT / ".github/workflows/release.yml").read_text()
        step = workflow.split("- name: Verify release tag and final installer pin", 1)[1]
        script = step.split("run: |\n", 1)[1].split("      - name:", 1)[0]
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            (root / "Cargo.toml").write_text(f'workspace.package.version = "{VERSION}"\n')
            readme = root / "README.md"
            pin = f"plak/v{VERSION}/install.sh | PLAK_VERSION={VERSION} sh"

            def accepts(tag: str) -> bool:
                return (
                    subprocess.run(
                        ["bash", "-ec", script],
                        cwd=root,
                        env={**os.environ, "GITHUB_REF_NAME": tag},
                        capture_output=True,
                    ).returncode
                    == 0
                )

            for suffix in ("1", "12"):
                self.assertTrue(accepts(f"v{VERSION}-rc.{suffix}"))
            for suffix in ("", "0", "01", "x", "1a"):
                self.assertFalse(accepts(f"v{VERSION}-rc.{suffix}"))
            self.assertFalse(accepts("v0x0x2-rc.1"))
            self.assertFalse(accepts(f"v{VERSION}-rcX1"))
            for stale in (
                pin.replace(f"v{VERSION}", "v0.0.1"),
                pin.replace(f"={VERSION}", "=0.0.1"),
            ):
                readme.write_text(stale)
                self.assertFalse(accepts(f"v{VERSION}"))
            readme.write_text(pin)
            self.assertTrue(accepts(f"v{VERSION}"))

    def test_the_only_workflow_publishes_only_on_final_tag_pushes_with_pinned_actions(self) -> None:
        import re

        workflows = ROOT / ".github/workflows"
        self.assertEqual(sorted(path.name for path in workflows.iterdir()), ["release.yml"])
        text = (workflows / "release.yml").read_text()
        trigger = text.split("\non:\n", 1)[1].split("\n\n", 1)[0]
        self.assertEqual(
            [line for line in trigger.splitlines() if not line.startswith("    ")],
            ["  push:", "  workflow_dispatch:"],
        )
        self.assertIn('    tags: ["v*"]', trigger)
        # A manual run is the pre-tag dry run: it packages untagged and never releases.
        check_and_build, release_job = text.split("\n  release:\n", 1)
        release_job, crates_job = release_job.split("\n  crates-io:\n", 1)
        push_tag = "if: github.ref_type == 'tag' && github.event_name == 'push'"
        self.assertIn(push_tag, release_job.split("\n    steps:", 1)[0])
        crates_header = crates_job.split("\n    steps:", 1)[0]
        self.assertIn("needs: release", crates_header)
        self.assertIn(
            "github.event_name == 'push' && github.ref_type == 'tag' &&\n"
            "      startsWith(github.ref_name, 'v') && !contains(github.ref_name, '-')",
            crates_header,
        )
        self.assertIn("environment: crates-io", crates_header)
        self.assertRegex(crates_header, r"timeout-minutes: [1-9][0-9]*")
        self.assertIn('if [ "$REF_TYPE" = tag ] && [ "$GITHUB_EVENT_NAME" = push ]; then', text)
        verify, dry_run = text.split("      - name: Verify recorded upstream currency\n", 1)[
            1
        ].split("      - name: Report recorded upstream currency (dry run)\n", 1)
        self.assertIn(push_tag, verify)
        self.assertIn('--tag-at "$(git log -1 --format=%cI)"', verify)
        dry_run = dry_run.split("      - name:", 1)[0]
        self.assertIn("if: github.event_name == 'workflow_dispatch'", dry_run)
        self.assertIn("continue-on-error: true", dry_run)
        self.assertIn('package-release.sh --untagged --out dist', text)
        uses = re.findall(r"uses: (\S+)", text)
        self.assertTrue(uses)
        for action in uses:
            self.assertRegex(action, r"^actions/[a-z-]+@[0-9a-f]{40}$")
        self.assertIn("tools/release/package-release.sh", text)
        registry = "run: python3 tools/release/crates_registry.py"
        self.assertIn("run: tools/gate/dev-check.sh --steps contracts\n", check_and_build)
        self.assertIn("run: tools/gate/dev-check.sh --steps tests-parallel\n", check_and_build)
        self.assertIn(f"{registry} --publish", crates_job)
        self.assertIn("CARGO_REGISTRY_TOKEN: ${{ secrets.CARGO_REGISTRY_TOKEN }}", crates_job)
        self.assertNotIn("--publish", check_and_build + release_job)
        self.assertNotIn("CARGO_REGISTRY_TOKEN", check_and_build + release_job)


if __name__ == "__main__":
    unittest.main()
