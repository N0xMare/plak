use plakous_model::{
    ActiveFamilyArtifact, CanonicalHistory, ConversationView, InstructionBlock, InstructionSource,
    ProviderStateKind, ToolChoice, ValidationMode, WorkingProjection,
};
use serde_json::Value;

use super::*;
use crate::families::responses::request::tests::{
    CODEX, active_artifact, active_replay_fixture_with_encrypted, descriptor,
    harness_plan_identity, metadata, operation_authority, output_artifact,
    projector_history_fixture, same_digest_fixture, stored_replay_fixture, target_values,
};
use crate::families::responses::test_support::model_request_builder;
use crate::families::responses::{
    ResponsesArtifactCodec, ResponsesRequestConfig, ResponsesRequestPolicy,
    ResponsesSemanticRevisions, ResponsesStoragePolicy, lower_responses_request,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const ROUTE: &str = "responses-test-route";
const OUTPUT: ResponsesReplayKind<'static> = ResponsesReplayKind::new("openai.output_item", 2);
const PREVIOUS: ResponsesReplayKind<'static> =
    ResponsesReplayKind::new("openai.previous_response_id", 1);

/// One request prepared against one artifact fixture.
struct Case {
    name: &'static str,
    active: ActiveFamilyArtifact,
    request: ModelRequest,
    authority: ResponsesRequestAuthority,
    output: ResponsesReplayKind<'static>,
    opaque: Option<ResponsesReplayKind<'static>>,
    previous: Option<ResponsesReplayKind<'static>>,
    now: Timestamp,
}

impl Case {
    fn new(
        name: &'static str,
        active: &ActiveFamilyArtifact,
        request: &ModelRequest,
        authority: ResponsesRequestAuthority,
        now: Timestamp,
    ) -> Self {
        Self {
            name,
            active: active.clone(),
            request: request.clone(),
            authority,
            output: OUTPUT,
            opaque: None,
            previous: None,
            now,
        }
    }
}

/// The state a session would hold for this artifact, after a store round trip.
fn state_of(active: &ActiveFamilyArtifact) -> ResponsesState {
    let artifact = ResponsesArtifactCodec::decode_inert(active.bytes()).expect("artifact bytes");
    let state = ResponsesState::from_artifact(&artifact);
    let stored: ProviderState =
        serde_json::from_slice(&serde_json::to_vec(&state.encode().expect("encode")).unwrap())
            .unwrap();
    let decoded = ResponsesState::decode(&stored).expect("decode");
    assert_eq!(decoded, state);
    decoded
}

type Lowered = Result<Vec<Result<Value, ResponsesRequestError>>, ResponsesRequestError>;

fn lower_each(
    request: &ModelRequest,
    bridge: Result<ResponsesArtifactReplayBridge, ResponsesRequestError>,
    policies: &[ResponsesRequestPolicy],
) -> Lowered {
    let bridge = bridge?;
    let (protocol, family, model) = target_values().unwrap();
    let affinity = Digest::sha256(DigestDomain::CacheAffinity, 1, &[b"branch"]).unwrap();
    let mut bodies = Vec::new();
    for policy in policies {
        for cache_affinity in [None, Some(&affinity)] {
            let config = ResponsesRequestConfig::new(
                &protocol,
                Some(&family),
                &model,
                *policy,
                Some(bridge.context()),
            )
            .with_cache_affinity(cache_affinity);
            bodies.push(
                lower_responses_request(request, config).map(|lowered| lowered.body().clone()),
            );
        }
    }
    Ok(bodies)
}

/// Lowers `case` through the artifact and through its state and requires the
/// same bodies or the same error. Returns the artifact path's result.
fn assert_parity(case: Case) -> Lowered {
    let policies: &[ResponsesRequestPolicy] = match case.authority.storage() {
        ResponsesStoragePolicy::ProviderStored => &[ResponsesRequestPolicy::openai_platform(
            ResponsesStoragePolicy::ProviderStored,
            false,
            false,
        )],
        ResponsesStoragePolicy::Stateless => &[
            CODEX,
            ResponsesRequestPolicy::openai_platform_stateless(),
            ResponsesRequestPolicy::supergrok_stateless(),
            ResponsesRequestPolicy::xai_platform_stateless("reasoning.encrypted_content"),
            ResponsesRequestPolicy::openrouter_stateless(),
        ],
    };
    let from_artifact = ResponsesArtifactReplayBridge::from_active_artifact(
        &case.active,
        &case.request,
        case.authority.clone(),
        case.output,
        case.opaque,
        case.previous,
        case.now,
    );
    let from_state = state_of(&case.active).replay_bridge(
        &case.request,
        case.authority,
        case.output,
        case.opaque,
        case.previous,
        case.now,
    );
    let expected = lower_each(&case.request, from_artifact, policies);
    let actual = lower_each(&case.request, from_state, policies);
    assert_eq!(actual, expected, "{}", case.name);
    expected
}

fn previous_response_ids(lowered: &Lowered) -> Vec<Option<String>> {
    lowered
        .as_ref()
        .expect("bridge")
        .iter()
        .map(|body| {
            body.as_ref()
                .expect("body")
                .get("previous_response_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect()
}

fn authority_with_affinity(
    request: &ModelRequest,
    storage: ResponsesStoragePolicy,
) -> Result<ResponsesRequestAuthority, Box<dyn std::error::Error>> {
    let descriptor = descriptor(ROUTE)?;
    let plan = descriptor.validate_request(request.clone(), ValidationMode::Strict)?;
    Ok(ResponsesRequestAuthority::from_admitted_operation(
        &descriptor,
        &plan,
        request,
        Digest::sha256(DigestDomain::ModelBinding, 1, &[ROUTE.as_bytes()])?,
        ResponsesSemanticRevisions::new(1, 1, 1)?,
        Some(Digest::sha256(
            DigestDomain::CacheAffinity,
            1,
            &[b"branch"],
        )?),
        storage,
    )?)
}

#[test]
fn stored_and_stateless_fixtures_lower_identically_from_state() -> TestResult {
    let fixture = stored_replay_fixture()?;
    let stored = ResponsesStoragePolicy::ProviderStored;
    let stateless = ResponsesStoragePolicy::Stateless;
    let next = &fixture.next_request;
    let third = fixture.third_request()?;
    let latest = active_artifact(&output_artifact(
        next,
        &third.request,
        ROUTE,
        vec![third.replay.clone()],
        ResponsesStorageMode::ProviderStored,
        "response-2",
        Some(fixture.expires),
        fixture.now,
        b"state-third-turn",
    )?)?;
    let stateless_active = fixture.stateless_artifact()?;
    let wrap_up = fixture.wrap_up_request()?;
    let drifted = model_request_builder(next.input().clone(), metadata()?)
        .resolved_harness_plan_identity(harness_plan_identity()?)
        .instructions(vec![InstructionBlock::new(
            InstructionSource::System,
            "answer briefly",
        )?])
        .tool_choice(ToolChoice::None)
        .build()?;
    let foreign_plan = model_request_builder(next.input().clone(), metadata()?)
        .resolved_harness_plan_identity(Digest::sha256(
            DigestDomain::ResolvedHarnessPlan,
            1,
            &[b"responses-foreign-tool-plan"],
        )?)
        .tool_choice(ToolChoice::None)
        .build()?;
    let now = fixture.now;

    let continued = assert_parity(Case {
        previous: Some(PREVIOUS),
        ..Case::new(
            "stored",
            &fixture.stored,
            next,
            operation_authority(next, ROUTE, stored)?,
            now,
        )
    });
    assert!(
        previous_response_ids(&continued)
            .iter()
            .all(|id| id.as_deref() == Some("response-1"))
    );
    let continued = assert_parity(Case {
        previous: Some(PREVIOUS),
        ..Case::new(
            "stored third turn",
            &latest,
            &third.request,
            operation_authority(&third.request, ROUTE, stored)?,
            now,
        )
    });
    assert!(
        previous_response_ids(&continued)
            .iter()
            .all(|id| id.as_deref() == Some("response-2"))
    );
    let replayed = assert_parity(Case::new(
        "stateless",
        &stateless_active,
        next,
        operation_authority(next, ROUTE, stateless)?,
        now,
    ));
    assert!(previous_response_ids(&replayed).iter().all(Option::is_none));
    let bodies = replayed.as_ref().expect("bridge");
    assert!(
        bodies
            .iter()
            .flatten()
            .any(|body| body.to_string().contains("encrypted-1"))
    );
    assert!(
        bodies
            .iter()
            .flatten()
            .any(|body| body.get("prompt_cache_key").is_some())
    );
    assert!(
        assert_parity(Case::new(
            "stateless wrap-up",
            &stateless_active,
            &wrap_up,
            operation_authority(&wrap_up, ROUTE, stateless)?,
            now,
        ))
        .is_ok()
    );

    let refused = [
        (
            Case {
                previous: None,
                ..Case::new(
                    "stored without previous kind",
                    &fixture.stored,
                    next,
                    operation_authority(next, ROUTE, stored)?,
                    now,
                )
            },
            ResponsesReplayError::IncompatibleEnvelope,
        ),
        (
            Case {
                previous: Some(PREVIOUS),
                ..Case::new(
                    "stored expired",
                    &fixture.stored,
                    next,
                    operation_authority(next, ROUTE, stored)?,
                    fixture.expires,
                )
            },
            ResponsesReplayError::ArtifactExpired,
        ),
        (
            Case {
                output: ResponsesReplayKind::new("openai.output_item", 1),
                previous: Some(PREVIOUS),
                ..Case::new(
                    "stored wrong output version",
                    &fixture.stored,
                    next,
                    operation_authority(next, ROUTE, stored)?,
                    now,
                )
            },
            ResponsesReplayError::IncompatibleEnvelope,
        ),
        (
            Case {
                previous: Some(PREVIOUS),
                ..Case::new(
                    "stale stored artifact",
                    &fixture.stored,
                    &third.request,
                    operation_authority(&third.request, ROUTE, stored)?,
                    now,
                )
            },
            ResponsesReplayError::ArtifactCanonicalMismatch,
        ),
        (
            Case::new(
                "foreign route",
                &stateless_active,
                next,
                operation_authority(next, "foreign-route", stateless)?,
                now,
            ),
            ResponsesReplayError::ArtifactTargetMismatch { axis: "route" },
        ),
        (
            Case::new(
                "storage drift",
                &stateless_active,
                &wrap_up,
                operation_authority(&wrap_up, ROUTE, stored)?,
                now,
            ),
            ResponsesReplayError::ArtifactTargetMismatch {
                axis: "storage-mode",
            },
        ),
        (
            Case::new(
                "tool plan drift",
                &stateless_active,
                &foreign_plan,
                operation_authority(&foreign_plan, ROUTE, stateless)?,
                now,
            ),
            ResponsesReplayError::ArtifactTargetMismatch { axis: "tool-plan" },
        ),
        (
            Case::new(
                "stable prefix drift",
                &stateless_active,
                &drifted,
                operation_authority(&drifted, ROUTE, stateless)?,
                now,
            ),
            ResponsesReplayError::ArtifactStablePrefixMismatch,
        ),
        (
            Case {
                opaque: Some(ResponsesReplayKind::new("openai.opaque_output", 1)),
                ..Case::new(
                    "undeclared opaque kind",
                    &stateless_active,
                    next,
                    operation_authority(next, ROUTE, stateless)?,
                    now,
                )
            },
            ResponsesReplayError::IncompatibleEnvelope,
        ),
        (
            Case::new(
                "cache affinity drift",
                &stateless_active,
                next,
                authority_with_affinity(next, stateless)?,
                now,
            ),
            ResponsesReplayError::ArtifactBindingMismatch,
        ),
    ];
    for (case, error) in refused {
        let name = case.name;
        assert_eq!(assert_parity(case), Err(error.into()), "{name}");
    }

    let original = next.input().history().segments();
    for segments in [
        vec![original[0].clone()],
        vec![
            original[0].clone(),
            original[2].clone(),
            original[1].clone(),
        ],
        vec![
            original[1].clone(),
            original[0].clone(),
            original[2].clone(),
        ],
    ] {
        let malformed = model_request_builder(
            ConversationView::from_shared(
                CanonicalHistory::new(segments)?,
                WorkingProjection::default(),
            ),
            metadata()?,
        )
        .resolved_harness_plan_identity(harness_plan_identity()?)
        .build()?;
        let authority = operation_authority(&malformed, ROUTE, stateless)?;
        assert!(
            assert_parity(Case::new(
                "malformed history",
                &stateless_active,
                &malformed,
                authority,
                now
            ))
            .is_err()
        );
    }
    Ok(())
}

#[test]
fn active_replay_fixtures_lower_identically_from_state() -> TestResult {
    let now = Timestamp::new(1_700_000_000, 0)?;
    let expiry = Some(Timestamp::new(1_700_000_100, 0)?);
    for (name, storage, expires_at, status, encrypted, previous) in [
        (
            "stateless",
            ResponsesStorageMode::Stateless,
            None,
            Some("completed"),
            Some("enc"),
            None,
        ),
        (
            "stored",
            ResponsesStorageMode::ProviderStored,
            expiry,
            Some("completed"),
            Some("enc"),
            Some(PREVIOUS),
        ),
        (
            "codex reasoning without status",
            ResponsesStorageMode::Stateless,
            None,
            None,
            Some("enc"),
            None,
        ),
        (
            "reasoning without ciphertext",
            ResponsesStorageMode::Stateless,
            None,
            Some("completed"),
            None,
            None,
        ),
    ] {
        let (request, active) =
            active_replay_fixture_with_encrypted(storage, expires_at, status, encrypted)?;
        let policy = match storage {
            ResponsesStorageMode::Stateless => ResponsesStoragePolicy::Stateless,
            ResponsesStorageMode::ProviderStored => ResponsesStoragePolicy::ProviderStored,
        };
        for at in [now, Timestamp::new(1_700_000_100, 0)?] {
            let authority = operation_authority(&request, ROUTE, policy)?;
            let lowered = assert_parity(Case {
                previous,
                ..Case::new(name, &active, &request, authority, at)
            });
            if previous.is_some() && at == now {
                assert!(
                    previous_response_ids(&lowered)
                        .iter()
                        .all(|id| id.as_deref() == Some("fixture-response"))
                );
            }
        }
    }
    Ok(())
}

#[test]
fn projector_and_same_digest_fixtures_lower_identically_from_state() -> TestResult {
    let projector = projector_history_fixture()?;
    let lowered = assert_parity(Case {
        output: ResponsesReplayKind::new("responses.output_item", 1),
        ..Case::new(
            "projector history",
            &active_artifact(&projector.artifact)?,
            &projector.request,
            operation_authority(&projector.request, ROUTE, ResponsesStoragePolicy::Stateless)?,
            projector.now,
        )
    });
    let bodies = lowered.as_ref().expect("bridge");
    assert!(
        bodies
            .iter()
            .flatten()
            .any(|body| body.to_string().contains("opaque-ciphertext"))
    );

    let same = same_digest_fixture()?;
    let lowered = assert_parity(Case::new(
        "same digest groups",
        &active_artifact(&same.artifact_two)?,
        &same.next_request,
        operation_authority(&same.next_request, ROUTE, ResponsesStoragePolicy::Stateless)?,
        same.now,
    ));
    let first = lowered.expect("bridge").into_iter().next().expect("body")?;
    assert_eq!(first["input"][1]["id"], "reasoning-1");
    assert_eq!(first["input"][3]["id"], "reasoning-1");
    Ok(())
}

fn stored_state() -> Result<ResponsesState, Box<dyn std::error::Error>> {
    Ok(state_of(&stored_replay_fixture()?.stored))
}

fn with_bytes(kind: &str, version: u32, bytes: Vec<u8>) -> ProviderState {
    ProviderState::new(ProviderStateKind::new(kind).unwrap(), version, bytes).unwrap()
}

#[test]
fn responses_state_unknown_kind_version_or_bytes_decode_to_none() -> TestResult {
    let state = stored_state()?;
    let bytes = state.encode().ok_or("encode")?.bytes().to_vec();
    assert_eq!(
        ResponsesState::decode(&with_bytes(RESPONSES_STATE_KIND, 1, bytes.clone())),
        Some(state)
    );
    for unknown in [
        with_bytes(RESPONSES_STATE_KIND, 2, bytes.clone()),
        with_bytes("messages", 1, bytes.clone()),
        with_bytes(RESPONSES_STATE_KIND, 1, b"{\"not\":\"a state\"}".to_vec()),
        with_bytes(RESPONSES_STATE_KIND, 1, Vec::new()),
    ] {
        assert_eq!(ResponsesState::decode(&unknown), None);
    }
    Ok(())
}

#[test]
fn responses_state_inconsistent_facts_decode_to_none() -> TestResult {
    let state = stored_state()?;
    let value = serde_json::to_value(&state)?;
    let mutations = [
        (
            "stateless continuation",
            "/storage",
            Value::from("Stateless"),
        ),
        ("stored output without id", "/response_id", Value::Null),
        (
            "coverage before production",
            "/covered_items",
            Value::from(0),
        ),
        ("empty response id", "/response_id", Value::from("")),
        ("zero revision", "/target/revisions/1", Value::from(0)),
        (
            "prefix in a foreign domain",
            "/covered_prefix",
            value["target"]["stable_prefix"].clone(),
        ),
        (
            "duplicate replay kind",
            "/replay/opaque_output",
            value["replay"]["output"].clone(),
        ),
    ];
    for (name, pointer, replacement) in mutations {
        let mut value = value.clone();
        *value.pointer_mut(pointer).ok_or(name)? = replacement;
        let state = with_bytes(RESPONSES_STATE_KIND, 1, serde_json::to_vec(&value)?);
        assert_eq!(ResponsesState::decode(&state), None, "{name}");
    }
    Ok(())
}

#[test]
fn responses_state_holds_no_replay_payload_and_redacts_the_response_id() -> TestResult {
    let state = stored_state()?;
    let encoded = String::from_utf8(state.encode().ok_or("encode")?.bytes().to_vec())?;
    assert!(!encoded.contains("encrypted-1") && !encoded.contains("reasoning-1"));
    assert!(encoded.contains("response-1"));
    assert_eq!(state.response_id(), Some("response-1"));
    assert!(!format!("{state:?}").contains("response-1"));
    Ok(())
}
