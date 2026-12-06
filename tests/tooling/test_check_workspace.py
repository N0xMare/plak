"""Unit tests for the streamlined `tools/gate/check_workspace.py` policy checker."""

from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools/gate"))

import check_workspace as checker  # noqa: E402


class CheckWorkspacePolicyTests(unittest.TestCase):
    def test_live_workspace_passes(self) -> None:
        self.assertEqual(checker._check_workspace(ROOT), 0)

    def test_registry_boundary_includes_optional_but_not_dev_dependencies(self) -> None:
        def package(name, publish, dependencies=()):
            return checker.Package(
                name,
                Path(name) / "Cargo.toml",
                name,
                "",
                "published-internal" if publish is None else "repository-only",
                False,
                {},
                {"publish": publish, "dependencies": list(dependencies)},
            )

        facade = package(
            "plakous",
            None,
            (
                {"name": "engine", "optional": True},
                {"name": "host", "kind": "dev"},
            ),
        )
        engine = package("engine", None, ({"name": "leaf"},))
        packages = {
            "plakous": facade,
            "engine": engine,
            "leaf": package("leaf", None),
            "host": package("host", []),
        }
        self.assertEqual(checker.registry_cohort_errors(packages), [])
        packages["leaf"] = package("leaf", [])
        packages["host"] = package("host", None)
        self.assertEqual(
            [message.split(":", 1)[0] for message in checker.registry_cohort_errors(packages)],
            ["host", "leaf"],
        )

    def test_publishable_dev_dependencies_are_path_only(self) -> None:
        def package(name, publish, manifest):
            return checker.Package(
                name,
                Path(name) / "Cargo.toml",
                name,
                "",
                "",
                False,
                manifest,
                {"publish": publish},
            )

        manifest = {"dev-dependencies": {"leaf": {"path": "../leaf", "default-features": False}}}
        target = manifest.setdefault("target", {}).setdefault("cfg(unix)", {})
        packages = {
            "facade": package("facade", None, manifest),
            "leaf": package("leaf", ["crates-io"], {}),
            "host": package("host", [], {"dev-dependencies": {"leaf": "1"}}),
        }
        workspace = checker.Workspace(
            ROOT,
            None,
            packages,
            {"workspace": {"dependencies": {"alias": {"package": "leaf", "version": "1"}}}},
        )
        self.assertEqual(checker.registry_dev_dependency_errors(workspace), [])
        for declaration in (
            {"workspace": True},
            {"package": "leaf", "path": "../leaf", "version": "*"},
            {"package": "leaf", "version": "1"},
        ):
            with self.subTest(declaration=declaration):
                target["dev-dependencies"] = {"alias": declaration}
                self.assertEqual(len(checker.registry_dev_dependency_errors(workspace)), 1)
        target["dev-dependencies"] = {"alias": {"package": "leaf", "path": "../leaf"}}
        self.assertEqual(checker.registry_dev_dependency_errors(workspace), [])

    def test_cycles_allow_only_the_exact_fixture_dev_edges(self) -> None:
        def dependency(name, kind=None, defaults=True, features=()):
            return {
                "name": name,
                "kind": kind,
                "uses_default_features": defaults,
                "features": list(features),
            }

        def pkg(name, edge):
            return checker.Package(
                name,
                Path(name) / "Cargo.toml",
                name,
                "",
                "",
                False,
                {},
                {"dependencies": [edge]},
            )

        for fixture, owner, features in (
            ("plakous-agent", "plakous", ()),
            ("plakous-tools", "plakous-runner", ()),
            ("plakous-providers", "plakous", ("test-support", "store")),
            ("plakous-tools", "plakous", ()),
        ):
            for kind, defaults, requested in (
                ("dev", False, features),
                ("dev", False, (*features, "extra")),
                *((("dev", False, features[:-1]),) if features else ()),
                ("dev", True, features),
                (None, False, features),
                ("build", False, features),
            ):
                with self.subTest(
                    fixture=fixture, owner=owner, kind=kind, defaults=defaults, features=requested
                ):
                    graph = {
                        fixture: pkg(fixture, dependency(owner, kind, defaults, requested)),
                        owner: pkg(owner, dependency(fixture)),
                    }
                    expected_exemption = (
                        (fixture, owner) != ("plakous-tools", "plakous")
                        and kind == "dev"
                        and not defaults
                        and requested == features
                    )
                    errors = checker.dependency_cycle_errors(graph)
                    if expected_exemption:
                        self.assertEqual(errors, [])
                    else:
                        self.assertEqual(
                            errors, [f"workspace dependency cycle reaches {min(graph)}"]
                        )

    def test_lints_forbid_unsafe(self) -> None:
        self.assertEqual(
            checker.validate_local_production_lints({"pkg": {"lints": {"workspace": True}}}),
            [],
        )
        errors = checker.validate_local_production_lints({"pkg": {}})
        self.assertEqual(len(errors), 1)
        self.assertIn("workspace lint inheritance", errors[0])

    def test_commit_trace_forbids_sql_returning(self) -> None:
        clean = checker.validate_commit_trace_sql(
            "plakous", {"src/sessions/store/sqlite.rs": 'let q = "INSERT INTO t VALUES (1)";'}
        )
        self.assertEqual(clean, [])
        bad = checker.validate_commit_trace_sql(
            "plakous",
            {"src/sessions/store/sqlite.rs": 'let q = "INSERT INTO t VALUES (1) RETURNING id";'},
        )
        self.assertEqual(len(bad), 1)
        self.assertIn("RETURNING", bad[0])
        test_only = checker.validate_commit_trace_sql(
            "plakous",
            {
                "src/sessions/store/sqlite.rs": (
                    '#[cfg(test)] mod tests { fn t() { let _ = "INSERT INTO t RETURNING id"; } }'
                )
            },
        )
        self.assertEqual(test_only, [])

    def test_provider_modules_reject_reverse_and_cross_family_imports(self) -> None:
        cases = [
            ("src/auth/oauth.rs", "use crate::exchange::Attempt;", "exchange"),
            ("src/auth/mod.rs", "use super::families::responses::Wire;", "families::responses"),
            (
                "src/exchange/mod.rs",
                "use super::{transport, families::messages::Wire};",
                "families::messages",
            ),
            ("src/families/responses/mod.rs", "use super::messages::Wire;", "families::messages"),
            (
                "src/families/messages/mod.rs",
                "type Wire = super::super::anthropic::Wire;",
                "anthropic",
            ),
            ("src/openai/model.rs", "mod nested { use super::super::super::xai::Model; }", "xai"),
            ("src/transport/mod.rs", "use super::{gateway, auth::api_key};", "auth"),
            ("src/gateway/protocol/mod.rs", "use super::super::transport;", "transport"),
            ("src/openai/mod.rs", "use crate as all_providers;", "<crate root>"),
        ]
        for path, source, forbidden in cases:
            with self.subTest(path=path, source=source):
                errors = checker.validate_provider_foundation_imports({path: source})
                self.assertEqual(len(errors), 1)
                self.assertIn(f"[{forbidden!r}]", errors[0])

    def test_provider_direction_resolves_path_modules_at_the_declared_depth(self) -> None:
        sources = {
            "src/lib.rs": "mod auth;",
            "src/auth/mod.rs": '#[path = "platform/deeper/implementation.rs"] mod logic;',
            "src/auth/platform/deeper/implementation.rs": "use super::super::exchange::Attempt;",
        }
        errors = checker.validate_provider_foundation_imports(sources)
        self.assertEqual(len(errors), 1)
        self.assertIn("auth has forbidden module imports ['exchange']", errors[0])

    def test_provider_direction_accepts_local_and_forward_imports_not_test_imports(self) -> None:
        sources = {
            "src/anthropic/mod.rs": "use super::families::messages::Wire;",
            "src/auth/refresh.rs": """
                use super::Credentials;
                use super::super::{gateway::protocol, transport};
                #[cfg(test)]
                use crate::native_auth_fixture::{fixture, clock};
            """,
            "src/families/responses/mod.rs": "use super::super::{auth, exchange};",
        }
        self.assertEqual(checker.validate_provider_foundation_imports(sources), [])

    def test_neutral_sources_forbid_provider_names(self) -> None:
        self.assertEqual(
            checker.validate_neutral_sources("plakous-model", {"src/lib.rs": "pub struct Foo;"}),
            [],
        )
        bad = checker.validate_neutral_sources(
            "plakous-model", {"src/lib.rs": 'pub const PROVIDER: &str = "openai";'}
        )
        self.assertEqual(len(bad), 1)
        self.assertIn("openai", bad[0])

    def test_tracked_hygiene_catches_home_paths_and_private_names(self) -> None:
        self.assertEqual(checker.hygiene_findings("a.rs", b'let p = "/home/user/proj";'), [])
        bad_home = checker.hygiene_findings("a.rs", b'let p = "/ho' + b'me/alice/proj";')
        self.assertEqual(len(bad_home), 1)
        self.assertIn("/ho" + "me/alice", bad_home[0])
        bad_priv = checker.hygiene_findings(
            "a.rs", b"host = secretbox.local\n", frozenset({b"secretbox"})
        )
        self.assertEqual(len(bad_priv), 1)
        self.assertIn("secretbox", bad_priv[0])

    def test_claude_oauth_state_comparison_pin(self) -> None:
        good = """
        fn parse_claude_oauth_authorization_input(state: Option<&str>, expected_state: &str) -> Option<()> {
            if let Some(state) = state
                && !bool::from(state.as_bytes().ct_eq(expected_state.as_bytes()))
            {
                return None;
            }
            Some(())
        }
        """
        self.assertEqual(checker.validate_claude_oauth_state_comparison(good), [])
        bad = good.replace(
            "!bool::from(state.as_bytes().ct_eq(expected_state.as_bytes()))",
            "state != expected_state",
        )
        self.assertEqual(len(checker.validate_claude_oauth_state_comparison(bad)), 1)

    def test_cli_security_sources_forbid_proc_environ_and_unreviewed_sites(self) -> None:
        self.assertEqual(
            checker.validate_cli_security_sources("plakd", {"src/clean.rs": "pub fn ok() {}"}),
            [],
        )
        bad_proc = checker.validate_cli_security_sources(
            "plakd", {"src/bad.rs": 'let p = "/proc/self/environ";'}
        )
        self.assertTrue(any("/proc/self/environ" in e for e in bad_proc), bad_proc)

        bad_env = checker.validate_cli_security_sources(
            "plakd", {"src/bad.rs": 'use std::env; fn f() { let _ = env::var("X"); }'}
        )
        self.assertTrue(any("environment reader outside" in e for e in bad_env), bad_env)

        bad_proc_spawn = checker.validate_cli_security_sources(
            "plakd",
            {"src/bad.rs": 'use std::process::Command; fn f() { let _ = Command::new("sh"); }'},
        )
        self.assertTrue(any("std::process is outside" in e for e in bad_proc_spawn), bad_proc_spawn)

        bad_foreign = checker.validate_cli_security_sources(
            "plakd", {"src/bad.rs": 'extern "C" { fn getenv(name: *const i8) -> *const i8; }'}
        )
        self.assertTrue(any("foreign" in e for e in bad_foreign), bad_foreign)

        bad_chdir = checker.validate_cli_security_sources(
            "plakd", {"src/bad.rs": 'use std::env; fn f() { let _ = env::set_current_dir("/"); }'}
        )
        self.assertTrue(any("set_current_dir" in e for e in bad_chdir), bad_chdir)

        bad_delegated = checker.validate_cli_security_sources(
            "plakd", {"src/bad.rs": 'let _ = "--api-key"; let _ = CodexLoginStore;'}
        )
        self.assertGreaterEqual(len(bad_delegated), 2)

    def test_facade_only_sources_forbid_component_crates(self) -> None:
        self.assertEqual(
            checker.validate_facade_only_sources(
                "plakd",
                {"src/a.rs": "use plakous::model::Turn; use plakous_host_protocol::Core;"},
                permitted=("plakous-host-protocol",),
            ),
            [],
        )
        bad = checker.validate_facade_only_sources(
            "plakd",
            {"src/a.rs": "use plakous_model::Turn;"},
            permitted=("plakous-host-protocol",),
        )
        self.assertEqual(len(bad), 1)
        self.assertIn("plakous-model", bad[0])

    def test_package_local_includes_and_workspace_excludes(self) -> None:
        self.assertEqual(
            checker.validate_package_local_includes(
                "plakd", {"src/a.rs": 'const X: &str = include_str!("data/help.txt");'}
            ),
            [],
        )
        bad_inc = checker.validate_package_local_includes(
            "plakd", {"src/a.rs": 'const X: &str = include_str!("../../Cargo.toml");'}
        )
        self.assertEqual(len(bad_inc), 1)
        self.assertIn("outside the package root", bad_inc[0])

        self.assertEqual(
            checker.validate_workspace_excludes(
                {"exclude": [".plak", "tests/fixtures/facade-consumer"]}
            ),
            [],
        )
        missing_plak = checker.validate_workspace_excludes({"exclude": []})
        self.assertTrue(any(".plak" in e for e in missing_plak))
        unknown_ex = checker.validate_workspace_excludes({"exclude": [".plak", "crates/secret"]})
        self.assertTrue(any("crates/secret" in e for e in unknown_ex))

    def test_product_modules_cannot_reach_their_callers(self) -> None:
        for path, source, forbidden in (
            ("src/workspace/ops.rs", "use crate::{hosted, workspace::snapshot};", "hosted"),
            ("src/workspace/ops.rs", "fn f() { super::super::home::resolve(); }", "home"),
            ("src/workspace/ops.rs", "use crate::orchestration::tree;", "orchestration"),
            ("src/orchestration/tree.rs", "use crate::hosted::agent;", "hosted"),
            ("src/orchestration/tree.rs", "use crate::hosted::cloud::object;", "hosted"),
            ("src/orchestration/tree.rs", "use crate::store::sessions;", "store"),
            ("src/hosted/platform.rs", "use crate::{workspace, product_config};", "product_config"),
            ("src/hosted/cloud/sql.rs", "use crate::orchestration::tree;", "orchestration"),
        ):
            with self.subTest(path=path, source=source):
                errors = checker.validate_product_module_imports({path: source})
                self.assertEqual(len(errors), 1, errors)
                self.assertIn(forbidden, errors[0])

    def test_product_modules_can_reach_dependencies_and_siblings(self) -> None:
        self.assertEqual(
            checker.validate_product_module_imports(
                {
                    "src/workspace/ops.rs": "use super::snapshot;",
                    "src/orchestration/tree.rs": "use crate::workspace::occupancy_vcs;",
                    "src/orchestration/store/wasm.rs": "use crate::hosted::cloud::sql::{Bind, Row};",
                    "src/hosted/platform.rs": "use crate::{orchestration::epoch, hosted::agent};",
                }
            ),
            [],
        )

    def test_facade_prompt_code_cannot_reach_composition_or_packs(self) -> None:
        errors = checker.validate_facade_prompt_imports(
            {
                "src/prompt_impl/plan.rs": "use crate::{composition, mcp, packs, tools};",
                "src/prompt_impl/profiles.rs": "use plakous_tools::ToolPack;",
                "src/local_composition/mod.rs": "use crate::composition;",
            }
        )
        self.assertEqual(len(errors), 1)
        self.assertIn("['composition', 'mcp', 'packs', 'tools']", errors[0])
        errors = checker.validate_facade_prompt_imports(
            {
                "src/prompt_impl/mod.rs": "mod nested { use super::super::packs; }",
                "src/prompt_impl/plan.rs": "use super::{identity, super::tools};",
            }
        )
        self.assertEqual(len(errors), 2)
        self.assertIn("['packs']", errors[0])
        self.assertIn("['tools']", errors[1])

    def test_product_session_authority_and_home_discovery_guards(self) -> None:
        bad_auth = checker.validate_product_session_authority_sources(
            "plakd", {"src/x.rs": "fn maybe_compact_session() {}"}
        )
        self.assertEqual(len(bad_auth), 1)
        self.assertEqual(
            checker.validate_product_home_discovery("plakd", {"src/x.rs": "PlakPaths::from_env()"}),
            [],
        )
        bad_home = checker.validate_product_home_discovery(
            "plakd-core", {"src/hosted/x.rs": "PlakPaths::from_env()"}
        )
        self.assertEqual(len(bad_home), 1)

    def test_portable_closure_findings_flag_native_crates_and_tokio_features(self) -> None:
        nodes = [
            checker._TreeNode(0, "plakous-model", "0.0.4", (), False),
            checker._TreeNode(1, "serde_derive", "1.0.0", (), False, proc_macro=True),
            checker._TreeNode(2, "libc", "0.2.0", (), False),
            checker._TreeNode(1, "tokio", "1.0.0", ("sync", "net"), False),
            checker._TreeNode(1, "rusqlite", "0.35.0", (), False),
            checker._TreeNode(1, "plakous-runner", "0.0.4", (), False),
            checker._TreeNode(1, "plakous-runner", "0.0.4", ("native",), False),
        ]
        findings = checker.closure_findings("plakous-model", "default", nodes)
        self.assertEqual(len(findings), 3, findings)
        self.assertTrue(any("tokio v1.0.0 feature net" in f for f in findings))
        self.assertTrue(any("rusqlite v0.35.0" in f for f in findings))
        self.assertTrue(any("plakous-runner v0.0.4 feature native" in f for f in findings))
        self.assertFalse(any("libc" in f for f in findings))

    def test_worker_lock_rejects_drift_but_allows_a_subset_of_root_versions(self) -> None:
        def lock(name: str, version: str) -> str:
            return f'[[package]]\nname = "{name}"\nversion = "{version}"\n'

        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            example = root / "examples/wasm-worker/Cargo.lock"
            example.parent.mkdir(parents=True)
            (root / "Cargo.lock").write_text(lock("shared", "1.0.0") + lock("shared", "2.0.0"))
            example.write_text(lock("shared", "2.0.0") + lock("example-only", "0.1.0"))
            self.assertEqual(checker.worker_lockfile_errors(root), [])

            example.write_text(lock("shared", "3.0.0"))
            findings = checker.worker_lockfile_errors(root)
            self.assertEqual(len(findings), 1, findings)
            self.assertIn("shared 3.0.0 differs from Cargo.lock (1.0.0, 2.0.0)", findings[0])

    def test_supported_compile_fixture_validator_detects_manifest_and_file_drift(self) -> None:
        contract = {"manifest": {"package": {"name": "x"}}, "files": {"Cargo.toml", "src/main.rs"}}
        self.assertEqual(
            checker.validate_supported_compile_fixture(
                "x-consumer", {"package": {"name": "x"}}, {"Cargo.toml", "src/main.rs"}, contract
            ),
            [],
        )
        drift = checker.validate_supported_compile_fixture(
            "x-consumer", {"package": {"name": "y"}}, {"Cargo.toml"}, contract
        )
        self.assertEqual(len(drift), 2, drift)


if __name__ == "__main__":
    unittest.main()
