use plakous_model::{
    CancellationToken, Digest, ModelDispatchFence, ModelJournalLocator, ModelJournalRecovery,
    PreparedCallRecord, ResolvedModelDescriptor,
};

use super::{
    CanonicalIdSources, ResponsesAttemptTerminal, ResponsesCanonicalDialectData,
    project_canonical_terminal,
};
use crate::exchange::{
    attempt::{ObservationSnapshot, ProviderAcceptance, ReplaySafety, TerminalFacts},
    family::Client,
};
use crate::families::responses::{ResponsesAttemptDialectData, attempt::decode_journal};

// The model owns the client and ID source for the lifetime of recovery. The
// journal decoder must always use that same model's attempt and descriptor.
#[cfg(all(
    feature = "gateway-client",
    any(
        feature = "openai-native-auth",
        all(feature = "xai-native-auth", not(target_arch = "wasm32"))
    )
))]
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
#[cfg(all(
    feature = "gateway-client",
    any(
        feature = "openai-native-auth",
        all(feature = "xai-native-auth", not(target_arch = "wasm32"))
    )
))]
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
        let usage = match &terminal {
            ResponsesAttemptTerminal::Completed(t)
            | ResponsesAttemptTerminal::Incomplete(t)
            | ResponsesAttemptTerminal::Failed(t) => t.usage(),
            ResponsesAttemptTerminal::ProviderError(_) => None,
        };
        let terminal = match super::terminal_projection(
            terminal,
            descriptor,
            &decoder.canonical,
            accepted,
            decoder.content_filter_retry,
            true,
        ) {
            Ok(projection) => projection,
            Err(error) => return ModelJournalRecovery::Failure(Box::new(error), usage),
        };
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
