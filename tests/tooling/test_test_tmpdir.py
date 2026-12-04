"""Every test entry point takes its scratch directory from one selector, which
keeps it off the operator's HOME and on a physical, caller-owned path."""

import importlib.util
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tempfile
import tomllib
import unittest
import unittest.mock

from tests.tooling.path_fixtures import path_without_jj

ROOT = Path(__file__).resolve().parents[2]


class TestTmpdirSelectorTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.base = Path(temporary.name).resolve()
        self.checkout = self.base / "checkout"
        (self.checkout / "tools/gate").mkdir(parents=True)
        shutil.copyfile(
            ROOT / "tools/gate/test-tmpdir.sh", self.checkout / "tools/gate/test-tmpdir.sh"
        )
        self.shared = self.base / "shared"
        self.shared.mkdir()
        self.fallback = self.checkout / "target/plak-test-tmp"
        self.env = dict(os.environ)
        self.env.pop("PLAK_TEST_TMPDIR", None)

    def select(self, *args):
        result = subprocess.run(
            ["bash", str(self.checkout / "tools/gate/test-tmpdir.sh"), *args],
            cwd=self.base,
            env=self.env,
            capture_output=True,
            text=True,
            timeout=20,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        return Path(result.stdout.strip()), result.stderr

    def per_checkout_name(self, system="Darwin"):
        if system == "Darwin":
            digest = subprocess.run(
                ["cksum"],
                input=f"{os.getuid()}\n{self.checkout}",
                capture_output=True,
                text=True,
                check=True,
            ).stdout.split()[0]
            return f"{int(digest):08x}"
        digest = subprocess.run(
            ["cksum"], input=str(self.checkout), capture_output=True, text=True, check=True
        ).stdout.split()[0]
        return f"plak-test-{os.getuid()}-{digest}"

    def test_linux_and_darwin_use_a_private_per_checkout_shared_directory(self):
        for system in ("Linux", "Darwin"):
            with self.subTest(system=system):
                selected, stderr = self.select(
                    "--system", system, "--shared-root", str(self.shared)
                )
                self.assertEqual(selected, self.shared / self.per_checkout_name(system))
                self.assertEqual(stat.S_IMODE(selected.stat().st_mode), 0o700)
                self.assertFalse(selected.is_symlink())
                self.assertEqual(stderr, "")
                shutil.rmtree(selected)

    def test_fresh_empties_the_shared_directory_and_plain_runs_keep_it(self):
        selected, _ = self.select("--system", "Darwin", "--shared-root", str(self.shared))
        (selected / "left-over").write_text("x")
        self.assertEqual(
            self.select("--system", "Darwin", "--shared-root", str(self.shared))[0], selected
        )
        self.assertTrue((selected / "left-over").exists())
        self.assertEqual(
            self.select("--fresh", "--system", "Darwin", "--shared-root", str(self.shared))[0],
            selected,
        )
        self.assertEqual(list(selected.iterdir()), [])

    def test_default_shared_roots_are_dev_shm_and_private_tmp(self):
        for system, shared_root in (("Linux", Path("/dev/shm")), ("Darwin", Path("/private/tmp"))):
            with self.subTest(system=system):
                usable = (
                    shared_root.is_dir()
                    and not shared_root.is_symlink()
                    and shared_root.resolve() == shared_root
                    and os.access(shared_root, os.W_OK)
                )
                if not usable:
                    continue
                selected, _ = self.select("--system", system)
                self.assertEqual(selected, shared_root / self.per_checkout_name(system))
                shutil.rmtree(selected)

    def test_symlinked_shared_paths_fall_back_to_the_checkout(self):
        linked_root = self.base / "linked-root"
        linked_root.symlink_to(self.shared)
        ancestor_link = self.base / "ancestor-link"
        ancestor_link.symlink_to(self.base)
        planted = self.base / "planted"
        planted.mkdir()
        (planted / self.per_checkout_name()).symlink_to(self.shared)
        for shared_root in (linked_root, ancestor_link / "shared", planted):
            with self.subTest(shared_root=shared_root):
                selected, stderr = self.select(
                    "--system", "Darwin", "--shared-root", str(shared_root)
                )
                self.assertEqual(selected, self.fallback)
                self.assertIn("unusable; using target/plak-test-tmp", stderr)
        self.assertEqual(list(self.shared.iterdir()), [])

    def test_unknown_system_uses_the_checkout_quietly(self):
        selected, stderr = self.select("--system", "FreeBSD")
        self.assertEqual(selected, self.fallback)
        self.assertTrue(selected.is_dir())
        self.assertEqual(stderr, "")

    def test_explicit_directory_wins_and_is_resolved(self):
        explicit = self.base / "explicit"
        link = self.base / "explicit-link"
        explicit.mkdir()
        link.symlink_to(explicit)
        self.env["PLAK_TEST_TMPDIR"] = str(link / "nested")
        selected, _ = self.select("--fresh", "--system", "Linux", "--shared-root", str(self.shared))
        self.assertEqual(selected, explicit / "nested")
        self.assertTrue(selected.is_dir())
        self.assertEqual(list(self.shared.iterdir()), [])

    def test_every_test_entry_point_uses_the_selector(self):
        self.assertIn("test-tmpdir.sh", (ROOT / "tools/gate/test-env.sh").read_text())
        for path in (
            "tools/gate/dev-check.sh",
            "tools/perf/perf-smoke.sh",
            "tools/dev/crash-sweep.py",
            "tools/dev/jj-tools.py",
            "tools/dev/coverage.sh",
            "tools/dev/weighted-lanes.py",
            "tests/live/live.py",
        ):
            with self.subTest(path=path):
                self.assertIn("test-env.sh", (ROOT / path).read_text())
        dev = (ROOT / "tools/dev/dev.just").read_text()
        self.assertIn("tools/dev/coverage.sh", dev)
        self.assertIn(
            "tools/gate/test-env.sh -- python3 tools/gate/test-processes.py -- tools/dev/crash-sweep.py",
            dev,
        )
        self.assertNotIn('TMPDIR="$PWD/target/plak-test-tmp"', dev)
        justfile = (ROOT / "Justfile").read_text()
        self.assertNotIn('TMPDIR="$PWD/target/plak-test-tmp"', justfile)
        self.assertIn("[positional-arguments]", justfile)
        self.assertIn(
            'tools/gate/test-env.sh -- python3 tools/gate/test-processes.py -- cargo nextest "$@"',
            justfile,
        )
        self.assertIn("plak_dev_tools_prefix", justfile)
        self.assertIn("dev-tools.sh check-nextest", justfile)
        self.assertNotIn("\ntest:\n", justfile)
        coverage = (ROOT / "tools/dev/coverage.sh").read_text()
        self.assertIn("plak_dev_tools_prefix", coverage)
        self.assertIn("dev-tools.sh check-nextest", coverage)

    def test_test_env_exports_home_and_empty_git_config(self):
        script = ROOT / "tools/gate/test-env.sh"
        env = dict(os.environ, PLAK_TEST_TMPDIR=str(self.base / "explicit-tmp"))
        result = subprocess.run(
            ["bash", str(script), "--json"], env=env, capture_output=True, text=True, timeout=20
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        values = json.loads(result.stdout)
        scratch = (self.base / "explicit-tmp").resolve()
        self.assertEqual(Path(values["TMPDIR"]), scratch)
        home = Path(values["PLAK_HOME"])
        self.assertEqual(home, scratch / "plak-isolated-home")
        self.assertEqual(stat.S_IMODE(home.stat().st_mode), 0o700)
        gitconfig = Path(values["GIT_CONFIG_GLOBAL"])
        self.assertEqual(gitconfig, scratch / "gitconfig")
        self.assertEqual(gitconfig.read_text(), "")
        self.assertEqual(values["GIT_CONFIG_NOSYSTEM"], "1")

    def test_test_env_starts_sccache_outside_gate_scratch(self):
        script = ROOT / "tools/gate/test-env.sh"
        bin_dir = self.base / "fake-bin"
        bin_dir.mkdir()
        wrapper = bin_dir / "sccache"
        start_log = self.base / "sccache-start"
        wrapper.write_text(
            '#!/bin/sh\n'
            'printf "%s\\n" "$TMPDIR" "$@" >"$START_LOG"\n'
            'for name in $STRIPPED_NAMES; do\n'
            '  if printenv "$name" >/dev/null; then printf "%s\\n" "$name" >>"$START_LOG"; fi\n'
            'done\n'
        )
        wrapper.chmod(0o700)
        scratch = self.base / "gate-scratch"
        path_without_sccache = os.pathsep.join(
            path
            for path in self.env["PATH"].split(os.pathsep)
            if not shutil.which("sccache", path=path)
        )
        cargo_home = self.base / "cargo-home"
        cargo_home.mkdir()
        (cargo_home / "config.toml").write_text(
            f'[build]\nrustc-wrapper = {json.dumps(str(wrapper))}\n'
        )
        relative_cargo_home = self.base / "relative-cargo-home"
        relative_cargo_home.mkdir()
        (relative_cargo_home / "config.toml").write_text(
            '[build]\nrustc-wrapper = "fake-bin/sccache"\n'
        )
        stripped_names = {
            "PLAK_TEST_SESSION_LEASE_SECONDS",
            "PLAK_TEST_CELL_HELLO_MS",
            "PLAK_TEST_HOST_IDLE_EXIT_SECONDS",
            "PLAK_TEST_OWNER_LOCK",
            "PLAK_PRINT_PROMPT_PINS",
            "PLAK_UPDATE_GOLDENS",
            "PLAK_UPDATE_BINDING_CONTRACTS",
            "OPENAI_API_KEY",
            "XAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "OPENROUTER_API_KEY",
        }
        listed_names = subprocess.check_output(["bash", str(script), "--unset-names"], text=True)
        self.assertEqual(set(listed_names.splitlines()), stripped_names)
        stripped_names.add("PLAK_TEST_FUTURE_OVERRIDE")
        env = dict(
            self.env,
            CARGO_HOME=str(self.base / "unconfigured-cargo-home"),
            PLAK_TEST_TMPDIR=str(scratch),
            START_LOG=str(start_log),
        )
        for key in ("RUSTC_WRAPPER", "CARGO_BUILD_RUSTC_WRAPPER", "PLAK_GATE_SCCACHE"):
            env.pop(key, None)
        for override in (
            {"RUSTC_WRAPPER": str(wrapper)},
            {"CARGO_BUILD_RUSTC_WRAPPER": str(wrapper), "PATH": path_without_sccache},
            {"CARGO_HOME": str(cargo_home), "PATH": path_without_sccache},
            {"CARGO_HOME": str(relative_cargo_home), "PATH": path_without_sccache},
            {},
            {"RUSTC_WRAPPER": ""},
        ):
            with self.subTest(override=override):
                start_log.unlink(missing_ok=True)
                result = subprocess.run(
                    ["bash", str(script), "--json"],
                    env=env | {"PATH": f"{bin_dir}{os.pathsep}{path_without_sccache}"} | override,
                    cwd=self.base,
                    capture_output=True,
                    text=True,
                    timeout=20,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                values = json.loads(result.stdout)
                self.assertEqual(Path(values["TMPDIR"]), scratch.resolve())
                self.assertFalse(start_log.exists())
                if override in ({}, {"RUSTC_WRAPPER": ""}):
                    self.assertNotIn("RUSTC_WRAPPER", values)
                    self.assertNotIn("PLAK_GATE_SCCACHE", values)
                    continue
                self.assertEqual(Path(values["PLAK_GATE_SCCACHE"]), wrapper)
                # Even after scratch is deleted, a new cache client starts
                # with the stable environment, not its test caller's.
                shutil.rmtree(scratch)
                client_env = env | values | dict.fromkeys(stripped_names, "test-value")
                client_env["STRIPPED_NAMES"] = " ".join(sorted(stripped_names))
                if override == {"RUSTC_WRAPPER": str(wrapper)}:
                    # Direct use of the shim without the helper variable.
                    client_env.pop("PLAK_GATE_SCCACHE")
                    client_env["PATH"] = f"{bin_dir}{os.pathsep}{path_without_sccache}"
                subprocess.run(
                    [values["RUSTC_WRAPPER"], "rustc", "--version"],
                    env=client_env,
                    check=True,
                    timeout=20,
                )
                self.assertEqual(start_log.read_text().splitlines(), ["/tmp", "rustc", "--version"])

    def test_test_env_falls_back_to_the_newest_installed_pinned_jj(self):
        gate = self.checkout / "tools/gate"
        for name in ("test-env.sh", "dev-tools-prefix.sh"):
            shutil.copy(ROOT / "tools/gate" / name, gate / name)
        (gate / "dev-tools.pins").write_text(
            "jj 0.9.0 x86_64-unknown-linux-musl 00 https://example.invalid/a\n"
            "jj 0.10.0 x86_64-unknown-linux-musl 00 https://example.invalid/b\n"
        )
        for version in ("0.9.0", "0.10.0", "0.11.0"):
            binary = self.checkout / ".dev-tools/jj" / version / "jj"
            binary.parent.mkdir(parents=True)
            binary.write_text("#!/bin/sh\n")
            binary.chmod(0o700)
        newest = str(self.checkout / ".dev-tools/jj/0.10.0/jj")
        path = path_without_jj(os.environ["PATH"], self.base / "without-jj")
        self.assertIsNone(shutil.which("jj", path=path))
        env = dict(self.env, PATH=path, PLAK_TEST_TMPDIR=str(self.base / "jj-tmp"))
        env.pop("PLAK_TEST_JJ", None)
        script = str(gate / "test-env.sh")
        report = (
            "import json, os, shutil; jj = shutil.which('jj');"
            " print(json.dumps([jj and os.path.realpath(jj), shutil.which('cargo-nextest')]))"
        )

        def seen(env, form):
            command = {
                "json": ["bash", script, "--json"],
                "command": ["bash", script, "--", sys.executable, "-c", report],
                "snippet": [
                    "bash",
                    "-c",
                    'set -euo pipefail; test_env="$("$1")"; eval "$test_env"; "$2" -c "$3"',
                    "snippet",
                    script,
                    sys.executable,
                    report,
                ],
            }[form]
            result = subprocess.run(command, env=env, capture_output=True, text=True, timeout=20)
            self.assertEqual(result.returncode, 0, result.stderr)
            value = json.loads(result.stdout)
            if form != "json":
                return value
            search = value.get("PATH", env["PATH"])
            jj = shutil.which("jj", path=search)
            return [jj and os.path.realpath(jj), shutil.which("cargo-nextest", path=search)]

        on_path = self.base / "on-path"
        on_path.mkdir()
        (on_path / "jj").symlink_to(newest)
        # A named jj beside other tools moves only jj: the stub never wins.
        named = self.base / "tools-beside-jj/jj-0.9"
        named.parent.mkdir()
        named.symlink_to(self.checkout / ".dev-tools/jj/0.9.0/jj")
        stub = named.parent / "cargo-nextest"
        stub.write_text("#!/bin/sh\n")
        stub.chmod(0o700)
        nextest = shutil.which("cargo-nextest", path=path)
        older = str(self.checkout / ".dev-tools/jj/0.9.0/jj")
        # A call nested under another finds the link itself as the jj on PATH.
        nested = subprocess.run(
            ["bash", script, "--", "bash", script, "--", "true"],
            env=dict(env, PATH=f"{on_path}{os.pathsep}{path}", PLAK_TEST_JJ="jj"),
            capture_output=True,
            text=True,
            timeout=20,
        )
        self.assertEqual(nested.returncode, 0, nested.stderr)
        link = self.base / "jj-tmp/plak-test-jj/jj"
        self.assertEqual(os.path.realpath(link), newest)
        for form in ("json", "command", "snippet"):
            for search in (path, f"{on_path}{os.pathsep}{path}"):
                with self.subTest(form=form, search=search):
                    pinned = dict(env, PATH=search, PLAK_TEST_JJ=str(named))
                    self.assertEqual(seen(pinned, form), [older, nextest])
            with self.subTest(form=form):
                self.assertEqual(seen(env, form), [newest, nextest])
                kept = seen(dict(env, PATH=f"{on_path}{os.pathsep}{path}"), form)
                self.assertEqual(kept, [newest, nextest])
                self.assertEqual(seen(dict(env, PLAK_TEST_JJ=""), form), [None, nextest])

    def test_json_drivers_drop_what_test_env_unsets(self):
        for path in (
            "tools/dev/crash-sweep.py",
            "tools/dev/jj-tools.py",
            "tools/dev/weighted-lanes.py",
        ):
            with self.subTest(path=path):
                source = (ROOT / path).read_text()
                self.assertIn("--unset-names", source)
                self.assertNotIn("PLAK_TEST_SESSION_LEASE_SECONDS", source)

    def test_weighted_durability_trial_scales_core_restart_reservations(self):
        spec = importlib.util.spec_from_file_location(
            "weighted_lanes", ROOT / "tools/dev/weighted-lanes.py"
        )
        lanes = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(lanes)
        profile = tomllib.loads(lanes.weighted_config(4, 8))["profile"]["weighted-durability"]
        self.assertEqual(profile["test-threads"], 8)
        (restarts,) = profile["overrides"]
        self.assertIn("::wire_host_restart::(root|child)_[0-7]$/)", restarts["filter"])
        self.assertEqual(restarts["threads-required"], 2)

    def test_weighted_lanes_select_all_four_non_test_artifacts(self):
        spec = importlib.util.spec_from_file_location(
            "weighted_lanes", ROOT / "tools/dev/weighted-lanes.py"
        )
        lanes = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(lanes)
        records, expected = [], {}
        for variable, binary in (
            ("PLAK_PY_HOST", "plakous-py-host"),
            ("PLAK_JS_HOST", "plakous-js-host"),
            ("PLAK_MCP_SERVER", "mcp-fake-server"),
            ("PLAK_TEST_BINARY", "plakd"),
        ):
            executable = self.base / binary
            executable.touch()
            executable.chmod(0o700)
            expected[variable] = str(executable)
            for is_test in (True, False):
                records.append(
                    json.dumps(
                        {
                            "reason": "compiler-artifact",
                            "target": {"name": binary, "kind": ["bin"]},
                            "profile": {"test": is_test},
                            "executable": str(executable) + ("-harness" if is_test else ""),
                        }
                    )
                )
        self.assertEqual(lanes.worker_paths("\n".join(records)), expected)
        with self.assertRaisesRegex(SystemExit, "plakd executable"):
            lanes.worker_paths("\n".join(records[:-2]))

    def test_coverage_requires_and_forwards_all_four_fixture_paths(self):
        (self.checkout / "tools/dev").mkdir()
        shutil.copyfile(ROOT / "tools/dev/coverage.sh", self.checkout / "tools/dev/coverage.sh")
        (self.checkout / "tools/gate/dev-tools-prefix.sh").write_text(
            'plak_dev_tools_prefix() { echo "$PWD/.dev-tools"; }\n'
        )
        check = self.checkout / "tools/gate/dev-tools.sh"
        check.write_text("#!/bin/sh\nexit 0\n")
        check.chmod(0o700)
        bin_dir = self.checkout / ".dev-tools/bin"
        bin_dir.mkdir(parents=True)
        for binary in ("cargo-llvm-cov", "cargo"):
            executable = bin_dir / binary
            executable.write_text(
                "#!" + sys.executable + "\n"
                "import json, os, sys\n"
                "with open(os.environ['COVERAGE_CALLS'], 'a') as log:\n"
                "    log.write(json.dumps([sys.argv[1:], "
                "{name: os.environ.get(name) for name in "
                "('PLAK_PY_HOST', 'PLAK_JS_HOST', 'PLAK_MCP_SERVER', 'PLAK_TEST_BINARY')}]) + '\\n')\n"
            )
            executable.chmod(0o700)
        calls = self.base / "coverage-calls.jsonl"
        variables = ("PLAK_PY_HOST", "PLAK_JS_HOST", "PLAK_MCP_SERVER", "PLAK_TEST_BINARY")
        env = {key: value for key, value in os.environ.items() if key not in variables}
        env['COVERAGE_CALLS'] = str(calls)
        command = ['bash', str(self.checkout / 'tools/dev/coverage.sh')]
        result = subprocess.run(command, env=env, capture_output=True, text=True)
        self.assertNotEqual(result.returncode, 0)
        for name in variables:
            self.assertIn(name, result.stderr)
        self.assertFalse(calls.exists())

        shutil.copyfile(ROOT / "tools/gate/test-env.sh", self.checkout / "tools/gate/test-env.sh")
        (self.checkout / "tools/gate/test-env.sh").chmod(0o700)
        env.update({name: str(bin_dir / "cargo") for name in variables})
        env['PLAK_TEST_TMPDIR'] = str(self.base / "coverage-tmp")
        result = subprocess.run(command, env=env, capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        lanes = [
            row for row in map(json.loads, calls.read_text().splitlines()) if "nextest" in row[0]
        ]
        self.assertEqual(len(lanes), 2)
        for _, fixtures in lanes:
            self.assertEqual(fixtures, {name: env[name] for name in variables})

    def test_weighted_lanes_build_without_overrides_or_provider_keys(self):
        spec = importlib.util.spec_from_file_location(
            "weighted_lanes", ROOT / "tools/dev/weighted-lanes.py"
        )
        lanes = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(lanes)
        leaked = subprocess.check_output(
            ["bash", str(ROOT / "tools/gate/test-env.sh"), "--unset-names"], text=True
        ).split()
        real_run = subprocess.run
        seen = {}

        class Built(Exception):
            pass

        def run(command, **kwargs):
            if command[:2] == ["bash", "tools/gate/dev-tools.sh"]:
                return subprocess.CompletedProcess(command, 0)
            if command[:2] == ["cargo", "test"]:
                seen.update(kwargs["env"])
                raise Built
            return real_run(command, **kwargs)

        env = dict(
            os.environ,
            PLAK_TEST_TMPDIR=str(self.base / "weighted-tmp"),
            CARGO_TARGET_DIR=str(self.base / "target"),
            **{name: "leaked" for name in leaked},
        )
        with (
            unittest.mock.patch.dict(os.environ, env, clear=True),
            unittest.mock.patch.object(lanes.subprocess, "run", side_effect=run),
            self.assertRaises(Built),
        ):
            lanes.main([])
        self.assertEqual(seen["GIT_CONFIG_NOSYSTEM"], "1")
        self.assertEqual([name for name in leaked if name in seen], [])

    def test_test_env_unsets_overrides_and_provider_keys(self):
        script = ROOT / "tools/gate/test-env.sh"
        leaked = (
            "PLAK_TEST_SESSION_LEASE_SECONDS",
            "PLAK_TEST_CELL_HELLO_MS",
            "PLAK_TEST_HOST_IDLE_EXIT_SECONDS",
            "PLAK_TEST_OWNER_LOCK",
            "PLAK_PRINT_PROMPT_PINS",
            "PLAK_UPDATE_GOLDENS",
            "PLAK_UPDATE_BINDING_CONTRACTS",
            "OPENAI_API_KEY",
            "XAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "OPENROUTER_API_KEY",
        )
        env = dict(
            os.environ,
            PLAK_TEST_TMPDIR=str(self.base / "unset-tmp"),
            KEEP_ME="kept",
            **{name: "leaked" for name in leaked},
        )
        names = subprocess.run(
            ["bash", str(script), "--unset-names"], capture_output=True, text=True, timeout=20
        )
        self.assertEqual(tuple(names.stdout.split()), leaked, names.stderr)
        report = "import json, os; print(json.dumps(dict(os.environ)))"
        for command in (
            ["bash", str(script), "--", sys.executable, "-c", report],
            [
                "bash",
                "-c",
                'set -euo pipefail; test_env="$("$1")"; eval "$test_env"; "$2" -c "$3"',
                "snippet",
                str(script),
                sys.executable,
                report,
            ],
        ):
            with self.subTest(form=command[1]):
                result = subprocess.run(
                    command, env=env, capture_output=True, text=True, timeout=20
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                seen = json.loads(result.stdout)
                self.assertEqual(seen["KEEP_ME"], "kept")
                for name in leaked:
                    self.assertNotIn(name, seen)

    def test_nextest_filter_expression_reaches_cargo_as_one_argument(self):
        copy = self.base / "repo"
        for relative in (
            "Justfile",
            "tools/musl/musl.just",
            "tests/live/live.just",
            "tools/perf/perf.just",
            "tools/prompts/prompts.just",
            "tools/dev/dev.just",
            "tools/dev/upstream.just",
            "eval/harbor.just",
            "tools/gate/test-env.sh",
            "tools/gate/test-tmpdir.sh",
            "tools/gate/test-processes.py",
            "tools/gate/dev-tools.sh",
            "tools/gate/dev-tools-prefix.sh",
            "tools/gate/dev-tools.pins",
        ):
            destination = copy / relative
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / relative, destination)
            if destination.suffix == ".sh":
                destination.chmod(0o755)
        bindir = copy / ".dev-tools/bin"
        bindir.mkdir(parents=True)
        log = copy / "cargo-argv.jsonl"
        cargo = bindir / "cargo"
        cargo.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "if sys.argv[1:3] == ['nextest', '--version']:\n"
            "    print('cargo-nextest 0.9.100')\n"
            "    raise SystemExit(0)\n"
            "with open(os.environ['CARGO_ARGV_LOG'], 'a') as handle:\n"
            "    handle.write(json.dumps(sys.argv) + '\\n')\n"
            "raise SystemExit(0)\n"
        )
        cargo.chmod(0o755)
        ruff = bindir / "ruff"
        ruff.write_text(
            "#!/usr/bin/env python3\n"
            "import sys\n"
            "if '--version' in sys.argv:\n"
            "    print('ruff 9.9.9')\n"
            "raise SystemExit(0)\n"
        )
        ruff.chmod(0o755)
        result = subprocess.run(
            ["just", "nextest", "-E", "package(plakous-model)", "list"],
            cwd=copy,
            env=dict(
                os.environ,
                CARGO_ARGV_LOG=str(log),
                PLAK_TEST_TMPDIR=str(self.base / "nextest-tmp"),
            ),
            capture_output=True,
            text=True,
            timeout=30,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("syntax error", result.stderr)
        import json

        recorded = [json.loads(line) for line in log.read_text().splitlines()]
        self.assertEqual(len(recorded), 1)
        self.assertTrue(recorded[0][0].endswith("/cargo"), recorded[0][0])
        self.assertEqual(
            recorded[0][1:],
            ["nextest", "-E", "package(plakous-model)", "list"],
        )

    def test_eval_of_test_env_does_not_fail_open(self):
        failing = self.base / "fail-env.sh"
        failing.write_text("#!/bin/bash\necho boom >&2\nexit 9\n")
        failing.chmod(0o755)
        closed = subprocess.run(
            [
                "bash",
                "-c",
                'set -euo pipefail; test_env="$("$1")"; eval "$test_env"; echo OPEN',
                "closed",
                str(failing),
            ],
            capture_output=True,
            text=True,
        )
        self.assertEqual(closed.returncode, 9, closed.stderr)
        self.assertNotIn("OPEN", closed.stdout)
        opened = subprocess.run(
            [
                "bash",
                "-c",
                'set -euo pipefail; eval "$("$1")"; echo OPEN',
                "opened",
                str(failing),
            ],
            capture_output=True,
            text=True,
        )
        self.assertEqual(opened.returncode, 0, opened.stderr)
        self.assertIn("OPEN", opened.stdout)
        for relative in (
            "tools/gate/dev-check.sh",
            "tools/dev/coverage.sh",
            "tools/perf/perf-smoke.sh",
        ):
            text = (ROOT / relative).read_text()
            self.assertNotIn('eval "$(tools/gate/test-env.sh', text)
            self.assertIn('test_env="$(tools/gate/test-env.sh', text)
            self.assertIn('eval "$test_env"', text)


if __name__ == "__main__":
    unittest.main()
