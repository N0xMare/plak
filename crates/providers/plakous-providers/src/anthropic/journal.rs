use std::sync::Arc;

use plakous_model::{
    CancellationToken, ModelJournalLocator, ModelJournalRecovery, ModelProviderRequestId,
    PreparedCallRecord, ResolvedModelDescriptor, SystemClock, SystemIdGenerator,
};

use super::request::PreparedMessagesRequest;
use crate::families::messages::{MessagesStreamProjector, PreparedMessagesStreamBinding};
use crate::transport::{Client, StatusCode, relay::RelayBodyFrame};

macro_rules! messages_recovery {
    () => {
        fn recover_round(
            self: std::sync::Arc<Self>,
            prepared: plakous_model::PreparedCallRecord,
            locator: plakous_model::ModelJournalLocator,
            cancellation: plakous_model::CancellationToken,
        ) -> plakous_model::ModelJournalRecoveryOperation {
            Box::pin(async move {
                Box::pin($crate::anthropic::journal::recover(
                    &self.client,
                    self.resolved().descriptor(),
                    prepared,
                    locator,
                    cancellation,
                ))
                .await
            })
        }
    };
}
pub(super) use messages_recovery;

pub(super) fn decoder(client: &Client, prepared: &PreparedMessagesRequest) -> Option<String> {
    if !client.journals_relay() {
        return None;
    }
    prepared.stream_binding().journal_config().ok()
}

pub(super) fn bind_fence(
    context: plakous_model::ModelCallContext,
    decoder: Option<String>,
) -> plakous_model::ModelCallContext {
    if let Some((fence, decoder)) = context.dispatch_fence().zip(decoder) {
        let fence = fence.with_decoder(decoder);
        context.with_dispatch_fence(fence)
    } else {
        context
    }
}

pub(super) async fn recover(
    client: &Client,
    descriptor: &ResolvedModelDescriptor,
    prepared: PreparedCallRecord,
    locator: ModelJournalLocator,
    cancellation: CancellationToken,
) -> ModelJournalRecovery {
    let recover = async {
        let binding = PreparedMessagesStreamBinding::from_journal_config(
            &locator.decoder,
            &prepared.round_record(),
            descriptor,
        )?;
        let mut response = match client.recover_relay(&locator).await {
            Ok(response) => response,
            Err(evidence) => return Some(evidence),
        };
        if response.status() != StatusCode::OK
            || !response
                .headers()
                .get(http::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.split(';').next())
                .is_some_and(|media| media.trim().eq_ignore_ascii_case("text/event-stream"))
        {
            return None;
        }
        let mut decoder = MessagesStreamProjector::new(
            binding,
            Arc::new(SystemClock),
            Arc::new(SystemIdGenerator),
        )
        .ok()?;
        if let Some(id) = response
            .headers()
            .get("request-id")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| ModelProviderRequestId::new(value).ok())
        {
            decoder = decoder.with_provider_request_id(id);
        }
        while let Some(frame) = response.next_frame().await {
            if let RelayBodyFrame::Data(bytes) = frame.ok()? {
                decoder.push(&bytes).ok()?;
            }
        }
        decoder.finish_eof().ok()?;
        let (response, _, _) = decoder.into_terminal_projection().ok()?.into_parts();
        let usage = response.usage();
        Some(ModelJournalRecovery::Response(Box::new(response), usage))
    };
    tokio::select! {
        biased;
        () = cancellation.cancelled() => ModelJournalRecovery::Unknown,
        result = recover => result.unwrap_or(ModelJournalRecovery::Unknown),
    }
}
