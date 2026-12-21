"""Offline census: parse each source, diff, and regenerate the checked-in tables.

The fixture's `docs/*.md` pages are synthetic: each holds only the lines the
census parsers read. The OpenAI list deliberately omits the two
`gpt-daybreak-*` ids, which the census must report removed without dropping.
"""

from __future__ import annotations

import importlib.util
import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
FIXTURE = ROOT / "tests/tooling/fixtures/api_model_census"
SPEC = importlib.util.spec_from_file_location(
    "api_model_census", ROOT / "tools/dev/api_model_census.py"
)
assert SPEC and SPEC.loader
census = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = census
SPEC.loader.exec_module(census)


def _table(provider: str) -> dict:
    return census.table_view(census.load_registry(census.registry_path(ROOT)), provider)


class DumpTests(unittest.TestCase):
    def test_document_pages_are_marked_synthetic(self):
        pages = sorted(FIXTURE.glob("*/docs/*.md"))
        self.assertTrue(pages)
        for path in pages:
            with self.subTest(page=path.relative_to(FIXTURE)):
                self.assertIn(
                    "Synthetic fixture for tools/dev/api_model_census.py; not provider documentation.",
                    path.read_text(),
                )

    def test_dump_matches_checked_in_bytes(self):
        path = census.registry_path(ROOT)
        registry = census.load_registry(path)
        self.assertEqual(census.dump_registry(registry), path.read_text())
        for provider in census.TABLES:
            with self.subTest(provider=provider):
                view = census.table_view(registry, provider)
                self.assertTrue(view["models"])
                self.assertNotIn("table", view["models"][0])
                self.assertEqual(census.with_table(registry, provider, view), registry)

    def test_replaced_table_keeps_its_place_and_other_tables(self):
        registry = census.load_registry(census.registry_path(ROOT))
        view = census.table_view(registry, "anthropic")
        view["models"] = view["models"][:1]
        view["reviewed_at"] = "2099-01-01"
        updated = census.with_table(registry, "anthropic", view)
        tags = [row["table"] for row in updated["models"]]
        self.assertEqual(tags.count("anthropic_api"), 1)
        self.assertEqual(
            tags.index("anthropic_api"),
            [row["table"] for row in registry["models"]].index("anthropic_api"),
        )
        self.assertEqual(updated["tables"]["anthropic_api"]["reviewed_at"], "2099-01-01")
        self.assertEqual(list(updated["tables"]), list(registry["tables"]))
        for other in ("openai", "xai"):
            self.assertEqual(census.table_view(updated, other), census.table_view(registry, other))
        self.assertEqual(updated["tables"]["claude_oauth"], registry["tables"]["claude_oauth"])


