import runpy
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

if __package__:
    from . import bundle, deploy
else:
    import bundle
    import deploy


class Deployment(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.env = dict(
            PLAK_HOST_NAME="host",
            PLAK_HOST_WEB_ORIGIN="https://example.org",
            PLAK_HOST_ACCESS_ISSUER="https://team.cloudflareaccess.com",
            PLAK_HOST_ACCESS_BROWSER_AUD="browser",
            PLAK_HOST_ACCESS_ADMIN_AUD="admin",
        )

    def test_unowned_output(self):
        source = self.root / "src"
        source.mkdir()
        with self.assertRaises((SystemExit, OSError)):
            bundle.build(self.root)
        self.assertTrue(source.exists())

    def test_release_identity(self):
        (self.root / "src").mkdir()
        for name in bundle.FILES:
            (self.root / name).write_bytes(b"\0asm")
        binary, marker = bundle.identity(self.root, "offline")
        (self.root / "binary-id.mjs").write_text(binary)
        (self.root / bundle.MARKER).write_text(marker)
        bundle.verify(self.root)
        with self.assertRaises(SystemExit):
            bundle.verify(self.root, release=True)
        (self.root / "worker.mjs").write_text("changed")
        with self.assertRaises(SystemExit):
            bundle.verify(self.root)

    def test_environments(self):
        deploy.render(self.env, self.root)
        preview = {k.replace("HOST", "PREVIEW"): v for k, v in self.env.items()}
        with self.assertRaises(SystemExit):
            deploy.render(self.env | preview, self.root)
        with self.assertRaises(SystemExit):
            deploy.check_ingress(
                deploy.settings(self.env, "production") | {"ACCESS_ADMIN_AUD": "browser"},
                "production",
            )
        check = runpy.run_path(str(deploy.HOST / "check-config.py"))["check_vars"]
        for override in ({"mode": "immediate"}, {"mode": "deferred", "max_delay": 0}):
            with self.assertRaises(ValueError):
                check({"durable_objects": {"code_update_strategy": override}})

    def test_preflight_before_wrangler(self):
        empty = self.root / "empty"
        empty.touch()
        env = self.root / "env"
        self.env.update(
            PLAK_HOST_GATEWAY_KEY_FILE=str(env), PLAK_HOST_ADMIN_CLIENT_ID_FILE=str(empty)
        )
        env.write_text("\n".join(f"{k}={v}" for k, v in self.env.items()))
        with (
            patch.object(
                sys, "argv", ["deploy.py", "secrets", str(env), str(self.root / "config")]
            ),
            patch.object(deploy, "wrangler") as wrangler,
        ):
            with self.assertRaisesRegex(SystemExit, "empty ADMIN_CLIENT_ID_FILE"):
                deploy.main()
            wrangler.assert_not_called()
