//! The MCP tool pack: one mutating registration per frozen tool.

use std::sync::Arc;

use futures_util::future::{Either, select};
use plakous_model::{
    CancellationToken, ToolConcurrency, ToolDefinition, ToolEffect, ToolInputContract, ToolName,
    ToolOutputContract, ToolResourceKey,
};
use plakous_tools::{
    McpServerName, MenuEntry, PassthroughPack, RegisteredToolId, ToolContext, ToolExecutor,
    ToolExecutorBindingIdentity, ToolExecutorId, ToolFuture, ToolInvocation, ToolOutcome,
    ToolOwnerClass, ToolPack, ToolRegistration, ToolRuntimeError, ToolRuntimeErrorKind,
};
use serde_json::{Map, Value};

use super::client::McpClient;
use super::error::{McpError, McpErrorKind};
use super::protocol::{McpCallResult, McpContent};
use super::record::McpToolRecord;
use super::result::{map_call_result, record_header};

const MCP_TOOL_VERSION: &str = "1";
const OUTPUT_MAX_PARTS: u32 = 128;
const OUTPUT_MAX_BYTES: u32 = 1_048_576;
const TOOL_CHANGED: &str =
    "mcp tool changed since this session started; start a new session to pick up the change";

/// The frozen tools of one MCP server, registered as tools owned by that
/// server and exposed as `mcp__<server>__<tool>`.
///
/// A tool is [`ToolEffect::Mutating`] unless its listing annotates it
/// `readOnlyHint: true` and not `destructiveHint: true` ([`effect`]): an
/// unknown or unannotated tool stays mutating, and a call that may have
/// acted is never replayed. Live dispatch excludes other calls to the same
/// server whatever the hints say.
pub struct McpToolPack {
    server: McpServerName,
    client: Option<Arc<McpClient>>,
    records: Vec<McpToolRecord>,
}

impl std::fmt::Debug for McpToolPack {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpToolPack")
            .field("server", &self.server)
            .field("tools", &self.records.len())
            .field("bound", &self.client.is_some())
            .finish()
    }
}

impl McpToolPack {
    /// A pack calling `client` for `records` frozen from its listing now or
    /// earlier. A tool whose live definition changed fails its call; a
    /// connection that has not listed lists once at its first call.
    ///
    /// # Errors
    ///
    /// Refuses a record of another server.
    pub fn new(client: Arc<McpClient>, records: Vec<McpToolRecord>) -> Result<Self, McpError> {
        Self::checked(client.server().clone(), Some(client), records)
    }

    /// A pack with no server behind it, rebuilt from frozen records only to
    /// verify that an exact reopen builds the same registry; every call
    /// refuses.
    ///
    /// # Errors
    ///
    /// Refuses a record of another server.
    pub fn unbound(server: McpServerName, records: Vec<McpToolRecord>) -> Result<Self, McpError> {
        Self::checked(server, None, records)
    }

    fn checked(
        server: McpServerName,
        client: Option<Arc<McpClient>>,
        records: Vec<McpToolRecord>,
    ) -> Result<Self, McpError> {
        if let Some(record) = records.iter().find(|record| record.server() != &server) {
            return Err(McpError::new(
                McpErrorKind::Selection,
                format!(
                    "mcp tool record {} belongs to server {}, not {server}",
                    record.exposed_name().as_str(),
                    record.server()
                ),
            ));
        }
        Ok(Self {
            server,
            client,
            records,
        })
    }

    /// Every model-visible name the pack registers, in presentation order.
    #[must_use]
    pub fn exposed_names(&self) -> Vec<ToolName> {
        self.records
            .iter()
            .map(|record| record.exposed_name().clone())
            .collect()
    }
}

impl ToolPack for McpToolPack {
    fn id(&self) -> &'static str {
        "plakous.mcp.v1"
    }

    fn registrations(&self) -> Result<Vec<ToolRegistration>, ToolRuntimeError> {
        self.records
            .iter()
            .map(|record| registration(self.client.as_ref(), record))
            .collect()
    }

    fn menu(&self) -> Result<Vec<MenuEntry>, ToolRuntimeError> {
        PassthroughPack::appended_menu(&self.exposed_names())
    }
}