class ParseTests(unittest.TestCase):
    def test_destructive_census_requires_complete_inventory(self):
        for payload in ({}, ["ok", {}], {"data": [" "]}, {"models": ["ok"], "has_more": True}):
            with self.subTest(payload=payload), self.assertRaises(census.CensusError):
                census.parse_model_ids(payload)
        for data in ([], [{}], [{"id": "ok"}]):
            with self.subTest(data=data), self.assertRaises(census.CensusError):
                census.parse_anthropic_page({"data": data, "has_more": True})
        with self.assertRaises(census.CensusError):
            census.regenerate(
                "openai",
                _table("openai"),
                {},
                [],
                drop_removed=True,
                include_new=False,
                promote=set(),
                reviewed_on=None,
            )

    def test_page_must_match_and_only_explicit_evidence_replaces_reviewed_values(self):
        model = "gpt-6-luna"
        for page in ("missing", "Model ID: `other`"):
            with self.assertRaises(census.CensusError):
                census.observe_openai([model], {model: page}, None)
        page = f"Model ID: `{model}`\n| Responses | api | Not supported |"
        facts = census.observe_openai([model], {model: page}, {})[model]
        self.assertEqual(facts, {"id": model, "page": True, "responses": False})

    def test_sparse_anthropic_page_keeps_unknown_fields(self):
        page = {"data": [{"id": "model"}], "has_more": True, "last_id": "model"}
        rows, cursor = census.parse_anthropic_page(page)
        self.assertEqual(cursor, "model")
        self.assertEqual(census.observe_anthropic(rows, None), {"model": {"id": "model"}})

    def test_openai_page_efforts_threshold_and_tools(self):
        luna = census.parse_openai_model_page((FIXTURE / "openai/docs/gpt-6-luna.md").read_text())
        self.assertEqual(luna["id"], "gpt-6-luna")
        self.assertEqual(luna["max_input_tokens"], 922_000)
        self.assertEqual(luna["max_tokens"], 128_000)
        self.assertEqual(luna["efforts"], ["none", "low", "medium", "high", "xhigh", "max"])
        self.assertEqual(luna["price_threshold_input_tokens"], 272_000)
        self.assertTrue(luna["responses"])

    def test_openai_page_drops_minimal_and_keeps_api_efforts(self):
        gpt5 = census.parse_openai_model_page((FIXTURE / "openai/docs/gpt-5.md").read_text())
        self.assertEqual(gpt5["efforts"], ["low", "medium", "high"])
        self.assertIsNone(gpt5["price_threshold_input_tokens"])

    def test_openai_wrapped_effort_line_excludes_unsupported(self):
        sol = census.parse_openai_model_page((FIXTURE / "openai/docs/gpt-6.1-sol.md").read_text())
        self.assertEqual(sol["efforts"], ["low", "medium", "high", "xhigh", "max"])

    def test_openai_page_without_a_maximum_input_uses_the_context_window(self):
        gpt4o = census.parse_openai_model_page((FIXTURE / "openai/docs/gpt-4o.md").read_text())
        self.assertEqual(gpt4o["max_input_tokens"], 128_000)
        self.assertEqual(gpt4o["max_tokens"], 16_384)
        self.assertIsNone(gpt4o["efforts"])

    def test_fast_mode_2x_is_not_a_price_threshold(self):
        text = "Fast mode is priced at 2x the applicable rates.\n"
        self.assertIsNone(census.parse_openai_model_page(text)["price_threshold_input_tokens"])

    def test_anthropic_row_and_docs(self):
        bundle = census.load_fixture(FIXTURE)
        haiku = bundle["anthropic"]["observed"]["claude-haiku-5-5"]
        self.assertEqual(haiku["price_threshold_input_tokens"], 100_000)
        self.assertEqual(haiku["efforts"], ["low", "medium", "high", "xhigh", "max"])
        self.assertTrue(haiku["adaptive_thinking"])
        sonnet = bundle["anthropic"]["observed"]["claude-sonnet-5"]
        self.assertNotIn("price_threshold_input_tokens", sonnet)
        fable = bundle["anthropic"]["observed"]["claude-fable-5-2"]
        self.assertEqual(fable["max_input_tokens"], 1_000_000)
        self.assertEqual(fable["max_tokens"], 128_000)
        self.assertEqual(fable["efforts"], ["low", "medium", "high", "xhigh", "max"])
        self.assertTrue(fable["adaptive_thinking"])
        older = bundle["anthropic"]["observed"]["claude-haiku-4-5-20251001"]
        self.assertEqual(older["efforts"], [])
        self.assertFalse(older["adaptive_thinking"])

    def test_xai_detail_doc_and_language_models_agree(self):
        bundle = census.load_fixture(FIXTURE)
        grok = bundle["xai"]["observed"]["grok-4.7"]
        self.assertEqual(grok["context_length"], 500_000)
        self.assertEqual(grok["long_context_threshold"], 200_000)
        self.assertEqual(grok["efforts"], ["low", "medium", "high", "xhigh"])
        build = bundle["xai"]["observed"]["grok-build-0.1"]
        self.assertNotIn("efforts", build)
        self.assertEqual(build["context_length"], 256_000)
        self.assertEqual(bundle["xai"]["notes"], [])

    def test_xai_doc_page(self):
        parsed = census.parse_xai_docs((FIXTURE / "xai/docs/grok-4.3.md").read_text())
        self.assertEqual(parsed["id"], "grok-4.3")
        self.assertEqual(parsed["context_length"], 1_000_000)
        self.assertEqual(parsed["efforts"], ["none", "low", "medium", "high", "xhigh"])
        self.assertEqual(parsed["long_context_threshold"], 200_000)

    def test_sources_that_disagree_are_not_adopted(self):
        detail = {
            "id": "grok-4.7",
            "context_length": 500_000,
            "long_context_threshold": 200_000,
            "efforts": ["low", "high"],
        }
        doc = {
            "id": "grok-4.7",
            "context_length": 1_000_000,
            "long_context_threshold": 200_000,
            "efforts": ["low", "high"],
        }
        observed, conflicts = census.observe_xai([detail], [], {"grok-4.7": doc})
        self.assertNotIn("context_length", observed["grok-4.7"])
        self.assertTrue(any(change.kind == "conflict" for change in conflicts))


