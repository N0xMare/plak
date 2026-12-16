//! Authoritative terminal projection rebuilt from the complete typed aggregate.

use super::{
    Actor, CanonicalIdSources, CitationBlock, CitationRange, CitationSource, CitationTarget,
    CitationUnit, CompactionBlock, ContentBlock, ConversationItem, Digest, ModelId, ModelResponse,
    ModelResponseMetadata, OpaqueBlock, OpaqueFallback, ProjectorLimits, Provenance,
    ReasoningBlock, ReasoningVisibility, RefusalBlock, ResponsesAnnotation,
    ResponsesCanonicalDialectData, ResponsesCanonicalPolicy, ResponsesCanonicalProjectError,
    ResponsesCanonicalTool, ResponsesCanonicalToolKind, ResponsesContentPart, ResponsesOutputItem,
    ResponsesReasoningContentPart, ResponsesReasoningSummaryPart, ResponsesResponseStatus,
    ResponsesTerminalProjection, TextBlock, TextPhase, ToolCallBlock, ToolCallState,
    ToolCorrelation, ToolExecutionOwner, ToolName, Value,
};

pub(in crate::families::responses) fn project_canonical_terminal(
    terminal: &ResponsesTerminalProjection,
    data: &ResponsesCanonicalDialectData,
    plan_digest: Digest,
    request: Option<&plakous_model::ModelRequest>,
    ids: &CanonicalIdSources,
) -> Result<ModelResponse, ResponsesCanonicalProjectError> {
    let response = terminal.response();
    if data.model_binding == crate::families::responses::ResponseModelBinding::ExactRequest
        && response.model() != data.expected_model.as_str()
    {
        return Err(ResponsesCanonicalProjectError::InvalidTerminal(
            "terminal model differs from admitted model",
        ));
    }
    if let Some(provider) = data.router_provider.as_deref() {
        validate_router_metadata(response.native(), data.expected_model.as_str(), provider)?;
    }
    if !matches!(
        response.status(),
        ResponsesResponseStatus::Completed | ResponsesResponseStatus::Incomplete
    ) {
        return Err(ResponsesCanonicalProjectError::InvalidTerminal(
            "terminal status is not canonical success",
        ));
    }
    let finish =
        terminal
            .finish()
            .cloned()
            .ok_or(ResponsesCanonicalProjectError::InvalidTerminal(
                "successful terminal omitted finish facts",
            ))?;
    let artifact =
        terminal
            .artifact_candidate()
            .ok_or(ResponsesCanonicalProjectError::InvalidTerminal(
                "successful terminal omitted exact replay candidates",
            ))?;
    if response.output().len() != artifact.replay().len()
        || artifact.output_count()
            != u32::try_from(response.output().len())
                .map_err(|_| ResponsesCanonicalProjectError::ResourceLimit("output items"))?
    {
        return Err(ResponsesCanonicalProjectError::InvalidTerminal(
            "terminal output and replay counts differ",
        ));
    }
    if response.output().len() > data.limits.max_items {
        return Err(ResponsesCanonicalProjectError::ResourceLimit(
            "output items",
        ));
    }
    let mut budget = TerminalBudget::new(data.limits);
    let mut output = Vec::with_capacity(response.output().len());
    for (output_index, (item, replay)) in
        response.output().iter().zip(artifact.replay()).enumerate()
    {
        validate_terminal_item_status(response.status(), item)?;
        let entry_id = ids.entry_id()?;
        let mut blocks =
            terminal_item_blocks(item, output_index, entry_id, data, ids, &mut budget)?;
        budget.add_block(replay.envelope().payload().get().len())?;
        let blank_message = match item {
            ResponsesOutputItem::Message { content, .. } => content.iter().all(|part| match part {
                ResponsesContentPart::OutputText { text, annotations } => {
                    text.is_empty() && annotations.is_empty()
                }
                ResponsesContentPart::Refusal { refusal } => refusal.is_empty(),
                ResponsesContentPart::Opaque { .. } => false,
            }),
            _ => false,
        };
        let fallback = if matches!(item, ResponsesOutputItem::Reasoning { .. }) || blank_message {
            // Encrypted/native reasoning is valuable only to the producing
            // Responses target. Its visible summary, when present, is already
            // canonical; a foreign model must never be forced to replay or
            // understand the hidden native item. Blank known placeholders can
            // also be omitted; retained unknown parts are never blank.
            OpaqueFallback::Omit
        } else {
            OpaqueFallback::CompatibleReplay
        };
        blocks.push(ContentBlock::Opaque(OpaqueBlock::new(
            replay.envelope().clone(),
            fallback,
        )?));
        let canonical =
            ConversationItem::new(entry_id, Actor::Assistant, blocks, Provenance::ModelOutput)?;
        // Journal recovery only reconstructs an observation. Live admission
        // additionally binds each call and its replay to the producing plan.
        if let Some(request) = request {
            super::super::replay::validate_pair(output_index, item, replay, &canonical, request)
                .map_err(|_| {
                    ResponsesCanonicalProjectError::InvalidTerminal(
                        "Responses raw output disagreed with canonical semantics",
                    )
                })?;
        }
        output.push(canonical);
    }
    let reported_model = ModelId::new(response.model())?;
    let metadata = ModelResponseMetadata::new(
        Some(reported_model),
        terminal.provider_request().canonical_provider_request_id(),
    );
    let response = ModelResponse::new(
        output,
        finish,
        terminal.usage(),
        Some(response.id().to_owned()),
        plan_digest,
    )
    .with_metadata(metadata);
    Ok(response)
}

