"""Offline workerd relay check, with the same tool probe as `just runner-link`."""

from pathlib import Path
import subprocess
import unittest


class RunnerLinkTests(unittest.TestCase):
    def test_runner_link(self):
        root = Path(__file__).resolve().parents[2]
        subprocess.run(
            ["sh", "deploy/cloudflare/runner-link/tests/offline.sh"],
            cwd=root,
            check=True,
            timeout=90,
        )
