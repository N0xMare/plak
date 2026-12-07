//! Sessions the predecessor build sealed reopen exactly under this build.
//!
//! The fixture was produced by the predecessor's own builders; this build must
//! reopen every case without rewriting an identity, including Codex sessions
//! whose process schemas this build no longer presents to fresh sessions.

use super::*;
use crate::hosted::agent::tests::production_predecessor::production_predecessor_runtime_for;
use plakous::sessions::{
    AgentSessions, OpenSessionOutcome, OpenSessionRequest, SessionBackend, SessionLocator,
    SessionOperationId, SessionRuntimeBinding,
};
use plakous_host_protocol::topology::{SpawnAgentRequest, Tier, WriterMode};
use std::os::unix::fs::PermissionsExt as _;

const PREDECESSOR_COMMIT: &str = "2423a5141121a15a875ccaa33872fc94fa8b80c5";

fn tree_extensions(
    tree_id: &str,
    child: Option<(&str, &str)>,
    vocabulary: Option<crate::hosted::agent_tree_tools::TopologyVocabulary>,
) -> Result<ProductToolExtensions, Box<dyn std::error::Error>> {
    let mut tree = crate::hosted::agent_tree::ProductAgentTree::bootstrap_root_for_test(
        tree_id,
        "root",
        "owner",
        PathBuf::from("/"),
        "selected-tuple",
        WriterMode::SingleLease,
    )
    .unwrap();
    let caller = match child {
        Some((name, role)) => {
            tree.spawn_agent(
                "root",
                &SpawnAgentRequest::test_named(
                    name,
                    Tier::ReadOnly,
                    role,
                    "Review the synthetic fixture.",
                ),
                None,
            )
            .unwrap()
            .agent_id
        }
        None => "root".to_owned(),
    };
    let tree = Arc::new(Mutex::new(tree));
    Ok(match vocabulary {
        Some(vocabulary) => crate::hosted::topology_extensions::topology_tool_extensions_in(
            tree, caller, vocabulary,
        )?,
        None => crate::hosted::topology_extensions::topology_tool_extensions(tree, caller)?,
    })
}

fn native_direct_runtime(
    case: &serde_json::Value,
    frozen: Arc<plakous::sessions::FrozenSessionPresentation>,
) -> Result<SessionRuntimeBinding, Box<dyn std::error::Error>> {
    let provider = match case["provider"].as_str().unwrap() {
        "claude" => NativeProvider::Claude,
        "codex" => NativeProvider::Codex,
        "grok" => NativeProvider::Xai,
        other => panic!("unknown fixture provider {other}"),
    };
    let model = case["model"].as_str().unwrap();
    let authority = case["authority"].as_str().unwrap();
    let extensions = tree_extensions(
        "previous-release-tree",
        case["child"]
            .as_bool()
            .unwrap()
            .then_some(("review", "reviewer")),
        Some(if provider == NativeProvider::Xai {
            crate::hosted::agent_tree_tools::TopologyVocabulary::TaskTools
        } else {
            crate::hosted::agent_tree_tools::TopologyVocabulary::Plak
        }),
    )?
    .with_frozen_presentation(Some(frozen));
    let extras = extensions.names().cloned().collect::<Vec<_>>();
    let registry = coding_tool_registry_with_extensions(
        authority,
        CompositionSelection::Direct,
        false,
        &extensions,
    )?;
    let selected = selected_coding_provider_configuration(
        provider,
        ModelId::new(model)?,
        ReasoningEffort::High,
        provider.enrolled_tool_mode(model),
        CompositionSelection::Direct,
    )?;
    let node = node_session(
        plakous::tools::JobConfig::default(),
        standard_model(&selected, case["family"].as_str().unwrap())?,
        &registry,
        &extensions,
        &extras,
        SessionToolFence::Full,
        None,
    )?;
    let bound = node
        .configuration
        .effective()
        .behavior()
        .output_bound
        .bound();
    // As on a product reopen, the checkpoint supplies the projection and plan.
    let builder = plakous::agent::AgentBuilder::new(
        node.configured_model,
        registry,
        Arc::new(stamped_workspace_policy(
            Path::new("/"),
            Path::new(""),
            None,
        )?),
    )
    .projection_admission(Arc::new(
        crate::hosted::coding_routes::ProductProjectionAdmission,
    ))
    .identity_sources(
        Arc::new(plakous::model::FixedClock::new(
            plakous::model::Timestamp::new(1, 0)?,
        )),
        Arc::new(plakous::model::SystemIdGenerator),
    )
    .request_policy(plakous::agent::AgentRequestPolicy::new(
        plakous::agent::GenerationLimits::new(bound, Vec::new())?,
        plakous::agent::ReasoningPolicy::Enabled {
            effort: Some(ReasoningEffort::High),
            requirement: CapabilityRequirement::Required,
        },
    ));
    Ok(SessionRuntimeBinding::new(builder))
}

