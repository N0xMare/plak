use plakous_model::{
    CancellationToken, Digest, ModelDispatchFence, ModelErrorKind, ModelErrorPhase,
    ModelJournalLocator, ModelJournalRecovery, ModelRetryability, PreparedCallRecord,
    ResolvedModelDescriptor,
};

use super::{
    CanonicalIdSources, ResponsesAttemptTerminal, ResponsesCanonicalDialectData,
    grok_length_text_terminal, incomplete_terminal_failure, model_error,
    project_canonical_terminal, provider_terminal_error,
};
use crate::exchange::{
    attempt::{ObservationSnapshot, ProviderAcceptance, ReplaySafety, TerminalFacts},
    family::Client,
};
use crate::families::responses::{ResponsesAttemptDialectData, attempt::decode_journal};

// The model owns the client and ID source for the lifetime of recovery. The
// journal decoder must always use that same model's attempt and descriptor.
macro_rules! responses_recovery {
    ($model:ident, $client:expr, $ids:expr) => {
        fn recover_round(
            $model: std::sync::Arc<Self>,
            prepared: plakous_model::PreparedCallRecord,
            locator: plakous_model::ModelJournalLocator,
            cancellation: plakous_model::CancellationToken,
        ) -> plakous_model::ModelJournalRecoveryOperation {
            Box::pin(async move {
                Box::pin($crate::families::responses::recover_responses_round(
                    &$client,
                    &$model.attempt_data,
                    &$model.descriptor,
                    &$ids,
                    prepared,
                    locator,
                    cancellation,
                ))
                .await
            })
        }
    };
}
pub(crate) use responses_recovery;

// Existing direct-call journals store {"live":{},"seen":[]}. Keep the
// wire field, but reject any journal that would need a hosted continuation.
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct EmptyContinuation {
    live: EmptyMap,
    seen: [(); 0],
}

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyMap {}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::families::responses) struct Decoder {
    pub(super) descriptor: Digest,
    pub(super) canonical: ResponsesCanonicalDialectData,
    #[serde(rename = "hosted_programs")]
    pub(super) reserved: EmptyContinuation,
    pub(super) content_filter_retry: Option<bool>,
    pub(super) hosted_effects_possible: bool,
}

pub(in crate::families::responses) fn bind_decoder(
    fence: &ModelDispatchFence,
    decoder: &Decoder,
    execution: Digest,
    physical: Digest,
) -> ModelDispatchFence {
    fence.with_decoder(serde_json::to_string(&(execution, physical, decoder)).unwrap_or_default())
}

pub(crate) async fn recover_responses_round(
    client: &Client,
    data: &ResponsesAttemptDialectData,
    descriptor: &ResolvedModelDescriptor,
    ids: &CanonicalIdSources,
    prepared: PreparedCallRecord,
    locator: ModelJournalLocator,
    cancellation: CancellationToken,
) -> ModelJournalRecovery {
    let Ok((execution, physical, decoder)) =
        serde_json::from_str::<(Digest, Digest, Decoder)>(&locator.decoder)
    else {
        return ModelJournalRecovery::Unknown;
    };
    let projection = prepared.projection();
    let accepted = TerminalFacts::from_snapshot(ObservationSnapshot {
        physical_attempts: 1,
        provider_acceptance: ProviderAcceptance::Accepted,
        visible_output: false,
        replay_safety: if decoder.hosted_effects_possible {
            ReplaySafety::ServerEffect
        } else {
            ReplaySafety::CostOnly
        },
        hosted_effects_possible: decoder.hosted_effects_possible,
        logical_success: false,
    });
    if execution != data.execution()
        || descriptor.semantic_binding_digest().ok() != Some(decoder.descriptor)
        || descriptor.route() != projection.route()
        || descriptor.protocol() != projection.dialect()
    {
        return ModelJournalRecovery::Unknown;
    }
    let recover = async {
        let response = match client.recover_relay(&locator).await {
            Ok(response) => response,
            Err(result) => return result,
        };
        let Some(terminal) = decode_journal(
            response,
            data,
            physical,
            decoder.canonical.expected_model().as_str(),
            descriptor,
        )
        .await
        else {
            return ModelJournalRecovery::Unknown;
        };
        let terminal = match terminal {
            Ok(terminal) => terminal,
            Err(error) => return ModelJournalRecovery::Failure(Box::new(error), None),
        };
        let terminal = match terminal {
            ResponsesAttemptTerminal::Completed(terminal) => terminal,
            ResponsesAttemptTerminal::Incomplete(terminal)
                if decoder.canonical.policy().allows_grok_length_text()
                    && grok_length_text_terminal(&terminal) =>
            {
                terminal
            }
            ResponsesAttemptTerminal::Incomplete(terminal) => {
                let (mut kind, message) = incomplete_terminal_failure(&terminal);
                if decoder.content_filter_retry.is_some()
                    && terminal
                        .response()
                        .incomplete_details()
                        .and_then(|details| details.reason())
                        == Some("content_filter")
                {
                    kind = if decoder.content_filter_retry == Some(true) {
                        ModelErrorKind::ContentFilteredIncomplete
                    } else {
                        ModelErrorKind::Policy
                    };
                }
                return ModelJournalRecovery::Failure(
                    Box::new(model_error(
                        descriptor,
                        kind,
                        ModelErrorPhase::Terminal,
                        ModelRetryability::Permanent,
                        message,
                    )),
                    terminal.usage(),
                );
            }
            ResponsesAttemptTerminal::Failed(terminal) => {
                return ModelJournalRecovery::Failure(
                    Box::new(provider_terminal_error(
                        descriptor,
                        terminal.response().error(),
                        accepted,
                    )),
                    terminal.usage(),
                );
            }
            ResponsesAttemptTerminal::ProviderError(error) => {
                return ModelJournalRecovery::Failure(
                    Box::new(provider_terminal_error(descriptor, Some(&error), accepted)),
                    None,
                );
            }
        };
        let usage = terminal.usage();
        let Ok(canonical) =
            project_canonical_terminal(&terminal, &decoder.canonical, projection.plan(), None, ids)
        else {
            return ModelJournalRecovery::Unknown;
        };
        ModelJournalRecovery::Response(Box::new(canonical), usage)
    };
    tokio::select! {
        biased;
        () = cancellation.cancelled() => ModelJournalRecovery::Unknown,
        result = recover => result,
    }
}

#[test]
fn journal_accepts_only_the_direct_call_continuation() -> Result<(), serde_json::Error> {
    let direct = r#"{"live":{},"seen":[]}"#;
    let decoded: EmptyContinuation = serde_json::from_str(direct)?;
    assert_eq!(serde_json::to_string(&decoded)?, direct);
    for unsupported in [
        r#"{"live":{"p":{}},"seen":[]}"#,
        r#"{"live":{},"seen":["p"]}"#,
    ] {
        assert!(serde_json::from_str::<EmptyContinuation>(unsupported).is_err());
    }
    Ok(())
}