class RegenerateTests(unittest.TestCase):
    def test_snapshot_refreshes_todays_tables(self):
        bundle = census.load_fixture(FIXTURE)
        removed = []
        for provider in ("openai", "anthropic", "xai"):
            table = _table(provider)
            updated, changes = census.regenerate(
                provider,
                table,
                bundle[provider]["observed"],
                bundle[provider]["listed"],
                include_new=False,
                drop_removed=False,
                promote=set(),
                reviewed_on="2099-01-01",
            )
            self.assertEqual(updated, table)
            self.assertFalse(any(change.kind == "changed" for change in changes), provider)
            self.assertFalse(any(change.kind == "blocked" for change in changes), provider)
            removed.extend(
                f"{provider} {change.model_id}" for change in changes if change.kind == "removed"
            )
        self.assertEqual(
            removed,
            [
                "openai gpt-6.2-sol",
                "openai gpt-6.2-astra",
                "openai gpt-6.3-astra",
                "openai gpt-daybreak-blue-latest",
                "openai gpt-daybreak-red-latest",
            ],
        )

    def test_new_ids_stay_needs_review_and_do_not_promote(self):
        bundle = census.load_fixture(FIXTURE)
        table = _table("openai")
        _, changes = census.regenerate(
            "openai",
            table,
            bundle["openai"]["observed"],
            bundle["openai"]["listed"],
            include_new=False,
            drop_removed=False,
            promote=set(),
            reviewed_on=None,
        )
        fresh = [change for change in changes if change.kind == "new"]
        self.assertGreater(len(fresh), 0)
        for change in fresh:
            self.assertNotIn("usable", change.detail)
            self.assertTrue(
                change.detail.startswith("needs-review") or change.detail.startswith("not-coding"),
                change.detail,
            )

    def test_include_new_records_a_non_admitting_id_only(self):
        table = {
            "revision": "openai.api-models.test",
            "reviewed_at": "2026-10-09",
            "sources": ["test"],
            "models": [],
        }
        observed = {
            "gpt-5.4-mini": {
                "id": "gpt-5.4-mini",
                "max_input_tokens": 1_050_000,
                "max_tokens": 128_000,
                "efforts": ["low"],
                "price_threshold_input_tokens": None,
                "codex_context_window": None,
                "responses": True,
            },
            "gpt-6-luna": {
                "id": "gpt-6-luna",
                "max_input_tokens": 922_000,
                "max_tokens": 128_000,
                "efforts": ["none", "low"],
                "price_threshold_input_tokens": 272_000,
                "codex_context_window": 272_000,
                "responses": True,
            },
        }
        listed = ["gpt-5.4-mini", "gpt-6-luna"]
        updated, changes = census.regenerate(
            "openai",
            table,
            observed,
            listed,
            include_new=True,
            drop_removed=False,
            promote=set(),
            reviewed_on="2026-10-10",
        )
        self.assertEqual([row["id"] for row in updated["models"]], ["gpt-5.4-mini"])
        self.assertEqual(updated["reviewed_at"], "2026-10-10")
        blocked = [change for change in changes if change.model_id == "gpt-6-luna"]
        self.assertIn("would admit", blocked[0].detail)
        written = next(change for change in changes if change.model_id == "gpt-5.4-mini")
        self.assertIn("needs-review included", written.detail)

    def test_promote_is_explicit(self):
        table = {
            "revision": "anthropic.api-models.test",
            "reviewed_at": "2026-10-09",
            "sources": ["test"],
            "models": [],
        }
        row = {
            "id": "claude-opus-5-9",
            "max_input_tokens": 1_000_000,
            "max_tokens": 128_000,
            "efforts": ["low", "high"],
            "adaptive_thinking": True,
            "price_threshold_input_tokens": None,
            "lifecycle": "active",
            "deprecated_at": None,
            "retires_at": None,
        }
        updated, _changes = census.regenerate(
            "anthropic",
            table,
            {"claude-opus-5-9": row},
            ["claude-opus-5-9"],
            include_new=True,
            drop_removed=False,
            promote={"claude-opus-5-9"},
            reviewed_on="2026-10-10",
        )
        self.assertEqual(updated["models"], [row])
        self.assertTrue(census.admitting("anthropic", row))

    def test_changed_window_is_reported(self):
        table = _table("xai")
        observed = {
            row["id"]: {
                "context_length": row["context_length"],
                "long_context_threshold": row["long_context_threshold"],
                "efforts": list(row["efforts"]),
            }
            for row in table["models"]
        }
        observed["grok-4.7"]["context_length"] = 600_000
        _updated, changes = census.regenerate(
            "xai",
            table,
            observed,
            [row["id"] for row in table["models"]],
            include_new=False,
            drop_removed=False,
            promote=set(),
            reviewed_on=None,
        )
        self.assertTrue(
            any(change.kind == "changed" and change.model_id == "grok-4.7" for change in changes)
        )

    def test_models_dev_does_not_change_the_row(self):
        table = _table("openai")
        remote = {"gpt-6-luna": {"context": 1, "output": 1}}
        lines = census.models_dev_lines("openai", table, remote)
        self.assertEqual(lines[0].kind, "models.dev")
        self.assertIn("report only", lines[0].detail)
        updated, _changes = census.regenerate(
            "openai",
            table,
            {},
            [row["id"] for row in table["models"]],
            include_new=False,
            drop_removed=False,
            promote=set(),
            reviewed_on="2099-01-01",
        )
        self.assertEqual(updated["models"], table["models"])