#[tokio::test]
async fn predecessor_sealed_sessions_reopen_exactly_or_refuse_retired_evaluators() -> Result<(), Box<dyn std::error::Error>> {
    let fixtures =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/hosted/fixtures/predecessor-bindings");
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixtures.join("manifest.json"))?)?;
    assert_eq!(manifest["source_commit"], PREDECESSOR_COMMIT);
    assert_eq!(manifest["runtime_epoch"], 39);
    assert_eq!(
        manifest["runtime_schema"],
        plakous::sessions::RUNTIME_STORE_SCHEMA_VERSION
    );
    let bytes = std::fs::read(fixtures.join("runtime.sqlite3"))?;
    assert_eq!(
        plakous::model::sha256_hex(&[&bytes]),
        manifest["sha256"].as_str().unwrap()
    );
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("runtime.sqlite3");
    std::fs::write(&database, &bytes)?;
    std::fs::set_permissions(&database, std::fs::Permissions::from_mode(0o600))?;
    let sessions = AgentSessions::new(SessionBackend::sqlite(&database)?)?;
    let cases = manifest["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 19);
    for case in cases {
        let authority = case["authority"].as_str().unwrap();
        let locator: SessionLocator = case["locator"].as_str().unwrap().parse()?;
        let frozen = Arc::new(sessions.created_tool_presentation(locator).await?);
        assert_eq!(
            serde_json::to_value(frozen.configuration().selected_identity())?,
            case["selected"],
            "{authority}"
        );
        assert_eq!(
            serde_json::to_value(frozen.configuration().effective_identity())?,
            case["effective"],
            "{authority}"
        );
        let composition = case["composition"].as_str().map(|name| {
            [
                CompositionSelection::Direct,
                CompositionSelection::NativePtc,
                CompositionSelection::JsPtc,
                CompositionSelection::PyPtc,
            ]
            .into_iter()
            .find(|composition| composition.as_str() == name)
            .unwrap()
        });
        // Code Mode sessions recorded the retired sidecar evaluators; they are
        // refused before any dispatch instead of reopening on another engine.
        let code_mode =
            composition.is_some_and(|composition| composition != CompositionSelection::Direct);
        let runtime = if case["production_native"] == true {
            let provider = match case["native_provider"].as_str() {
                Some("codex") => NativeProvider::Codex,
                Some("claude") => NativeProvider::Claude,
                // Older producers chose the provider from the composition.
                _ if composition == Some(CompositionSelection::NativePtc) => NativeProvider::Codex,
                _ => NativeProvider::Claude,
            };
            let roots = match ProductStateRoots::with_doubles(
                directory.path().join(authority),
                directory.path().join("state"),
            )
            .for_exact_reopen(&sessions, locator)
            .await
            {
                Err(error) if code_mode => {
                    assert!(
                        error.to_string().contains("incompatible"),
                        "{authority}: {error}"
                    );
                    continue;
                }
                roots => roots?,
            };
            Box::pin(production_predecessor_runtime_for(
                roots,
                authority,
                composition.unwrap(),
                provider,
                true,
            ))
            .await?
        } else if case["platform"] == true {
            let child = case["child"].as_bool().unwrap();
            let extensions = tree_extensions(
                "previous-api-tree",
                child.then_some(("orchestrate", "supervisor")),
                None,
            )?
            .with_frozen_presentation(Some(Arc::clone(&frozen)));
            crate::hosted::platform::tests::previous_fixture_runtime(
                &extensions,
                Path::new("/"),
                authority,
                true,
                child,
                composition.unwrap(),
            )
            .await?
        } else {
            native_direct_runtime(case, Arc::clone(&frozen))?
        };
        let opened = sessions
            .open(OpenSessionRequest::new(
                SessionOperationId::new(format!("candidate:{authority}"))?,
                locator,
                runtime,
            ))
            .await;
        let opened = match opened {
            Err(error) if code_mode => {
                assert!(
                    error.to_string().contains("incompatible build"),
                    "{authority}: {error}"
                );
                continue;
            }
            opened => opened.map_err(|error| format!("{authority}: {error}"))?,
        };
        assert!(!code_mode, "{authority}: a sidecar-era Code Mode session reopened");
        let OpenSessionOutcome::Opened { session, .. } = opened else {
            panic!("predecessor exact open: {authority}");
        };
        assert_eq!(
            serde_json::to_value(session.agent().harness_plan().plan_digest())?,
            case["plan"],
            "{authority}"
        );
        assert_eq!(session.release().await?, locator, "{authority}");
    }
    Ok(())
}