pub(super) fn validate_router_metadata(
    native: &Value,
    model: &str,
    provider: &str,
) -> Result<(), ResponsesCanonicalProjectError> {
    let invalid = || ResponsesCanonicalProjectError::InvalidTerminal("router metadata mismatch");
    let metadata = native
        .as_object()
        .and_then(|object| object.get("openrouter_metadata"))
        .and_then(Value::as_object)
        .ok_or_else(invalid)?;
    if metadata.get("requested").and_then(Value::as_str) != Some(model)
        || metadata.get("strategy").and_then(Value::as_str) != Some("direct")
        || metadata.get("attempt").and_then(Value::as_u64) != Some(1)
        || metadata.get("is_byok").and_then(Value::as_bool) != Some(false)
    {
        return Err(invalid());
    }
    let endpoints = metadata
        .get("endpoints")
        .and_then(Value::as_object)
        .ok_or_else(invalid)?;
    let available = endpoints
        .get("available")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    let [selected] = available.as_slice() else {
        return Err(invalid());
    };
    let selected = selected.as_object().ok_or_else(invalid)?;
    if endpoints.get("total").and_then(Value::as_u64) != Some(1)
        || selected.get("provider").and_then(Value::as_str) != Some(provider)
        || selected.get("model").and_then(Value::as_str) != Some(model)
        || selected.get("selected").and_then(Value::as_bool) != Some(true)
    {
        return Err(invalid());
    }
    if let Some(attempts) = metadata.get("attempts").filter(|value| !value.is_null()) {
        let attempts = attempts.as_array().ok_or_else(invalid)?;
        let [successful] = attempts.as_slice() else {
            return Err(invalid());
        };
        let successful = successful.as_object().ok_or_else(invalid)?;
        if successful.get("provider").and_then(Value::as_str) != Some(provider)
            || successful.get("model").and_then(Value::as_str) != Some(model)
            || successful.get("status").and_then(Value::as_u64) != Some(200)
        {
            return Err(invalid());
        }
    }
    if metadata
        .get("pipeline")
        .filter(|value| !value.is_null())
        .is_some_and(|value| !value.as_array().is_some_and(Vec::is_empty))
        || metadata
            .get("params")
            .filter(|value| !value.is_null())
            .is_some_and(|value| !value.as_object().is_some_and(serde_json::Map::is_empty))
    {
        return Err(invalid());
    }
    Ok(())
}

