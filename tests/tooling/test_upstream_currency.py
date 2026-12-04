import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools/dev"))

import upstream_capture
import upstream_currency as currency

PUBLISHED = "2026-01-01T12:00:00Z"
TAG_AT = currency.instant("2026-01-10T12:00:00Z")
CUTOFF = TAG_AT - currency.REVIEW_GRACE


class UpstreamCurrencyTests(unittest.TestCase):
    def test_source_filters(self):
        versions = ("1.9.0", "1.10.0", "1.11.0-alpha.1", "1.11.0")
        npm = {
            "dist-tags": {"latest": "1.10.0", "next": "1.11.0"},
            "versions": {version: {} for version in versions},
            "time": dict.fromkeys(versions, PUBLISHED),
        }
        self.assertEqual(currency.newest(currency.npm_releases(npm), CUTOFF)["version"], "1.10.0")
        gh = [
            {"tag_name": tag, "draft": draft, "prerelease": pre, "published_at": PUBLISHED}
            for tag, draft, pre in (
                ("rust-v1.10.0", False, False),
                ("rust-v1.10.1", True, False),
                ("rust-v1.11.0", False, True),
                ("rust-v1.12.0-rc.1", False, False),
                ("python-v2.0.0", False, False),
            )
        ]
        self.assertEqual(
            currency.github_releases(gh, "rust-v"), [currency.release("1.10.0", PUBLISHED)]
        )

    def test_tag_cutoff_and_exact_decision(self):
        source = {"kind": "npm", "package": "example"}
        ref = {"source": source, "version": "1.0.0", "reviewed_at": "2026-01-02"}
        rows = [
            currency.release("1.0.0", PUBLISHED),
            currency.release("1.1.0", CUTOFF.isoformat()),
            currency.release("1.2.0", "2026-01-03T12:00:01Z"),
        ]
        observed = currency.instant("2026-01-04T12:00:00Z")
        snapshot = {
            "observed_at": observed.isoformat(),
            "verticals": {
                "example": {"source": source, "releases": currency.compact(rows, observed)}
            },
        }
        self.assertIn("review 1.1.0", currency.verify({"example": ref}, snapshot, TAG_AT)[0])
        ref["decision"] = {
            "version": "1.1.0",
            "retained_version": "1.0.0",
            "reason": "fixture",
            "reviewed_at": "2026-01-03",
        }
        self.assertEqual(currency.verify({"example": ref}, snapshot, TAG_AT), [])
        self.assertIn(
            "review 1.2.0",
            currency.verify({"example": ref}, snapshot, currency.instant("2026-01-10T13:00:00Z"))[
                0
            ],
        )
        ref["decision"]["reason"] = " "
        self.assertTrue(currency.verify({"example": ref}, snapshot, TAG_AT))
        ref.update(version="1.2.0", reviewed_at="2026-01-04")
        self.assertEqual(currency.verify({"example": ref}, snapshot, TAG_AT), [])
        ref["version"] = "9.0.0"
        self.assertTrue(currency.verify({"example": ref}, snapshot, TAG_AT))
        snapshot["observed_at"] = "2026-01-03T11:59:59Z"
        self.assertIn("does not cover", currency.verify({"example": ref}, snapshot, TAG_AT)[0])

    def test_channel_without_history_must_cover_current_stable(self):
        source = {"kind": "grok-channel"}
        ref = {"source": source, "version": "1.0.0", "reviewed_at": "2026-01-02"}
        rows = [
            dict(
                currency.release("1.1.0", "2026-01-09T12:00:00Z"),
                artifact_at="2026-01-05T12:00:00Z",
            )
        ]
        snapshot = {
            "observed_at": TAG_AT.isoformat(),
            "verticals": {"example": {"source": source, "releases": rows}},
        }
        self.assertIn("review 1.1.0", currency.verify({"example": ref}, snapshot, TAG_AT)[0])
        ref.update(version="1.1.0", reviewed_at="2026-01-04")
        self.assertTrue(currency.verify({"example": ref}, snapshot, TAG_AT))
        ref["reviewed_at"] = "2026-01-05"
        self.assertEqual(currency.verify({"example": ref}, snapshot, TAG_AT), [])

    def test_tracked_bindings_match(self):
        self.assertEqual(list(currency.binding_errors(currency.load(currency.MANIFEST))), [])

    def test_version_changed_without_code_binding(self):
        manifest = currency.load(currency.MANIFEST)
        manifest["claude"]["version"] = "0.0.0"
        self.assertIn(
            "claude: const CLAUDE_OAUTH_CC_VERSION", list(currency.binding_errors(manifest))[0]
        )

    def test_selector_no_longer_matches_source(self):
        manifest = currency.load(currency.MANIFEST)
        manifest["pi"]["binding"]["selector"] = "//! A missing prompt reference: "
        with self.assertRaisesRegex(ValueError, "cannot read binding"):
            list(currency.binding_errors(manifest))

    def test_native_diff_preserves_changed_headers_system_and_tool_schema(self):
        with tempfile.TemporaryDirectory() as tmp:
            capture = Path(tmp)
            pin = {
                "version": "cli 1.10.0",
                "credential_source": "synthetic isolated config; no existing login read",
                "request_method": "POST",
                "request_path": "/v1/chat/completions",
            }
            (capture / "pin.json").write_text(json.dumps(pin))

            def surface(description, custom, port):
                headers = [
                    {"name": "Host", "value": f"localhost:{port}"},
                    {"name": "Content-Length", "value": str(port)},
                    {"name": "X-Client", "value": custom},
                ]
                body = {
                    "messages": [
                        {"role": "developer", "content": description},
                        {"role": "user", "content": "hi"},
                    ],
                    "tools": [{"name": "read", "parameters": {"description": description}}],
                }
                (capture / "hello.headers.json").write_text(json.dumps({"headers": headers}))
                (capture / "hello.request.json").write_text(json.dumps(body))
                return upstream_capture.capture_surface(capture, "1.10.0")

            before = surface("previous text", "previous header", 1000)
            after = surface("revised text", "revised header", 2000)
            diff = upstream_capture.surface_diff(before, after, "pinned", "latest")
            self.assertIn("revised header", diff)
            self.assertIn('"content": "revised text"', diff)
            self.assertIn('"description": "revised text"', diff)
            self.assertNotIn("2000", diff)
            with self.assertRaisesRegex(ValueError, "expected native CLI"):
                upstream_capture.capture_surface(capture, "1.1.0")
