import json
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
            base = snapshot()
            write("old.rs", "// cfg removed\n")
            (repo / "rename:from.rs").rename(repo / "rename:to.rs")
            write("new.rs", '#[cfg(target_vendor\t= "apple")]\n')
            write("only-unix.rs", "use std::os::unix;\n")
            write(".cargo/config.toml", "# target flags\n")
            write("Cargo.lock", "# lock\n")
            write("tools/gate/driver.py", "# gate\n")
            write("docs/guide.md", "neutral\n")
            rev = snapshot()
            result = subprocess.check_output(
                [sys.executable, str(CLASSIFIER), base, rev], cwd=repo, text=True
            )
            self.assertEqual(
                json.loads(result),
                [
                    ".cargo/config.toml",
                    "Cargo.lock",
                    "new.rs",
                    "old.rs",
                    "rename:from.rs",
                    "rename:to.rs",
                    "tools/gate/driver.py",
                ],
            )