class SafetyTests(unittest.TestCase):
    def test_error_text_drops_team_ids_and_keys(self):
        body = (
            b'{"error":{"message":"nope team_id=team_abc123secret sk-live-secretvalue",'
            b'"team_id":"team_abc123secret"}}'
        )
        text = census.public_error(403, body)
        self.assertNotIn("team_abc123secret", text)
        self.assertNotIn("sk-live", text)
        self.assertIn("HTTP 403", text)

    def test_probe_sends_schema_valid_efforts_and_parses_both_errors(self):
        body = census.effort_probe_body("gpt-6-luna", "minimal")
        self.assertEqual(body["input"], "x")
        self.assertEqual(body["max_output_tokens"], 16)
        self.assertFalse(body["store"])
        self.assertEqual(
            [
                census.effort_probe_body("gpt-6-luna", effort)["reasoning"]["effort"]
                for effort in census.PROBE_ORDER
            ],
            ["minimal", "none", "max", "xhigh"],
        )
        with self.assertRaises(census.CensusError):
            census.effort_probe_body("gpt-6-luna", "plakd-census")
        with self.assertRaises(census.CensusError):
            census.effort_probe_body("gpt-6-luna", "ultra")

        global_error = (
            "Supported values are: 'none', 'minimal', 'low', 'medium', 'high', 'xhigh', and 'max'."
        )
        model_error = (
            "Unsupported value: 'minimal' is not supported with the 'gpt-6-luna' model. "
            "Supported values are: 'none', 'low', 'medium', 'high', 'xhigh', and 'max'."
        )
        global_reading = census.parse_probe_message(global_error)
        assert global_reading is not None
        self.assertEqual(global_reading["scope"], "global")
        self.assertIsNone(global_reading["model"])
        self.assertIn("minimal", global_reading["efforts"])
        model_reading = census.parse_probe_message(model_error)
        assert model_reading is not None
        self.assertEqual(model_reading["scope"], "model")
        self.assertEqual(model_reading["model"], "gpt-6-luna")
        self.assertEqual(
            model_reading["efforts"],
            ["none", "low", "medium", "high", "xhigh", "max"],
        )
        self.assertNotIn("minimal", model_reading["efforts"])

        named = census.reduce_probe_attempts("gpt-6-luna", [(400, "minimal", model_error)])
        self.assertEqual(named["ladder"], ["none", "low", "medium", "high", "xhigh", "max"])
        self.assertEqual(named["used"], ["minimal"])
        self.assertTrue(named["stopped"])

        global_only = census.reduce_probe_attempts("gpt-6-luna", [(400, "minimal", global_error)])
        self.assertIsNone(global_only["ladder"])
        self.assertFalse(global_only["stopped"])

        mixed = census.reduce_probe_attempts(
            "gpt-6-luna",
            [(200, "minimal", ""), (400, "none", model_error)],
        )
        self.assertEqual(mixed["supported_200"], ["minimal"])
        self.assertEqual(mixed["ladder"], ["none", "low", "medium", "high", "xhigh", "max"])
        self.assertEqual(mixed["used"], ["minimal", "none"])

        partial = census.reduce_probe_attempts(
            "gpt-6-luna",
            [(200, effort, "") for effort in census.PROBE_ORDER],
        )
        self.assertIsNone(partial["ladder"])
        self.assertEqual(partial["supported_200"], list(census.PROBE_ORDER))
        self.assertFalse(partial["stopped"])

        wrapped = census._probe_message(
            json.dumps({"error": {"message": model_error, "code": "unsupported_value"}}).encode()
        )
        self.assertEqual(census.parse_probe_message(wrapped), model_reading)
        continued = census.reduce_probe_attempts(
            "gpt-6-luna",
            [(400, "minimal", global_error), (400, "none", model_error)],
        )
        self.assertEqual(continued["ladder"], named["ladder"])
        self.assertEqual(continued["used"], ["minimal", "none"])

        page = (FIXTURE / "openai/docs/gpt-6-luna.md").read_text()
        observed = census.observe_openai(
            ["gpt-6-luna"], {"gpt-6-luna": page}, None, {"gpt-6-luna": ["low"]}
        )
        self.assertEqual(observed["gpt-6-luna"]["efforts"][0], "none")

    def test_key_loader_does_not_echo_the_secret(self):
        secret = "sk-test-secret-value-not-real"
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            (home / "secrets").mkdir()
            (home / "secrets" / "openai.key").write_text(secret + "\n")
            self.assertEqual(census.load_key("openai", {}, home), secret)
            with self.assertRaises(census.CensusError) as caught:
                census.load_key("openai", {"OPENAI_API_KEY": " \n"}, home)
            self.assertNotIn(secret, str(caught.exception))
            (home / "secrets" / "openai.key").write_text("line-one\nline-two\n")
            with self.assertRaises(census.CensusError) as caught:
                census.load_key("openai", {}, home)
            self.assertNotIn("line-one", str(caught.exception))

    def test_fixture_has_no_team_or_key_material(self):
        for path in FIXTURE.rglob("*"):
            if not path.is_file():
                continue
            text = path.read_text(errors="replace")
            self.assertNotIn("team_", text, path.name)
            self.assertNotRegex(text, r"sk-[A-Za-z0-9]{8,}")