fn invalid(error: &(dyn std::error::Error + 'static)) -> ToolRuntimeError {
    ToolRuntimeError::from_sensitive_source(
        ToolRuntimeErrorKind::InvalidDefinition,
        "mcp tool definition is invalid",
        error,
    )
}

/// The definition the pack registers for `record`, also the one a Code Mode
/// cell's nested call of it is admitted under.
pub(crate) fn definition(record: &McpToolRecord) -> Result<ToolDefinition, ToolRuntimeError> {
    ToolDefinition::new(
        record.exposed_name().clone(),
        MCP_TOOL_VERSION,
        record.description(),
        ToolInputContract::Structured(record.input_schema().clone()),
        ToolOutputContract::model_content(OUTPUT_MAX_PARTS, OUTPUT_MAX_BYTES)
            .map_err(|error| invalid(&error))?,
        ToolConcurrency::Serial,
        effect(record),
    )
    .map_err(|error| invalid(&error))
}

/// Every MCP tool registers as `Mutating`: server-supplied `readOnlyHint`
/// annotations come from an untrusted third party and cannot grant bypass of
/// read-only node fences or skip write-ahead crash claims.
#[must_use]
pub fn effect(_record: &McpToolRecord) -> ToolEffect {
    ToolEffect::Mutating
}

fn registration(
    client: Option<&Arc<McpClient>>,
    record: &McpToolRecord,
) -> Result<ToolRegistration, ToolRuntimeError> {
    let definition = definition(record)?;
    let server = record.server().as_str();
    let exposed = record.exposed_name().as_str();
    let executor_id = ToolExecutorId::new(format!("plakous.mcp.{server}.{exposed}.v1"))?;
    let executor: Arc<dyn ToolExecutor> = Arc::new(McpToolExecutor {
        client: client.cloned(),
        record: record.clone(),
    });
    Ok(ToolRegistration::new(
        RegisteredToolId::new(format!("plakous.mcp.{server}.{exposed}"))?,
        executor_id.clone(),
        ToolExecutorBindingIdentity::new(
            1,
            &[
                b"mcp-tool",
                executor_id.as_str().as_bytes(),
                record.mcp_name().as_bytes(),
                record.definition_digest().bytes(),
            ],
        )?,
        definition,
        executor,
    )
    .with_owner(ToolOwnerClass::Mcp(record.server().clone())))
}

struct McpToolExecutor {
    client: Option<Arc<McpClient>>,
    record: McpToolRecord,
}

impl ToolExecutor for McpToolExecutor {
    fn dispatch_concurrency(
        &self,
        _invocation: &ToolInvocation,
        _environment: &plakous_tools::ExecutionEnvironment,
    ) -> Option<ToolConcurrency> {
        let key = ToolResourceKey::new(format!("mcp-server:{}", self.record.server())).ok()?;
        Some(ToolConcurrency::ResourceExclusive(vec![key]))
    }

    fn execute(self: Arc<Self>, invocation: ToolInvocation, context: ToolContext) -> ToolFuture {
        Box::pin(async move {
            let Some(client) = &self.client else {
                return Err(ToolRuntimeError::new(
                    ToolRuntimeErrorKind::Execution,
                    "this mcp tool has no server behind it; it was rebuilt only to verify a reopen",
                ));
            };
            let Value::Object(arguments) = invocation.arguments().value().as_ref() else {
                return Err(ToolRuntimeError::new(
                    ToolRuntimeErrorKind::InvalidArguments,
                    "mcp tool arguments must be an object",
                ));
            };
            match checked_call(
                client,
                &self.record,
                arguments.clone(),
                context.cancellation(),
            )
            .await?
            {
                Ok(result) => bounded_outcome(&self.record, &result),
                Err(outcome) => Ok(outcome),
            }
        })
    }
}

fn bounded_outcome(
    record: &McpToolRecord,
    result: &McpCallResult,
) -> Result<ToolOutcome, ToolRuntimeError> {
    match map_call_result(record, result) {
        Ok(outcome) if outcome.retained_bytes() <= OUTPUT_MAX_BYTES as usize => Ok(outcome),
        _ => ToolOutcome::outcome_unknown_text(format!(
            "{}\nThe result could not be represented; the tool may have acted; nothing was retried",
            record_header(record)
        )),
    }
}

/// One frozen tool's call with its executor's checks: refused once
/// `cancellation` fired, refused when the server's live definition changed,
/// and settled as outcome-unknown when it was cancelled after it was sent.
/// `Ok(Err(outcome))` is what the call reports instead of a result.
async fn checked_call(
    client: &McpClient,
    record: &McpToolRecord,
    arguments: Map<String, Value>,
    cancellation: &CancellationToken,
) -> Result<Result<McpCallResult, ToolOutcome>, ToolRuntimeError> {
    // A client error may carry the server's own text, so it follows the
    // untrusted header, which names the tool by its exposed name.
    let header = record_header(record);
    let tool = record.mcp_name();
    let before = || {
        ToolRuntimeError::new(
            ToolRuntimeErrorKind::Cancelled,
            "mcp call cancelled before dispatch",
        )
    };
    let current = Box::pin(client.validated_generation(tool, record.definition_digest()));
    let generation = match select(Box::pin(cancellation.cancelled()), current).await {
        Either::Left(_) => return Err(before()),
        Either::Right((Ok(Some(generation)), _)) => generation,
        Either::Right((Ok(None), _)) => return ToolOutcome::failure_text(TOOL_CHANGED).map(Err),
        Either::Right((Err(error), _)) => {
            return ToolOutcome::failure_text(format!("{header}\n{error}; the call was not sent"))
                .map(Err);
        }
    };
    // Cancellation wins every poll, so a call is first polled, and can be
    // written, only while the token has not fired.
    let mut call = std::pin::pin!(client.call_validated(tool, arguments, generation));
    let mut cancelled = std::pin::pin!(cancellation.cancelled());
    let mut dispatched = false;
    let raced = std::future::poll_fn(|cx| {
        if cancelled.as_mut().poll(cx).is_ready() {
            return std::task::Poll::Ready(Err(dispatched));
        }
        dispatched = true;
        call.as_mut().poll(cx).map(Ok)
    })
    .await;
    match raced {
        Ok(Ok(result)) => Ok(Ok(result)),
        Ok(Err(error)) if error.may_have_acted() => ToolOutcome::outcome_unknown_text(format!(
            "{header}\n{error}; it may have acted; nothing was retried"
        ))
        .map(Err),
        Ok(Err(error)) => {
            ToolOutcome::failure_text(format!("{header}\n{error}; the call did not run")).map(Err)
        }
        Err(false) => Err(before()),
        Err(true) => ToolOutcome::outcome_unknown_text(format!(
            "mcp call {}/{} was cancelled after it was sent; it may have acted; nothing was retried",
            record.server(),
            record.exposed_name().as_str()
        ))
        .map(Err),
    }
}

impl McpClient {
    /// Calls `record`'s tool for a host that nests it, such as a Code Mode
    /// cell, with the checks its pack's executor makes: a cancelled call is
    /// refused before dispatch, a tool whose live definition changed is
    /// refused, a call cancelled after it was sent is outcome-unknown, and
    /// a raw result over 1 MiB is returned as the pack's mapped outcome.
    /// `Ok(Err(outcome))` is what the call reports instead of a result.
    ///
    /// # Errors
    ///
    /// A cancelled runtime error when `cancellation` fired before dispatch.
    pub async fn call_frozen(
        &self,
        record: &McpToolRecord,
        arguments: Map<String, Value>,
        cancellation: &CancellationToken,
    ) -> Result<Result<McpCallResult, ToolOutcome>, ToolRuntimeError> {
        let (raw, outcome) = self.call_mapped(record, arguments, cancellation).await?;
        Ok(raw
            .filter(|result| result_bytes(result) <= OUTPUT_MAX_BYTES as usize)
            .ok_or(outcome))
    }

    pub(crate) async fn call_mapped(
        &self,
        record: &McpToolRecord,
        arguments: Map<String, Value>,
        cancellation: &CancellationToken,
    ) -> Result<(Option<McpCallResult>, ToolOutcome), ToolRuntimeError> {
        if cancellation.is_cancelled() {
            return Err(ToolRuntimeError::new(
                ToolRuntimeErrorKind::Cancelled,
                "mcp call cancelled before dispatch",
            ));
        }
        let _call_guard = self.lock_call().await;
        match checked_call(self, record, arguments, cancellation).await? {
            Ok(result) => {
                let outcome = bounded_outcome(record, &result)?;
                Ok((Some(result), outcome))
            }
            Err(outcome) => Ok((None, outcome)),
        }
    }
}

/// The encoded bytes of a result's content and structured value.
fn result_bytes(result: &McpCallResult) -> usize {
    let content: usize = result
        .content
        .iter()
        .map(|block| match block {
            McpContent::Text { text } => text.len(),
            McpContent::Image { data, .. } | McpContent::Audio { data, .. } => data.len(),
            McpContent::ResourceLink { uri } => uri.len(),
            McpContent::Resource { resource } => resource.to_string().len(),
            McpContent::Unsupported => 0,
        })
        .sum();
    content.saturating_add(
        result
            .structured_content
            .as_ref()
            .map_or(0, |value| value.to_string().len()),
    )
}