fn terminal_item_blocks(
    item: &ResponsesOutputItem,
    output_index: usize,
    entry_id: plakous_model::EntryId,
    data: &ResponsesCanonicalDialectData,
    ids: &CanonicalIdSources,
    budget: &mut TerminalBudget,
) -> Result<Vec<ContentBlock>, ResponsesCanonicalProjectError> {
    let mut blocks = Vec::new();
    match item {
        ResponsesOutputItem::Message {
            id,
            role,
            content,
            native,
            ..
        } => {
            if role != "assistant" {
                return Err(ResponsesCanonicalProjectError::InvalidTerminal(
                    "message output role is not assistant",
                ));
            }
            let phase = message_phase(native)?;
            for (content_index, part) in content.iter().enumerate() {
                match part {
                    ResponsesContentPart::OutputText { text, annotations } => {
                        if text.is_empty() && annotations.is_empty() {
                            continue;
                        }
                        budget.add_block(text.len())?;
                        let target_block = u32::try_from(blocks.len()).map_err(|_| {
                            ResponsesCanonicalProjectError::ResourceLimit("message blocks")
                        })?;
                        blocks.push(ContentBlock::Text(TextBlock::new(
                            text.clone(),
                            Some(phase),
                        )?));
                        for (annotation_index, annotation) in annotations.iter().enumerate() {
                            match annotation {
                                ResponsesAnnotation::UrlCitation {
                                    start_index,
                                    end_index,
                                    url,
                                    title,
                                    ..
                                } => {
                                    require_terminal_policy(
                                        data,
                                        ResponsesCanonicalPolicy::CITATIONS,
                                        "citations",
                                    )?;
                                    let scalar_len =
                                        u64::try_from(text.chars().count()).map_err(|_| {
                                            ResponsesCanonicalProjectError::ResourceLimit(
                                                "citation text offsets",
                                            )
                                        })?;
                                    if *end_index > scalar_len {
                                        return Err(
                                            ResponsesCanonicalProjectError::InvalidTerminal(
                                                "citation range exceeds output text",
                                            ),
                                        );
                                    }
                                    budget.add_block(url.len().saturating_add(title.len()))?;
                                    let provider_id = id.as_deref().unwrap_or("output");
                                    let annotation_id = format!(
                                        "{provider_id}:{output_index}:{content_index}:{annotation_index}"
                                    );
                                    let source = CitationSource::new(
                                        url,
                                        annotation_id,
                                        Some(url.clone()),
                                        Some(title.clone()),
                                    )?;
                                    let range = CitationRange::new(
                                        *start_index,
                                        *end_index,
                                        CitationUnit::UnicodeScalar,
                                    )?;
                                    blocks.push(ContentBlock::Citation(CitationBlock::new(
                                        CitationTarget::new(entry_id, target_block),
                                        source,
                                        Some(range),
                                    )));
                                }
                                ResponsesAnnotation::Opaque { .. } => {
                                    require_terminal_policy(
                                        data,
                                        ResponsesCanonicalPolicy::RETAIN_UNKNOWN,
                                        "opaque annotation",
                                    )?;
                                }
                            }
                        }
                    }
                    ResponsesContentPart::Refusal { refusal } => {
                        if refusal.is_empty() {
                            continue;
                        }
                        budget.add_block(refusal.len())?;
                        blocks.push(ContentBlock::Refusal(RefusalBlock::new(refusal.clone())?));
                    }
                    ResponsesContentPart::Opaque { .. } => require_terminal_policy(
                        data,
                        ResponsesCanonicalPolicy::RETAIN_UNKNOWN,
                        "opaque message content",
                    )?,
                }
            }
        }
        ResponsesOutputItem::Reasoning {
            summary, content, ..
        } => {
            for part in summary {
                match part {
                    ResponsesReasoningSummaryPart::SummaryText(text) => {
                        if text.is_empty() {
                            continue;
                        }
                        budget.add_block(text.len())?;
                        blocks.push(ContentBlock::Reasoning(ReasoningBlock::new(
                            ReasoningVisibility::Summary,
                            Some(text.clone()),
                            None,
                        )?));
                    }
                    ResponsesReasoningSummaryPart::Opaque { .. } => require_terminal_policy(
                        data,
                        ResponsesCanonicalPolicy::RETAIN_UNKNOWN,
                        "opaque reasoning summary",
                    )?,
                }
            }
            for part in content {
                let ResponsesReasoningContentPart::ReasoningText(text) = part;
                if text.is_empty() {
                    continue;
                }
                budget.add_block(text.len())?;
                blocks.push(ContentBlock::Reasoning(ReasoningBlock::new(
                    ReasoningVisibility::Visible,
                    Some(text.clone()),
                    None,
                )?));
            }
        }
        ResponsesOutputItem::FunctionCall {
            call_id,
            name,
            arguments,
            native,
            ..
        } => blocks.push(terminal_tool_block(
            call_id,
            name,
            arguments,
            native,
            ResponsesCanonicalToolKind::Function,
            data,
            ids,
            budget,
        )?),
        ResponsesOutputItem::CustomToolCall {
            call_id,
            name,
            input,
            native,
            ..
        } => {
            require_terminal_policy(data, ResponsesCanonicalPolicy::CUSTOM_TOOLS, "custom tools")?;
            blocks.push(terminal_tool_block(
                call_id,
                name,
                input,
                native,
                ResponsesCanonicalToolKind::Custom,
                data,
                ids,
                budget,
            )?);
        }
        ResponsesOutputItem::Opaque { kind, .. } => {
            validate_opaque_kind(kind)?;
            require_terminal_policy(
                data,
                ResponsesCanonicalPolicy::RETAIN_UNKNOWN,
                "unknown output",
            )?;
        }
        ResponsesOutputItem::Compaction {
            encrypted_content,
            native,
            ..
        } => {
            require_terminal_policy(
                data,
                ResponsesCanonicalPolicy::NATIVE_COMPACTION,
                "Responses native compaction is not qualified",
            )?;
            let native = native.to_string();
            budget.add_block(encrypted_content.len().saturating_add(native.len()))?;
            blocks.push(ContentBlock::Compaction(
                CompactionBlock::new(encrypted_content.clone())?
                    .with_native_item(native)
                    .with_native_binding(data.native_compaction_binding.clone().ok_or(
                        ResponsesCanonicalProjectError::InvalidConfiguration(
                            "native compaction producing binding",
                        ),
                    )?),
            ));
        }
    }
    Ok(blocks)
}

