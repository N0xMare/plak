import json
import runpy
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
CLASSIFIER = ROOT / "tools/gate/mac_sensitive.py"


class MacSensitiveTests(unittest.TestCase):
    def test_snapshots_include_added_and_removed_cfgs_and_explicit_paths(self):
        with tempfile.TemporaryDirectory() as directory:
            repo = Path(directory)

            def git(*args):
                return subprocess.check_output(["git", *args], cwd=repo, text=True).strip()

            def write(path, content):
                file = repo / path
                file.parent.mkdir(parents=True, exist_ok=True)
                file.write_text(content)

            def snapshot():
                git("add", "-A", "-f")
                return git("write-tree")

            git("init", "-q")
            write("old.rs", '#[cfg(target_os = "macos")]\n')
            write("rename:from.rs", '#[cfg(target_vendor = "apple")]\n')
            write("only-unix.rs", "#[cfg(unix)]\n")
            write("untouched.rs", '#[cfg(target_os = "macos")]\n')
            old_hooks = "bin/plakd/src/test_hooks.rs"
            image_lookup = "fn image() { let _ = std::env::current_exe(); }\n"
            write(old_hooks, image_lookup)
            base = snapshot()
            write("old.rs", "// cfg removed\n")
            (repo / "rename:from.rs").rename(repo / "rename:to.rs")
            write("new.rs", '#[cfg(target_vendor\t= "apple")]\n')
            write("only-unix.rs", "use std::os::unix;\n")
            write(".cargo/config.toml", "# target flags\n")
            write("Cargo.lock", "# lock\n")
            write("tools/gate/driver.py", "# gate\n")
            write("docs/guide.md", 'Example: cfg(target_os = "macos")\n')
            write("host_install_launchd.rs", "fn fixture() {}\n")
            write("launchd/tests.rs", "fn fixture() {}\n")
            write("negated.rs", '#[cfg(not(\n    target_os = "linux"\n))]\n')
            write(
                "negated_any.rs",
                '#[cfg(not(any(\n    target_os = "linux", target_os = "windows"\n)))]\n',
            )
            write("runtime.rs", 'if consts::OS != "macos" {}\n')
            write("runtime_alias.rs", 'let os = std::env::consts::OS;\nif os == "macos" {}\n')
            write("linux_branch.rs", 'if cfg!(target_os = "linux") { linux() } else { other() }\n')
            write("vendor_attr.rs", '#[cfg_attr(target_vendor = "unknown", allow(unused))]\n')
            write(
                "composition.rs",
                '#[cfg_attr(\n    not(all(target_os = "linux", target_arch = "x86_64")),\n    allow(unused)\n)]\n',
            )
            write(
                "platform_match.rs",
                'match (std::env::consts::OS, std::env::consts::ARCH) { _ => () }\n',
            )
            write("platform_arch.rs", "let arch = std::env::consts::ARCH;\n")
            write("tests/harnesses/offline-crash/driver.rs", "fn fixture() {}\n")
            supervision = [
                "bin/plakd/src/commands/runner/local/start.rs",
                "bin/plakd/src/gateway/continuity_tests.rs",
                "bin/plakd/src/host/child_shutdown.rs",
                "bin/plakd/src/signals/tests.rs",
                "bin/plakd/src/terminal_application.rs",
                "bin/plakd/src/terminal_registry/tests/loss.rs",
                "bin/plakd/src/test_hooks/image.rs",
                "crates/core/tools/src/environment/backend/changes/process.rs",
                "crates/core/tools/src/environment/backend/owned_child.rs",
                "crates/core/tools/src/environment/backend/process/cleanup/reaper.rs",
                "crates/harness/tool-process/src/session.rs",
                "crates/runtimes/runner/src/operator/pty/tests.rs",
                "crates/runtimes/runner/tests/operator_terminal.rs",
            ]
            for path in supervision:
                write(path, "#[cfg(unix)]\n")
            for path in [
                "bin/plakd/src/gateway/tests.rs",
                "bin/plakd/src/terminal_registry.rs",
                "bin/plakd/src/terminal_registry/control.rs",
                "crates/runtimes/runner/src/operator_console.rs",
            ]:
                write(path, "#[cfg(unix)]\n")
            write(old_hooks, image_lookup + "fn store_fixture() {}\n")
            rev = snapshot()
            result = subprocess.check_output(
                [sys.executable, str(CLASSIFIER), base, rev], cwd=repo, text=True
            )
            self.assertEqual(
                json.loads(result),
                sorted(
                    [
                        ".cargo/config.toml",
                        "Cargo.lock",
                        "composition.rs",
                        "host_install_launchd.rs",
                        "launchd/tests.rs",
                        "linux_branch.rs",
                        "negated.rs",
                        "negated_any.rs",
                        "new.rs",
                        "old.rs",
                        "platform_match.rs",
                        "rename:from.rs",
                        "rename:to.rs",
                        "runtime.rs",
                        "runtime_alias.rs",
                        "tests/harnesses/offline-crash/driver.rs",
                        "tools/gate/driver.py",
                        "vendor_attr.rs",
                    ]
                    + supervision
                ),
            )
            write(old_hooks, "fn running_image() {}\nfn store_fixture() {}\n")
            image_change = subprocess.check_output(
                [sys.executable, str(CLASSIFIER), rev, snapshot()], cwd=repo, text=True
            )
            self.assertEqual(json.loads(image_change), [old_hooks])

    def test_check_rejects_an_untracked_explicit_entry(self):
        with tempfile.TemporaryDirectory() as directory:
            repo = Path(directory)

            def git(*args):
                subprocess.run(["git", *args], cwd=repo, check=True)

            git("init", "-q")
            for entry in runpy.run_path(str(CLASSIFIER))["EXPLICIT"]:
                path = repo / (entry + "fixture" if entry.endswith("/") else entry)
                path.parent.mkdir(parents=True, exist_ok=True)
                path.touch()
            git("add", "-A", "-f")
            cmd = [sys.executable, str(CLASSIFIER), "--check"]
            subprocess.run(cmd, cwd=repo, check=True)
            git("rm", "--cached", "-f", "Cargo.lock")
            result = subprocess.run(cmd, cwd=repo, capture_output=True, text=True, check=False)
            self.assertEqual(result.returncode, 2)
            self.assertIn("missing explicit Mac-sensitive paths: Cargo.lock", result.stderr)
