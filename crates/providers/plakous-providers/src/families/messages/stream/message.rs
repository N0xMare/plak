//! Message start, delta and stop transitions of the stream projector.

use plakous_model::{
    Actor, BlockCompleted, ContentBlock, ConversationItem, EntryId, ModelEvent, ModelId,
    ModelProviderRequestId, ModelResponse, ModelResponseMetadata, OutputLocation, Provenance,
    ResponseStarted, UsageUpdate,
};

use super::{
    MessageStopEvent, MessagesStopReason, MessagesStreamError, MessagesStreamExtensions,
    MessagesStreamProjector, StreamState, invalid_response, map_finish, parse_event,
    parse_message_delta, parse_message_start, parse_stop_details, validate_stop_blocks,
};

impl MessagesStreamProjector {
    pub(super) fn message_start(
        &mut self,
        data: &str,
        output: &mut Vec<ModelEvent>,
    ) -> Result<(), MessagesStreamError> {
        if !matches!(self.state, StreamState::AwaitingStart) {
            return Err(self.fail("message_start was duplicated or out of order"));
        }
        let (event, cache_diagnosis) =
            parse_message_start(data, self.prepared.dialect.extensions())?;
        if event.message.kind != "message" || event.message.role != "assistant" {
            return Err(self.fail("message_start did not contain an assistant message"));
        }
        if !event.message.content.is_empty() {
            return Err(self.fail("streaming message_start unexpectedly contained content"));
        }
        if event.message.id.is_empty() {
            return Err(self.fail("message_start contained an empty message ID"));
        }
        if event.message.stop_reason.is_some()
            || event.message.stop_sequence.is_some()
            || event.message.stop_details.is_some()
        {
            return Err(self.fail("streaming message_start unexpectedly contained terminal state"));
        }
        if event.message.container.is_some() {
            return Err(self.fail("unexpected Messages container at message_start"));
        }
        let model = ModelId::new(event.message.model)
            .map_err(|error| invalid_response(format!("invalid reported model ID: {error}")))?;
        if self
            .prepared
            .expected_reported_model()
            .is_some_and(|expected| expected != &model)
        {
            return Err(invalid_response(
                "provider-reported Messages model did not match the prepared descriptor",
            ));
        }
        let item_id =
            EntryId::generate(self.clock.as_ref(), self.ids.as_ref()).map_err(|error| {
                invalid_response(format!("failed to generate assistant item ID: {error}"))
            })?;
        let provider_usage = event.message.usage.into_provider();
        let usage = provider_usage
            .into_canonical()
            .map_err(|message| self.invalid_accounting(message))?;
        if self.provider_request_id.is_none()
            && self.prepared.dialect.extensions() == MessagesStreamExtensions::OpenRouterV1
        {
            self.provider_request_id = Some(
                ModelProviderRequestId::new(event.message.id.clone()).map_err(|_| {
                    invalid_response(
                        "OpenRouter message_start ID was unsafe for request attribution",
                    )
                })?,
            );
        }
        let metadata =
            ModelResponseMetadata::new(Some(model.clone()), self.provider_request_id.clone());
        self.message_id = Some(event.message.id);
        self.reported_model = Some(model);
        self.item_id = Some(item_id);
        self.usage = Some(usage);
        self.provider_usage = Some(provider_usage);
        self.state = StreamState::Open;
        if let Some(diagnosis) = cache_diagnosis {
            output.push(ModelEvent::PromptCacheDiagnosis(diagnosis));
        }
        output.push(ModelEvent::ResponseStarted(
            ResponseStarted::new(self.message_id.clone(), self.prepared.plan_digest())
                .with_metadata(metadata),
        ));
        output.push(ModelEvent::Usage(UsageUpdate::new(usage)));
        Ok(())
    }
    pub(super) fn message_delta(
        &mut self,
        data: &str,
        output: &mut Vec<ModelEvent>,
    ) -> Result<(), MessagesStreamError> {
        self.require_open()?;
        if !self.open_blocks.is_empty() {
            return Err(self.fail("message_delta arrived before content block stop"));
        }
        if self.stop_reason.is_some() || self.stop_sequence.is_some() || self.stop_details.is_some()
        {
            return Err(self.fail("message_delta arrived after terminal message metadata"));
        }
        let event = parse_message_delta(data, self.prepared.dialect.extensions())?;
        if event.delta.container.is_some() {
            return Err(self.fail("unexpected Messages container at message_delta"));
        }
        if let Some(stop_reason) = event.delta.stop_reason {
            if self.stop_reason.is_some() {
                return Err(self.fail("message stop reason was supplied more than once"));
            }
            self.stop_reason = Some(MessagesStopReason::parse(&stop_reason)?);
        }
        match (self.stop_sequence.is_some(), event.delta.stop_sequence) {
            (true, Some(_)) => {
                return Err(self.fail("message stop sequence was supplied more than once"));
            }
            (false, Some(stop_sequence)) => self.stop_sequence = Some(stop_sequence),
            (_, None) => {}
        }
        if let Some(stop_details) = event.delta.stop_details {
            if self.stop_details.is_some() {
                return Err(self.fail("message stop details were supplied more than once"));
            }
            self.stop_details = Some(parse_stop_details(stop_details)?);
        }
        if self
            .stop_reason
            .is_some_and(|reason| !reason.revokes_client_input())
        {
            for (index, input) in std::mem::take(&mut self.closed_client_blocks) {
                let location = OutputLocation::new(0, index);
                let block = self.complete_tool_input(input, location, output)?;
                self.blocks.insert(index, block);
                output.push(ModelEvent::BlockCompleted(BlockCompleted::new(location)));
            }
        }
        self.apply_delta_usage(event.usage, output)
    }