fn terminal_tool_block(
    remote_call_id: &str,
    name: &str,
    arguments: &str,
    native: &Value,
    expected_kind: ResponsesCanonicalToolKind,
    data: &ResponsesCanonicalDialectData,
    ids: &CanonicalIdSources,
    budget: &mut TerminalBudget,
) -> Result<ContentBlock, ResponsesCanonicalProjectError> {
    let name = ToolName::new(name.to_owned())?;
    let owner = data.tool_owner(native, &name, expected_kind)?;
    let canonical_arguments = match expected_kind {
        ResponsesCanonicalToolKind::Function => {
            let value = crate::families::responses::response::parse_unique_json_value(arguments)
                .map_err(|_| {
                    ResponsesCanonicalProjectError::InvalidTerminal(
                        "function call arguments are not strict JSON",
                    )
                })?;
            if !value.is_object() {
                return Err(ResponsesCanonicalProjectError::InvalidTerminal(
                    "function call arguments are not a JSON object",
                ));
            }
            arguments.to_owned()
        }
        ResponsesCanonicalToolKind::Custom => serde_json::to_string(arguments)?,
    };
    budget.add_block(canonical_arguments.len())?;
    let correlation = ToolCorrelation::new(
        Some(remote_call_id.to_owned()),
        None,
        plakous_model::ToolCallerLineage::Direct,
    )?;
    let canonical_name = data
        .tools
        .get(&name)
        .and_then(ResponsesCanonicalTool::canonical_name)
        .cloned();
    let call = ToolCallBlock::new(
        ids.call_id()?,
        name,
        owner,
        ToolCallState::Requested,
        correlation,
        canonical_arguments,
    )?;
    Ok(ContentBlock::ToolCall(match canonical_name {
        Some(canonical_name) => call.with_canonical_name(canonical_name),
        None => call,
    }))
}

impl ResponsesCanonicalDialectData {
    pub(super) fn tool_owner(
        &self,
        native: &Value,
        name: &ToolName,
        expected_kind: ResponsesCanonicalToolKind,
    ) -> Result<ToolExecutionOwner, ResponsesCanonicalProjectError> {
        let namespaced = native
            .get("namespace")
            .is_some_and(|value| !value.is_null());
        if !crate::families::responses::response::direct_call(native)
            || (namespaced
                && !self
                    .policy
                    .has(ResponsesCanonicalPolicy::CODEX_LITE_NAMESPACE))
        {
            return Err(ResponsesCanonicalProjectError::Unsupported(
                "provider-hosted or namespaced tool call",
            ));
        }
        match self.tools.get(name) {
            Some(tool) if tool.kind != expected_kind => {
                Err(ResponsesCanonicalProjectError::InvalidTerminal(
                    "tool call kind differs from advertised schema",
                ))
            }
            Some(tool) => Ok(tool.owner.canonical()),
            None if namespaced => Err(ResponsesCanonicalProjectError::InvalidTerminal(
                "namespaced Codex tool was not advertised",
            )),
            None => Ok(ToolExecutionOwner::Local),
        }
    }
}

