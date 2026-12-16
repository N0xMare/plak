"""The hosted Worker's Wrangler TOML check refuses local-only and test settings."""

import importlib.util
import subprocess
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "deploy/cloudflare/host/check-config.py"
SPEC = importlib.util.spec_from_file_location("check_config", SCRIPT)
assert SPEC and SPEC.loader
CONFIG = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(CONFIG)


class HostConfigTests(unittest.TestCase):
    def check(self, text: str) -> subprocess.CompletedProcess:
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "wrangler.toml"
            path.write_text(text, encoding="utf-8")
            return subprocess.run(
                [sys.executable, str(SCRIPT), str(path)], capture_output=True, text=True
            )

    def test_the_template_passes(self):
        result = self.check((ROOT / "deploy/cloudflare/host/wrangler.template.toml").read_text())
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_local_settings_are_refused_in_every_environment(self):
        for name in (
            "PLAK_LOCAL_MODE",
            "LOCAL_PRINCIPAL",
            "LOCAL_ADMIN_TOKEN",
            "LOCAL_BROWSER_TOKEN",
        ):
            for table in ("vars", "env.production.vars", "env.preview.vars"):
                with self.subTest(name=name, table=table):
                    result = self.check(f'[{table}]\n{name} = "loopback"\n')
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn(f"{name} is a self-hosted local setting", result.stderr)

    def test_every_deployed_worker_keeps_logs_without_invocation_logs(self):
        logs = {
            "enabled": True,
            "head_sampling_rate": 1,
            "logs": {"enabled": True, "invocation_logs": False},
        }
        with tempfile.TemporaryDirectory() as directory:
            env = Path(directory) / "host.env"
            env.write_text("PLAK_HOST_NAME=host\nPLAK_PREVIEW_NAME=preview\n", encoding="utf-8")
            out = Path(directory) / "wrangler.toml"
            script = ROOT / "deploy/cloudflare/host/deploy.py"
            result = subprocess.run(
                [sys.executable, str(script), "render", str(env), str(out)],
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            rendered = tomllib.loads(out.read_text(encoding="utf-8"))
        self.assertEqual(rendered["observability"], logs)
        self.assertEqual(rendered["env"]["preview"]["observability"], logs)
        for template in ("host/wrangler.template.toml", "runner-link/wrangler.toml"):
            text = (ROOT / "deploy/cloudflare" / template).read_text(encoding="utf-8")
            self.assertEqual(tomllib.loads(text)["observability"], logs, template)

    def test_unrelated_and_preview_settings_keep_their_rules(self):
        self.assertEqual(self.check('[vars]\nWEB_ORIGIN = "https://x.test"\n').returncode, 0)
        self.assertEqual(self.check('[env.preview.vars]\nHOME_TEST_HOOKS = "1"\n').returncode, 0)
        refused = self.check('[env.production.vars]\nHOME_TEST_HOOKS = "1"\n')
        self.assertIn("allowed only in the preview environment", refused.stderr)
        # Production admits the `plak` CLI's Access service token.
        cli = self.check('[env.production.vars]\nACCESS_BROWSER_SERVICE_CLIENT_ID = "svc"\n')
        self.assertEqual(cli.returncode, 0, cli.stderr)
        with self.assertRaisesRegex(ValueError, "LOCAL_BROWSER_TOKEN"):
            CONFIG.check_vars({"vars": {"LOCAL_BROWSER_TOKEN": "x"}}, preview=True)


if __name__ == "__main__":
    unittest.main()