    fn apply_delta_usage(
        &mut self,
        usage: super::MessageDeltaUsage,
        output: &mut Vec<ModelEvent>,
    ) -> Result<(), MessagesStreamError> {
        let previous = self
            .provider_usage
            .ok_or_else(|| self.fail("message usage was not initialized"))?;
        let provider_usage = previous
            .merge(usage.into_family())
            .map_err(|message| self.invalid_accounting(message))?;
        let usage = provider_usage
            .into_canonical()
            .map_err(|message| self.invalid_accounting(message))?;
        self.provider_usage = Some(provider_usage);
        self.usage = Some(usage);
        output.push(ModelEvent::Usage(UsageUpdate::new(usage)));
        Ok(())
    }

    fn ordered_blocks(&mut self) -> Result<Vec<ContentBlock>, MessagesStreamError> {
        if self
            .blocks
            .keys()
            .any(|index| *index >= self.next_output_index)
        {
            return Err(self.fail("Messages completed a content block outside the started range"));
        }
        Ok(self.blocks.values().cloned().collect())
    }

    pub(super) fn message_stop(
        &mut self,
        data: &str,
        output: &mut Vec<ModelEvent>,
    ) -> Result<(), MessagesStreamError> {
        self.require_open()?;
        parse_event::<MessageStopEvent>(data)?;
        if !self.open_blocks.is_empty() {
            return Err(self.fail("message_stop arrived with an open content block"));
        }
        let stop_reason = self
            .stop_reason
            .ok_or_else(|| self.fail("message_stop arrived without a terminal stop_reason"))?;
        if stop_reason == MessagesStopReason::ModelContextWindowExceeded {
            return Err(self.context_overflow_failure("Messages model_context_window_exceeded"));
        }
        // Refusal revokes the entire provisional response. An output limit
        // revokes it only when it closed client tool input, which may be cut
        // anywhere and so never becomes a call; the driver classifies the
        // empty Length as an output-limit failure.
        let revoked = stop_reason == MessagesStopReason::Refusal
            || (stop_reason.is_output_limit() && !self.closed_client_blocks.is_empty());
        if !revoked {
            self.complete_citations(output)?;
            self.retain_empty_skip_marker(output)?;
        }
        self.skipped_diagnostic(output);
        let blocks = self.ordered_blocks()?;
        validate_stop_blocks(stop_reason, &blocks)?;
        let (finish, stop_outcome) = map_finish(
            stop_reason,
            self.stop_sequence.clone(),
            self.stop_details.clone(),
        )?;
        let item_id = self.item_id()?;
        // A revoked response drops every provisional block, including tool
        // proposals and signed thinking. Nothing from it is eligible for replay.
        let items = if revoked || blocks.is_empty() {
            Vec::new()
        } else {
            vec![
                ConversationItem::new(item_id, Actor::Assistant, blocks, Provenance::ModelOutput)
                    .map_err(|error| invalid_response(error.to_string()))?,
            ]
        };
        let metadata = ModelResponseMetadata::new(
            self.reported_model.clone(),
            self.provider_request_id.clone(),
        );
        let response = ModelResponse::new(
            items,
            finish,
            self.usage,
            self.message_id.clone(),
            self.prepared.plan_digest(),
        )
        .with_metadata(metadata);
        self.stop_outcome = Some(stop_outcome);
        self.terminal_response = Some(response.clone());
        output.push(ModelEvent::ResponseCompleted(response));
        self.state = match self.prepared.dialect.extensions() {
            MessagesStreamExtensions::Strict | MessagesStreamExtensions::ClaudeOauthV1 => {
                StreamState::Stopped
            }
            MessagesStreamExtensions::OpenRouterV1 => StreamState::AwaitingGatewayDone,
        };
        Ok(())
    }
}