pub(super) fn validate_terminal_item_status(
    terminal: &ResponsesResponseStatus,
    item: &ResponsesOutputItem,
) -> Result<(), ResponsesCanonicalProjectError> {
    let status = crate::families::responses::output_item_status(item);
    let completed = matches!(status, None | Some("completed" | "done"));
    let incomplete = status == Some("incomplete");
    if matches!(terminal, ResponsesResponseStatus::Completed) && !completed {
        return Err(ResponsesCanonicalProjectError::InvalidTerminal(
            "completed response contains a non-complete item",
        ));
    }
    if matches!(
        item,
        ResponsesOutputItem::FunctionCall { .. } | ResponsesOutputItem::CustomToolCall { .. }
    ) && !completed
    {
        return Err(ResponsesCanonicalProjectError::InvalidTerminal(
            "incomplete output cannot authorize a tool call",
        ));
    }
    if matches!(terminal, ResponsesResponseStatus::Incomplete) && !(completed || incomplete) {
        return Err(ResponsesCanonicalProjectError::InvalidTerminal(
            "incomplete response contains an invalid item status",
        ));
    }
    Ok(())
}

pub(super) fn message_phase(native: &Value) -> Result<TextPhase, ResponsesCanonicalProjectError> {
    match native.get("phase").and_then(Value::as_str) {
        None | Some("final" | "final_answer") => Ok(TextPhase::Final),
        Some("commentary") => Ok(TextPhase::Commentary),
        Some(_) => Err(ResponsesCanonicalProjectError::Unsupported("message phase")),
    }
}

pub(super) fn validate_opaque_kind(kind: &str) -> Result<(), ResponsesCanonicalProjectError> {
    if matches!(
        kind,
        "program"
            | "program_output"
            | "computer_call"
            | "web_search_call"
            | "x_search_call"
            | "file_search_call"
            | "approval_request"
            | "compaction"
    ) || kind.starts_with("function_call")
        || kind.starts_with("custom_tool_call")
        || kind.starts_with("message")
    {
        Err(ResponsesCanonicalProjectError::Unsupported(
            "declared output-item subvariant",
        ))
    } else {
        Ok(())
    }
}

pub(super) fn require_terminal_policy(
    data: &ResponsesCanonicalDialectData,
    capability: u8,
    surface: &'static str,
) -> Result<(), ResponsesCanonicalProjectError> {
    if data.policy.has(capability) {
        Ok(())
    } else {
        Err(ResponsesCanonicalProjectError::Unsupported(surface))
    }
}

pub(super) struct TerminalBudget {
    limits: ProjectorLimits,
    blocks: usize,
    bytes: usize,
}

impl TerminalBudget {
    const fn new(limits: ProjectorLimits) -> Self {
        Self {
            limits,
            blocks: 0,
            bytes: 0,
        }
    }

    fn add_block(&mut self, bytes: usize) -> Result<(), ResponsesCanonicalProjectError> {
        self.blocks =
            self.blocks
                .checked_add(1)
                .ok_or(ResponsesCanonicalProjectError::ResourceLimit(
                    "canonical blocks",
                ))?;
        self.bytes =
            self.bytes
                .checked_add(bytes)
                .ok_or(ResponsesCanonicalProjectError::ResourceLimit(
                    "canonical bytes",
                ))?;
        if self.blocks > self.limits.max_blocks {
            return Err(ResponsesCanonicalProjectError::ResourceLimit(
                "canonical blocks",
            ));
        }
        if self.bytes > self.limits.max_accumulated_bytes {
            return Err(ResponsesCanonicalProjectError::ResourceLimit(
                "canonical bytes",
            ));
        }
        Ok(())
    }
}
