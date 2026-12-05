"""Offline workerd relay check, with the same tool probe as `just runner-link`."""

from pathlib import Path
import subprocess
import unittest


class RunnerLinkTests(unittest.TestCase):
    def test_runner_link(self):
        root = Path(__file__).resolve().parents[2]
        result = subprocess.run(
            ["sh", "deploy/cloudflare/runner-link/tests/offline.sh"],
            cwd=root,
            check=False,
            timeout=120,
            text=True,
            capture_output=True,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        if result.stdout.startswith("SKIP runner-link:"):
            self.skipTest(result.stdout.strip())
        print(result.stdout, end="")