class CommandTests(unittest.TestCase):
    def test_fixture_command_does_not_rewrite_tables(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = census.registry_path(ROOT)
            original = path.read_text()
            dest = Path(tmp) / "models.json"
            dest.write_text(original)
            result = subprocess.run(
                [
                    sys.executable,
                    str(ROOT / "tools/dev/api_model_census.py"),
                    "--fixture",
                    str(FIXTURE),
                    "--write",
                    "--registry",
                    str(dest),
                ],
                cwd=ROOT,
                text=True,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                check=False,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("anthropic revision=", result.stdout)
            self.assertIn("  unchanged", result.stdout)
            self.assertNotIn("changed ", result.stdout)
            self.assertEqual(
                [line for line in result.stdout.splitlines() if line.startswith("  removed ")],
                [
                    "  removed gpt-6.2-sol still in the table; pass --drop-removed",
                    "  removed gpt-6.2-astra still in the table; pass --drop-removed",
                    "  removed gpt-6.3-astra still in the table; pass --drop-removed",
                    "  removed gpt-daybreak-blue-latest still in the table; pass --drop-removed",
                    "  removed gpt-daybreak-red-latest still in the table; pass --drop-removed",
                ],
            )
            self.assertEqual(dest.read_text(), original)
            self.assertEqual(path.read_text(), original)

    def test_partial_xai_docs_fixture_refuses_drop_removed(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            docs = root / "fixture/xai/docs"
            docs.mkdir(parents=True)
            shutil.copy2(FIXTURE / "xai/docs/grok-4.7.md", docs / "grok-4.7.md")
            registry = root / "models.json"
            original = census.registry_path(ROOT).read_text()
            registry.write_text(original)
            bundle = census.load_fixture(root / "fixture")
            self.assertIsNone(bundle["xai"]["listed"])
            result = subprocess.run(
                [
                    sys.executable,
                    str(ROOT / "tools/dev/api_model_census.py"),
                    "--provider",
                    "xai",
                    "--fixture",
                    str(root / "fixture"),
                    "--write",
                    "--drop-removed",
                    "--registry",
                    str(registry),
                ],
                cwd=ROOT,
                text=True,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                check=False,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("refusing --drop-removed", result.stderr)
            self.assertEqual(registry.read_text(), original)


if __name__ == "__main__":
    unittest.main()
