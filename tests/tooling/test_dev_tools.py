import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

from tests.tooling.path_fixtures import mock_wasm_tools, path_without_jj

ROOT = Path(__file__).resolve().parents[2]
# Resolved from this process's PATH, so a test that narrows the script's
# PATH still runs it under bash.
BASH = shutil.which("bash")


class DevToolsTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name).resolve()
        (self.root / "tools/gate").mkdir(parents=True)
        shutil.copyfile(ROOT / "tools/gate/dev-tools.sh", self.root / "tools/gate/dev-tools.sh")
        shutil.copyfile(
            ROOT / "tools/gate/dev-tools-prefix.sh", self.root / "tools/gate/dev-tools-prefix.sh"
        )
        shutil.copyfile(ROOT / "tools/gate/wasm-clang.sh", self.root / "tools/gate/wasm-clang.sh")
        shutil.copyfile(ROOT / "tools/gate/dev-tools.pins", self.root / "tools/gate/dev-tools.pins")
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.log = self.root / "calls.jsonl"
        self.env = dict(
            os.environ,
            PATH=str(self.bin) + os.pathsep + os.environ["PATH"],
            DEV_TOOLS_CALLS=str(self.log),
            DEV_TOOLS_ROOT=str(self.root),
            FAKE_PYTHON_MODE="ok",
            FAKE_NEXTEST_VERSION="0.9.100",
            FAKE_DENY_VERSION="0.19.0",
            FAKE_RUFF_VERSION="0.17.3",
        )
        self.env.pop("PLAK_TEST_JJ", None)
        self.env.pop("PLAK_DEV_TOOLS", None)
        # Exercise the Cargo fallback without downloading any host archives.
        self.executable("uname", 'print("unsupported")')
        self.executable(
            "python3",
            r'''import os, sys
mode = os.environ['FAKE_PYTHON_MODE']
if mode in {'broken', 'old'}:
    raise SystemExit(1)
if sys.argv[1:] != ['-c', 'import sys; raise SystemExit(sys.version_info < (3, 11))']:
    import json
    with open(os.environ['DEV_TOOLS_CALLS'], 'a') as log:
        log.write(json.dumps(dict(args=sys.argv[1:], env_names=[])) + '\n')
    if sys.argv[1] == 'tools/dev/install-archive.py':
        raise SystemExit(int(os.environ.get('FAKE_ARCHIVE_STATUS', '0')))
    raise SystemExit(int(os.environ.get('FAKE_FETCH_STATUS', '0')))
''',
        )
        self.executable(
            "cargo",
            r'''import json, os, sys
from pathlib import Path
args = sys.argv[1:]
env_names = sorted(name for name in ('CARGO_TARGET_DIR',) if name in os.environ)
with open(os.environ['DEV_TOOLS_CALLS'], 'a') as log:
    log.write(json.dumps(dict(args=args, env_names=env_names)) + '\n')
if args == ['nextest', '--version']:
    print('cargo-nextest ' + os.environ['FAKE_NEXTEST_VERSION'])
elif args == ['deny', '--version']:
    print('cargo-deny ' + os.environ['FAKE_DENY_VERSION'])
elif args[:1] == ['install']:
    expected = Path(os.environ['DEV_TOOLS_ROOT']) / '.dev-tools/build'
    if os.environ.get('CARGO_TARGET_DIR') != str(expected):
        raise SystemExit(90)
''',
        )
        self.executable(
            "ruff",
            r'''import os, sys
if "--version" in sys.argv:
    print("ruff " + os.environ["FAKE_RUFF_VERSION"])
raise SystemExit(0)
''',
        )
        mock_wasm_tools(self.bin, self.env)
        self.sysroot = self.root / 'rust sysroot'
        self.wasm = self.sysroot / 'lib/rustlib/wasm32-unknown-unknown/lib'
        self.musl = self.sysroot / 'lib/rustlib/x86_64-unknown-linux-musl/lib'
        self.env['FAKE_WASM_LIB'] = str(self.wasm)
        self.executable(
            'rustc',
            f'''import sys
if sys.argv[1:] == ['--print', 'sysroot']:
    print({str(self.sysroot)!r})
elif sys.argv[1:] == ['--version']:
    print('rustc 1.100.0')
''',
        )
        self.executable("jj", 'print("jj 0.46.0")\n')
        self.executable(
            "rustup",
            r'''import json, os, sys
with open(os.environ["DEV_TOOLS_CALLS"], "a") as log:
    log.write(json.dumps(dict(args=sys.argv[1:], env_names=[])) + "\n")
if sys.argv[1:] == ["target", "list", "--installed"]:
    raise SystemExit(0)
if sys.argv[1:] == ["target", "add", "wasm32-unknown-unknown"]:
    from pathlib import Path
    lib = Path(os.environ["FAKE_WASM_LIB"])
    lib.mkdir(parents=True, exist_ok=True)
    (lib / "libcore-test.rlib").touch()
elif sys.argv[1:] != ["component", "add", "llvm-tools"]:
    raise SystemExit(9)
''',
        )

    def executable(self, name, source, directory=None):
        directory = directory or self.bin
        directory.mkdir(parents=True, exist_ok=True)
        path = directory / name
        path.write_text("#!" + sys.executable + "\n" + source)
        path.chmod(0o700)

    def run_script(self, *args, env=None):
        return subprocess.run(
            [BASH, str(self.root / "tools/gate/dev-tools.sh"), *args],
            env=env or self.env,
            text=True,
            capture_output=True,
            timeout=15,
        )

    def calls(self):
        if not self.log.exists():
            return []
        return [json.loads(line) for line in self.log.read_text().splitlines()]

    def test_wasm_clang_resolves_only_the_default_nix_wrapper(self):
        store = self.root / "nix/store"
        wrapper = store / "abc-clang-wrapper-21"
        compiler = store / "def-clang-21"
        for package in (wrapper, compiler):
            self.executable("clang", "pass", package / "bin")
        self.executable("uname", 'print("Linux")')
        env = dict(self.env, PATH=f"{wrapper}/bin:{self.env['PATH']}")
        env.pop("CC_wasm32_unknown_unknown", None)

        def selected():
            return subprocess.check_output(
                [
                    BASH,
                    "-eu",
                    "-c",
                    '. tools/gate/wasm-clang.sh; plak_wasm_clang; printf %s "${CC_wasm32_unknown_unknown-unset}"',
                ],
                cwd=self.root,
                env=env,
                text=True,
            )

        self.assertEqual(selected(), "unset")
        metadata = wrapper / "nix-support/orig-cc"
        metadata.parent.mkdir()
        metadata.write_text(f"{compiler}\n")
        self.assertEqual(selected(), str(compiler / "bin/clang"))
        env["CC_wasm32_unknown_unknown"] = "caller-clang"
        self.assertEqual(selected(), "caller-clang")

    def test_missing_and_broken_python_are_rejected(self):
        isolated = self.root / "isolated-bin"
        isolated.mkdir()
        dirname = shutil.which("dirname")
        self.assertIsNotNone(dirname)
        os.symlink(dirname, isolated / "dirname")
        missing_env = dict(self.env, PATH=str(isolated))
        result = self.run_script("check", env=missing_env)
        self.assertEqual(result.returncode, 2)
        self.assertIn("Python 3.11+ is required", result.stderr)
        for mode in ("broken", "old"):
            with self.subTest(mode=mode):
                result = self.run_script("check", env=dict(self.env, FAKE_PYTHON_MODE=mode))
                self.assertEqual(result.returncode, 2)
                self.assertIn("python3 is unusable or older than 3.11", result.stderr)

    def test_old_and_unparseable_nextest_are_rejected(self):
        for version in ("0.9.99", "0.8.999"):
            with self.subTest(version=version):
                result = self.run_script("check", env=dict(self.env, FAKE_NEXTEST_VERSION=version))
                self.assertEqual(result.returncode, 2)
                self.assertIn("cargo-nextest 0.9.100 or newer is required", result.stderr)
        result = self.run_script("check", env=dict(self.env, FAKE_NEXTEST_VERSION="unknown"))
        self.assertEqual(result.returncode, 2)
        self.assertIn("unrecognized version", result.stderr)

    def test_current_and_newer_nextest_are_accepted(self):
        for version in ("0.9.100", "0.10.0", "1.0.0"):
            with self.subTest(version=version):
                result = self.run_script("check", env=dict(self.env, FAKE_NEXTEST_VERSION=version))
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("Development prerequisites are available.", result.stdout)

    def test_check_nextest_ignores_ruff(self):
        for version in ("0.9.100", "0.10.0"):
            with self.subTest(version=version):
                result = self.run_script(
                    "check-nextest",
                    env=dict(self.env, FAKE_NEXTEST_VERSION=version, FAKE_RUFF_VERSION="9.9.9"),
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("cargo-nextest 0.9.100 or newer is available.", result.stdout)
        (self.bin / "ruff").unlink()
        missing = self.run_script("check-nextest")
        self.assertEqual(missing.returncode, 0, missing.stderr)
        old = self.run_script("check-nextest", env=dict(self.env, FAKE_NEXTEST_VERSION="0.9.99"))
        self.assertEqual(old.returncode, 2)
        self.assertIn("cargo-nextest 0.9.100 or newer is required", old.stderr)
        extra = self.run_script("check-nextest", "extra")
        self.assertEqual(extra.returncode, 2)
        self.assertIn("usage: dev-tools.sh check|check-nextest|install|deny", extra.stderr)

    def test_old_and_newer_ruff_are_rejected(self):
        for version in ("0.17.2", "0.17.4", "0.18.0"):
            with self.subTest(version=version):
                result = self.run_script("check", env=dict(self.env, FAKE_RUFF_VERSION=version))
                self.assertEqual(result.returncode, 2)
                self.assertIn("ruff 0.17.3 is required exactly", result.stderr)
        pinned = self.run_script("check")
        self.assertEqual(pinned.returncode, 0, pinned.stderr)
        self.assertIn('required-version = "==0.17.3"', (ROOT / "pyproject.toml").read_text())

    def test_missing_jj_fails_the_check_but_not_check_nextest(self):
        missing = dict(self.env, PLAK_TEST_JJ=str(self.root / "no-jj"))
        result = self.run_script("check", env=missing)
        self.assertEqual(result.returncode, 2)
        self.assertIn("jj is unavailable, so jj tests would pass without running", result.stderr)
        self.assertEqual(self.run_script("check-nextest", env=missing).returncode, 0)
        self.executable("pinned-jj", 'print("jj 0.44.0")\n', self.root / "pinned")
        named = dict(missing, PLAK_TEST_JJ=str(self.root / "pinned/pinned-jj"))
        self.assertEqual(self.run_script("check", env=named).returncode, 0)

    def test_check_falls_back_to_an_installed_pinned_jj_but_not_past_an_empty_override(self):
        (self.bin / "jj").unlink()
        path = path_without_jj(self.env["PATH"], self.root / "without-jj")
        self.assertIsNone(shutil.which("jj", path=path))
        env = dict(self.env, PATH=path)
        missing = self.run_script("check", env=env)
        self.assertEqual(missing.returncode, 2, missing.stderr)
        self.assertIn("jj is unavailable", missing.stderr)
        self.executable("jj", 'print("jj 0.46.0")\n', self.root / ".dev-tools/jj/0.46.0")
        installed = self.run_script("check", env=env)
        self.assertEqual(installed.returncode, 0, installed.stderr)
        empty = self.run_script("check", env=dict(env, PLAK_TEST_JJ=""))
        self.assertEqual(empty.returncode, 2)
        self.assertIn("jj is unavailable", empty.stderr)

    def test_old_deny_fails_before_policy_check(self):
        result = self.run_script("deny", env=dict(self.env, FAKE_DENY_VERSION="0.18.999"))
        self.assertEqual(result.returncode, 2)
        self.assertIn("cargo-deny 0.19.0 or newer is required", result.stderr)
        self.assertEqual([call["args"] for call in self.calls()], [["deny", "--version"]])

    def test_supported_deny_forwards_exact_policy_arguments(self):
        result = self.run_script("deny")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            [call["args"] for call in self.calls()],
            [
                ["deny", "--version"],
                [
                    "deny",
                    "check",
                    "--config",
                    str(self.root / ".config/deny.toml"),
                    "advisories",
                    "bans",
                    "licenses",
                    "sources",
                ],
            ],
        )

    def test_install_uses_exact_pins_and_isolated_directories(self):
        result = self.run_script("install")
        self.assertEqual(result.returncode, 0, result.stderr)
        prefix = str(self.root / ".dev-tools")
        calls = self.calls()
        self.assertEqual(
            [call["args"] for call in calls],
            [
                ["install", "--locked", "--root", prefix, "--version", "0.9.100", "cargo-nextest"],
                ["install", "--locked", "--root", prefix, "--version", "0.19.0", "cargo-deny"],
                ["install", "--locked", "--root", prefix, "--version", "0.17.3", "ruff"],
                ["tools/gate/check_public_compile.py", "--fetch"],
                [
                    "install",
                    "--locked",
                    "--root",
                    prefix,
                    "--version",
                    "0.2.129",
                    "wasm-bindgen-cli",
                ],
                ["tools/gate/install_cloudflare_tools.py", prefix],
                ["tools/dev/jj-tools.py", "install", prefix],
                ["target", "list", "--installed"],
                ["target", "add", "wasm32-unknown-unknown"],
            ],
        )
        self.assertTrue(all(call["env_names"] == ["CARGO_TARGET_DIR"] for call in calls[:3]))
        self.assertEqual(calls[4]["env_names"], ["CARGO_TARGET_DIR"])
        self.assertEqual(calls[-1]["env_names"], [])
        self.assertNotIn("--force", result.stdout + result.stderr + json.dumps(calls))
        self.assertTrue((self.root / ".dev-tools/build").is_dir())

    def test_install_keeps_prefix_binaries_already_at_the_pin(self):
        local_bin = self.root / ".dev-tools/bin"
        self.executable("cargo-nextest", 'print("cargo-nextest 0.9.100 (7e6129fe2)")\n', local_bin)
        self.executable("ruff", 'print("ruff 0.17.2")\n', local_bin)
        result = self.run_script("install")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("cargo-nextest 0.9.100 is already installed.", result.stdout)
        prefix = str(self.root / ".dev-tools")
        self.assertEqual(
            [call["args"] for call in self.calls() if call["args"][:1] == ["install"]],
            [
                ["install", "--locked", "--root", prefix, "--version", "0.19.0", "cargo-deny"],
                ["install", "--locked", "--root", prefix, "--version", "0.17.3", "ruff"],
                [
                    "install",
                    "--locked",
                    "--root",
                    prefix,
                    "--version",
                    "0.2.129",
                    "wasm-bindgen-cli",
                ],
            ],
        )

    def test_install_prefetch_is_repeatable_and_failures_are_not_success(self):
        for _ in range(2):
            result = self.run_script("install")
            self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            sum(
                call["args"] == ["tools/gate/check_public_compile.py", "--fetch"]
                for call in self.calls()
            ),
            2,
        )
        result = self.run_script("install", env=dict(self.env, FAKE_FETCH_STATUS="71"))
        self.assertEqual(result.returncode, 71)
        self.assertNotIn("Installed verification tools", result.stdout)

    def test_install_rejects_broken_python_before_installing(self):
        result = self.run_script("install", env=dict(self.env, FAKE_PYTHON_MODE="broken"))
        self.assertEqual(result.returncode, 2)
        self.assertEqual(self.calls(), [])

    def test_check_and_help_never_install(self):
        check = self.run_script("check")
        help_result = self.run_script("--help")
        self.assertEqual(check.returncode, 0, check.stderr)
        self.assertEqual(help_result.returncode, 0, help_result.stderr)
        self.assertIn("check-nextest", help_result.stdout)
        self.assertIn("check-rust-target TARGET", help_result.stdout)
        self.assertFalse(any(call["args"][:1] == ["install"] for call in self.calls()))
        self.assertFalse(any("--fetch" in call["args"] for call in self.calls()))

    def test_local_prefix_cargo_wins_over_path(self):
        self.env["FAKE_NEXTEST_VERSION"] = "0.9.99"
        local_bin = self.root / ".dev-tools/bin"
        self.executable(
            "cargo",
            """import sys
if sys.argv[1:] == ['nextest', '--version']:
    print('cargo-nextest 0.9.100')
""",
            local_bin,
        )
        result = self.run_script("check")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.calls(), [])

    def test_copy_prefix_requires_local_bin(self):
        for layout in ('worktrees', 'workspaces'):
            copy = self.root / '.plak' / layout / 'copy'
            (copy / '.dev-tools').mkdir(parents=True)
            helper = ROOT / 'tools/gate/dev-tools-prefix.sh'

            def prefix():
                return subprocess.check_output(
                    [
                        'bash',
                        '-c',
                        'source "$1"; plak_dev_tools_prefix "$2"',
                        'prefix',
                        str(helper),
                        str(copy),
                    ],
                    text=True,
                ).strip()

            self.assertEqual(prefix(), str(self.root / '.dev-tools'))
            (copy / '.dev-tools/bin').mkdir()
            self.assertEqual(prefix(), str(copy / '.dev-tools'))

    def linked_checkout(self, *, bare=False):
        primary = self.root / 'main'
        checkout = self.root / 'linked'
        env = dict(self.env, GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM='1')
        for key in ('GIT_DIR', 'GIT_WORK_TREE', 'GIT_INDEX_FILE', 'GIT_COMMON_DIR'):
            env.pop(key, None)

        def git(*args):
            subprocess.run(['git', *args], env=env, capture_output=True, check=True)

        git('init', str(primary))
        git(
            '-C',
            str(primary),
            '-c',
            'user.name=Test',
            '-c',
            'user.email=test@example.invalid',
            'commit',
            '--allow-empty',
            '-m',
            'base',
        )
        if bare:
            repo = self.root / 'repo.git'
            git('clone', '--bare', str(primary), str(repo))
        else:
            repo = primary
        git('-C', str(repo), 'worktree', 'add', '--detach', str(checkout))
        shutil.copytree(self.root / 'tools', checkout / 'tools')
        (self.bin / 'jj').unlink()
        env['PATH'] = path_without_jj(env['PATH'], self.root / 'filtered')
        env['DEV_TOOLS_ROOT'] = str(checkout)

        def resolve(**overrides):
            return subprocess.check_output(
                [
                    BASH,
                    '-c',
                    'source tools/gate/dev-tools-prefix.sh; plak_dev_tools_prefix "$PWD"; plak_test_jj "$PWD"',
                ],
                cwd=checkout,
                env=dict(env, **overrides),
                text=True,
            ).splitlines()

        return primary, checkout, env, resolve

    def test_bare_worktree_does_not_borrow_from_bare_repo_parent(self):
        _, checkout, _, resolve = self.linked_checkout(bare=True)
        parent_tools = self.root / '.dev-tools'
        (parent_tools / 'bin').mkdir(parents=True)
        self.executable('jj', 'pass', parent_tools / 'jj/0.47.1')
        self.assertEqual(resolve(), [str(checkout / '.dev-tools'), 'jj'])

    def test_worktree_requires_requested_part_and_ignores_git_hook_environment(self):
        primary, checkout, _, resolve = self.linked_checkout()
        shared = primary / '.dev-tools'
        local = checkout / '.dev-tools'
        self.executable('jj', 'pass', shared / 'jj/0.47.1')
        self.assertEqual(resolve(), [str(local), str(shared / 'jj/0.47.1/jj')])
        (shared / 'bin').mkdir()
        result = resolve(
            GIT_DIR=str(self.root / 'elsewhere'),
            GIT_COMMON_DIR=str(self.root / 'other/.git'),
            GIT_WORK_TREE=str(self.root),
        )
        self.assertEqual(result, [str(shared), str(shared / 'jj/0.47.1/jj')])

    def mock_wasm_probe(self, env):
        self.executable(
            'cc-probe', 'import sys; open(sys.argv[sys.argv.index("-o")+1], "wb").write(b"obj")'
        )
        self.executable(
            'ar-probe', 'import sys; sys.stdout.write("obj" if sys.argv[1]=="p" else "")'
        )
        env.update(
            CC_wasm32_unknown_unknown=str(self.bin / 'cc-probe'),
            AR_wasm32_unknown_unknown=str(self.bin / 'ar-probe'),
        )

    def test_setup_reuses_only_healthy_borrowed_tools(self):
        primary, checkout, env, _ = self.linked_checkout()
        (checkout / '.agents').mkdir()
        shutil.copy(ROOT / '.agents/setup', checkout / '.agents')
        shutil.copy(ROOT / 'rust-toolchain.toml', checkout)
        env['HOME'] = str(self.root / 'home')
        shared = primary / '.dev-tools'
        self.executable('jj', 'print("jj 0.47.1")', shared / 'bin')
        self.executable('uname', 'print("Darwin")')
        self.executable('xcode-select', 'pass')
        self.executable('clang', 'pass')
        self.executable('just', 'import sys; print(*sys.argv[1:])')
        self.executable('rustup', 'print("wasm32-unknown-unknown")')
        self.executable('wasm-opt', 'print("wasm-opt version 133 (version_133)")', shared / 'bin')
        self.executable('wasm-bindgen', 'print("wasm-bindgen 0.2.129")', shared / 'bin')
        self.executable('workerd', 'print("workerd 2026-11-29")', shared / 'bin')
        self.mock_wasm_probe(env)

        def setup(**overrides):
            return subprocess.check_output(
                [BASH, '.agents/setup'],
                cwd=checkout,
                env=dict(env, **overrides),
                text=True,
                stderr=subprocess.STDOUT,
            )

        output = setup()
        self.assertIn(f'Reusing verification tools from {shared}', output)
        self.assertNotIn('dev-tools install', output)
        self.assertIn('dev-tools install', setup(PLAK_DEV_TOOLS=str(shared)))
        self.assertIn('dev-tools install', setup(FAKE_DENY_VERSION='0.1.0'))
        self.executable('workerd', 'print("workerd old")', shared / 'bin')
        self.assertIn('dev-tools install', setup())

    def test_worktree_fallback_and_local_install(self):
        primary, checkout, env, resolve = self.linked_checkout()
        shared = primary / '.dev-tools'
        local = checkout / '.dev-tools'
        custom = self.root / 'custom'
        jj = Path('jj/0.47.1/jj')
        for prefix in (shared, custom):
            (prefix / 'bin').mkdir(parents=True)
            self.executable('jj', 'pass', (prefix / jj).parent)
        self.assertEqual(resolve(), [str(shared), str(shared / jj)])
        subprocess.run(
            [BASH, 'tools/gate/dev-tools.sh', 'install'],
            cwd=checkout,
            env=env,
            check=True,
            capture_output=True,
        )
        self.assertTrue((local / 'build').is_dir())
        self.assertFalse((shared / 'build').exists())
        (local / 'bin').mkdir()
        self.assertEqual(resolve(), [str(local), str(shared / jj)])
        self.executable('jj', 'pass', (local / jj).parent)
        self.assertEqual(resolve(), [str(local), str(local / jj)])
        self.assertEqual(resolve(PLAK_DEV_TOOLS=str(custom)), [str(custom), str(custom / jj)])
        shutil.rmtree(local)
        shutil.rmtree(shared)
        shared.symlink_to(custom, target_is_directory=True)
        self.assertEqual(resolve(), [str(local), 'jj'])

    def prepare_doctor(self):
        (self.root / 'tools/dev').mkdir()
        shutil.copy(ROOT / 'tools/dev/doctor.sh', self.root / 'tools/dev')
        shutil.copy(ROOT / 'rust-toolchain.toml', self.root)
        for name, version in [
            ('clippy-driver', '1'),
            ('rustfmt', '1'),
            ('cargo-nextest', '0.9.100'),
            ('cargo-deny', '0.19.0'),
            ('wasm-bindgen', '0.2.129'),
            ('wasm-opt', 'version 133 (version_133)'),
            ('workerd', '2026-11-29'),
            ('jj', '0.47.1'),
        ]:
            self.executable(name, f'print("{name} {version}")')
        self.mock_wasm_probe(self.env)

    def doctor(self):
        return subprocess.run(
            [BASH, 'tools/dev/doctor.sh'],
            cwd=self.root,
            env=self.env,
            capture_output=True,
            text=True,
        )

    def without_rustup(self):
        (self.bin / 'rustup').unlink()
        for name in ('awk', 'bash', 'cmp', 'dirname', 'grep', 'mkdir', 'mktemp', 'rm'):
            (self.bin / name).symlink_to(shutil.which(name))
        self.env['PATH'] = str(self.bin)

    def add_core(self, lib):
        lib.mkdir(parents=True, exist_ok=True)
        (lib / 'libcore-test.rlib').touch()

    def test_doctor_checks_both_linux_targets_without_rustup(self):
        self.prepare_doctor()
        self.executable('uname', 'import sys; print("Linux" if sys.argv[1] == "-s" else "x86_64")')
        self.without_rustup()
        self.add_core(self.wasm)
        self.musl.mkdir(parents=True)
        missing = self.doctor()
        self.assertNotEqual(missing.returncode, 0)
        self.assertIn('FAIL  x86_64-unknown-linux-musl -> use nix develop', missing.stdout)
        self.assertNotIn('rustup', missing.stdout + missing.stderr)
        self.add_core(self.musl)
        result = self.doctor()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn('PASS  wasm32-unknown-unknown', result.stdout)
        self.assertIn('PASS  x86_64-unknown-linux-musl', result.stdout)

    def test_cloudflare_checks_sysroot_without_rustup(self):
        self.prepare_doctor()
        self.without_rustup()
        self.wasm.mkdir(parents=True)
        missing = self.run_script('check-cloudflare')
        self.assertNotEqual(missing.returncode, 0)
        self.assertIn('wasm32-unknown-unknown is required', missing.stderr)
        self.add_core(self.wasm)
        result = self.run_script('check-cloudflare')
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_active_sysroot_overrides_unrelated_rustup_even_after_add(self):
        self.prepare_doctor()
        self.add_core(self.musl)
        self.executable('rustup', 'print("wasm32-unknown-unknown")')
        doctor = self.doctor()
        self.assertNotEqual(doctor.returncode, 0)
        self.assertIn('FAIL  wasm32-unknown-unknown', doctor.stdout)
        cloudflare = self.run_script('check-cloudflare')
        self.assertNotEqual(cloudflare.returncode, 0)
        self.assertIn('wasm32-unknown-unknown is required', cloudflare.stderr)
        install = self.run_script('install')
        self.assertNotEqual(install.returncode, 0)
        self.assertIn('active rustc still lacks wasm32-unknown-unknown', install.stderr)

    def test_empty_target_and_unavailable_toolchains_fail(self):
        self.assertEqual(self.run_script('check-rust-target', '').returncode, 1)
        self.assertEqual(self.calls(), [])
        self.without_rustup()
        self.executable('rustc', 'pass')
        args = ('check-rust-target', 'wasm32-unknown-unknown')
        self.assertEqual(self.run_script(*args).returncode, 1)
        (self.bin / 'rustc').unlink()
        self.assertEqual(self.run_script(*args).returncode, 1)

    def test_install_skips_rustup_for_bundled_wasm_and_working_archiver(self):
        self.add_core(self.wasm)
        result = self.run_script('install')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(any(call['args'][0] in ('target', 'component') for call in self.calls()))

    def test_install_requires_wasm_without_rustup(self):
        self.mock_wasm_probe(self.env)
        self.without_rustup()
        missing = self.run_script('install')
        self.assertNotEqual(missing.returncode, 0)
        self.assertIn('use nix develop or install wasm32-unknown-unknown', missing.stderr)
        self.add_core(self.wasm)
        result = self.run_script('install')
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_musl_toolchain_without_rustup(self):
        self.without_rustup()
        self.executable('uname', 'import sys; print("Linux" if sys.argv[1] == "-s" else "x86_64")')
        self.executable('musl-gcc', 'pass')
        self.env.pop('CC_x86_64_unknown_linux_musl', None)
        self.env.pop('CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER', None)
        (self.root / 'tools/musl').mkdir()
        shutil.copy(ROOT / 'tools/musl/musl-toolchain.sh', self.root / 'tools/musl')

        def probe():
            return subprocess.run(
                [BASH, '-ec', 'source tools/musl/musl-toolchain.sh; echo "$CARGO_BUILD_TARGET"'],
                cwd=self.root,
                env=self.env,
                capture_output=True,
                text=True,
            )

        self.add_core(self.wasm)
        missing = probe()
        self.assertEqual(missing.returncode, 2)
        self.assertIn('missing Rust musl target: use nix develop', missing.stderr)
        self.add_core(self.musl)
        result = probe()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), 'x86_64-unknown-linux-musl')

    def test_doctor_reports_optional_and_required_failures(self):
        self.prepare_doctor()
        self.executable('rustup', 'print("wasm32-unknown-unknown")')
        self.executable('node', 'raise SystemExit(1)')
        result = self.doctor()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn('WARN  node', result.stdout)
        self.assertIn(str(self.bin / 'ruff'), result.stdout)
        self.env['FAKE_PYTHON_MODE'] = 'old'
        old = self.doctor()
        self.assertNotEqual(old.returncode, 0)
        self.assertIn('FAIL  python3 >= 3.11', old.stdout)
        self.env['FAKE_PYTHON_MODE'] = 'ok'
        self.env['FAKE_RUFF_VERSION'] = '0.1.0'
        self.executable('rustup', 'print("wasm32-unknown-unknown-extra")')
        bad = self.doctor()
        self.assertNotEqual(bad.returncode, 0)
        self.assertIn('FAIL  ruff', bad.stdout)
        self.assertIn('rustup target add wasm32-unknown-unknown', bad.stdout)
        self.assertFalse((self.root / '.dev-tools').exists())

    def test_linux_prefers_pinned_archives_but_builds_bindgen(self):
        self.executable("uname", 'import sys; print("Linux" if sys.argv[1] == "-s" else "x86_64")')
        result = self.run_script("install")
        self.assertEqual(result.returncode, 0, result.stderr)
        args = [row["args"] for row in self.calls()]
        downloads = [call for call in args if call[0] == "tools/dev/install-archive.py"]
        self.assertEqual(
            [Path(call[1]).name for call in downloads], ["cargo-nextest", "cargo-deny", "ruff"]
        )
        for _, _, digest, url in downloads:
            self.assertEqual(len(digest), 64)
            self.assertIn("x86_64-unknown-linux-musl", url)
        self.assertEqual([call[-1] for call in args if call[0] == "install"], ["wasm-bindgen-cli"])

    def test_download_failure_removes_untracked_old_binary_only_for_source_fallback(self):
        self.executable("uname", 'import sys; print("Linux" if sys.argv[1] == "-s" else "x86_64")')
        prefix = self.root / '.dev-tools/bin'
        self.executable('cargo-nextest', 'print("cargo-nextest 0.1.0")', prefix)
        result = self.run_script('install', env=dict(self.env, FAKE_ARCHIVE_STATUS='2'))
        self.assertNotEqual(result.returncode, 0)
        self.assertTrue((prefix / 'cargo-nextest').exists())
        result = self.run_script('install', env=dict(self.env, FAKE_ARCHIVE_STATUS='75'))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse((prefix / 'cargo-nextest').exists())
        self.assertIn(
            'cargo-nextest', [c['args'][-1] for c in self.calls() if c['args'][0] == 'install']
        )

    def test_bootstrap_just_uses_disposable_build_directory(self):
        self.executable('cargo', 'import os; print(os.environ["CARGO_TARGET_DIR"])')
        env = dict(self.env, HOME=str(self.root))
        self.assertNotEqual(self.run_script('bootstrap-just', 'extra', env=env).returncode, 0)
        result = self.run_script('bootstrap-just', env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        target = Path(result.stdout.strip())
        self.assertNotEqual(target, self.root / '.local/build')
        self.assertFalse(target.exists())

    def test_archive_digest_checked_before_replacing_binary(self):
        import hashlib
        import tarfile

        tool = self.root / 'ruff'
        tool.write_text('verified')
        archive = self.root / 'archive.tar.gz'
        with tarfile.open(archive, 'w:gz') as release:
            release.add(tool, arcname='ruff-target/ruff')
        tool.write_text('previous')

        def install(digest):
            return subprocess.run(
                [
                    sys.executable,
                    ROOT / 'tools/dev/install-archive.py',
                    tool,
                    digest,
                    archive.as_uri(),
                ],
                capture_output=True,
            )

        self.assertEqual(install('0' * 64).returncode, 2)
        self.assertEqual(tool.read_text(), 'previous')
        self.assertEqual(install(hashlib.sha256(archive.read_bytes()).hexdigest()).returncode, 0)
        self.assertEqual(tool.read_text(), 'verified')
        self.assertTrue(os.access(tool, os.X_OK))
        for count in [0, 2]:
            with tarfile.open(archive, 'w:gz') as release:
                for i in range(count):
                    release.add(tool, arcname=f'{i}/ruff')
            bad = install(hashlib.sha256(archive.read_bytes()).hexdigest())
            self.assertEqual(bad.returncode, 2)
            self.assertIn(f'expected one ruff in archive, found {count}', bad.stderr.decode())

    def test_invalid_mode_is_rejected(self):
        result = self.run_script("invalid")
        self.assertEqual(result.returncode, 2)
        self.assertIn("usage: dev-tools.sh", result.stderr)
        self.assertEqual(self.calls(), [])


if __name__ == "__main__":
    unittest.main()
