//! Durable product-owned `ProductAgentTree`.
//!
//! Each node is a clean identity over a distinct public-facade Plakous session.
//! This module owns topology, grants, workspaces, candidates, mail, and the
//! per-attempt contract. It does not run a second inference loop.

mod bootstrap;
mod candidates;
pub(crate) mod hosted;
pub mod intents;
mod records;
pub mod refresh;
mod stages;
mod workspaces;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use plakous::model::PortableToolSchemaV2;
use serde::{Deserialize, Serialize};

use crate::orchestration::epoch::OrchestrationSnapshot;
use crate::orchestration::protocol::{
    AttemptId, AttemptStatus, CandidateId, DEFAULT_DIRECT_CHILDREN, DEFAULT_GRANT_DEPTH,
    DEFAULT_TREE_NODES, MAX_DESCRIPTION_PROMPT_SCHEMA_BYTES, MessagePriority, MessagePurpose,
    NodeStatus, SpawnAgentRequest, SpawnWorkspace, TemplateName, Tier, TopologyErrorCode,
    TopologyGrant, WorkspaceMode, WorkspaceStatus, WriterMode,
};

pub use crate::orchestration::protocol::{TopologyError, TreeAdmissionState};

const ID_PATTERN_MAX: usize = 64;

impl AbandonedChildTurn {
    /// The one line a caller's face shows for this node.
    ///
    /// It names the node, because a caller may be running several, and then
    /// says only what is true of this cut: a tool may have changed the
    /// workspace the caller is about to carry on in; a model request or a
    /// compaction may have been billed for output nobody kept.
    #[must_use]
    pub fn note(&self, agent_id: &str) -> String {
        use plakous::agent::AbandonedTurnClaim;
        match self.claim {
            AbandonedTurnClaim::ToolRoundCompleted => format!(
                "plak: {agent_id} recovered an interrupted turn; its tool round completed, \
                 but the turn was interrupted before the next model request; completed tool results were kept"
            ),
            AbandonedTurnClaim::RunningTool => format!(
                "plak: {agent_id} recovered an interrupted turn; a tool may have run and \
                 changed its workspace; its unobserved result was not kept in the conversation, \
                 and the tool is not retried. Workspace changes remain in the child's workspace \
                 or candidate for review; check them before carrying on"
            ),
            AbandonedTurnClaim::ModelRequest => format!(
                "plak: {agent_id} recovered an interrupted turn; its model request may have \
                 been processed and billed; no response was kept in the conversation"
            ),
            AbandonedTurnClaim::CompactionNotApplied => format!(
                "plak: {agent_id} recovered an interrupted turn; compaction was not applied \
                 (it may have been billed) and its conversation is unchanged"
            ),
            _ => format!(
                "plak: {agent_id} recovered an interrupted turn; the tool its last round asked \
                 for never started, so nothing after that round ran"
            ),
        }
    }
}

/// Immutable admitted request identity for keyed spawn replay. Repository heads,
/// followups, and candidate retirement cannot change what the key admitted.
/// Unknown fields are ignored so identities stored with the retired candidate
/// `inputs` list still decode.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SpawnIdentity {
    caller_id: String,
    template: TemplateName,
    description: String,
    prompt: String,
    schema_digest: String,
    #[serde(default, skip_serializing_if = "SpawnWorkspace::is_inherit")]
    workspace: SpawnWorkspace,
    #[serde(default, alias = "runner", skip_serializing_if = "Option::is_none")]
    machine: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_path: Option<String>,
}

impl SpawnIdentity {
    fn admitted(caller_id: &str, request: &SpawnAgentRequest, schema_digest: String) -> Self {
        Self {
            caller_id: caller_id.to_owned(),
            template: request.template.clone(),
            description: request.description.clone(),
            prompt: request.prompt.clone(),
            schema_digest,
            workspace: request.workspace,
            machine: request.named_machine().map(str::to_owned),
            workspace_path: request.workspace_path.clone(),
        }
    }
}

/// The 1+1 submit-harness budget on one attempt.
///
/// A child that finished its turn without submitting is asked once, and once
/// more; the third ask never happens. The count is persisted, so a crash-cut
/// rejoin resumes the budget rather than restarting it, and it is a type
/// rather than a `u8` because the ceiling is the whole point: a value above
/// it is refused at construction, never clamped into looking admitted.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub struct SubmitNudgeBudget(u8);

impl TryFrom<u8> for SubmitNudgeBudget {
    type Error = &'static str;
    fn try_from(rounds: u8) -> Result<Self, Self::Error> {
        Self::spent(rounds).ok_or("submit-harness budget exceeds its ceiling")
    }
}

impl From<SubmitNudgeBudget> for u8 {
    fn from(budget: SubmitNudgeBudget) -> Self {
        budget.rounds()
    }
}

impl SubmitNudgeBudget {
    /// Harness Starts one attempt may admit in total.
    pub const CEILING: u8 = 2;

    /// An attempt that has been asked nothing yet.
    pub const NONE: Self = Self(0);

    /// A budget with `rounds` already spent, or `None` above the ceiling.
    ///
    /// The refusal is the point: a persisted row or a caller that counted
    /// past the ceiling is a fault to report, not a number to clamp.
    #[must_use]
    pub const fn spent(rounds: u8) -> Option<Self> {
        if rounds > Self::CEILING {
            return None;
        }
        Some(Self(rounds))
    }

    /// The budget after one more admitted round, or `None` when it is spent.
    #[must_use]
    pub const fn next(self) -> Option<Self> {
        Self::spent(self.0 + 1)
    }

    /// Harness Starts admitted so far.
    #[must_use]
    pub const fn rounds(self) -> u8 {
        self.0
    }
}

/// One durable agent tree: nodes, their grants and attempts, the candidates
/// they sealed, the workspaces they work in, the mailbox, and the operation
/// ledger, all under one epoch.
///
/// The coordinator commits row changes and VCS stage intents together.
/// The runner performs the effects outside that transaction.
#[derive(Clone, Debug)]
pub struct ProductAgentTree {
    /// The tree's durable id; one tree per root session.
    pub tree_id: String,
    /// The root node's agent id.
    pub root_agent_id: String,
    /// Advances on every mutation; the projections and the store both read
    /// it, so a stale view is recognisable.
    pub revision: u64,
    /// The revision the tree's store last acknowledged for this handle: 0
    /// for a tree never published, otherwise what `load` handed back or the
    /// last `save` wrote. The store's compare-and-swap token;
    /// process-local, never a persisted row.
    pub stored_revision: u64,
    /// The coordinator generation that last opened this tree.
    pub host_generation: u64,
    /// Whether the tree admits new work.
    pub state: TreeAdmissionState,
    /// Whether one lease or many may write the launch checkout.
    pub writer_mode: WriterMode,
    /// The root's own model.
    pub selected_tuple: String,
    /// The checkout the session was launched in; every copy is minted from it
    /// and every adopt lands back onto it.
    pub launch_checkout: PathBuf,
    /// Epoch 0's frozen bind authority: root bind, bounds, working set,
    /// and the product's account roster. Private: readers name whose epoch
    /// they need ([`Self::caller_epoch`], [`Self::epoch_of`],
    /// [`Self::current_epoch`]).
    snapshot: OrchestrationSnapshot,
    /// The epochs, the fork provenance and the per-runner ancestors.
    lineage: TreeLineage,
    nodes: BTreeMap<String, NodeRecord>,
    grants: BTreeMap<String, TopologyGrant>,
    attempts: BTreeMap<AttemptId, AttemptRecord>,
    candidates: BTreeMap<CandidateId, CandidateRecord>,
    workspaces: BTreeMap<String, WorkspaceRecord>,
    messages: BTreeMap<String, MailRecord>,
    inbound: BTreeMap<String, Vec<String>>,
    next_message_sequence: u64,
    operations: BTreeMap<String, OperationRecord>,
    retired_children: BTreeMap<String, RetiredChild>,
    /// Runtime command intents by command id (`agent_commands`).
    commands: BTreeMap<String, AgentCommand>,
    /// The tree projector's cursor per runtime session (`agent_feed_cursors`).
    feed_cursors: BTreeMap<String, u64>,
    /// Only pending spawns of the root at load block an epoch append.
    root_pending_spawns: bool,
}

mod commands;
mod custody;
mod epoch_bound;
mod lineage;
mod loss_notice;
mod mailbox;
mod operator_intents;
pub use operator_intents::submitted_output;
mod retirement_rows;
pub use retirement_rows::{ChildArchiveReceipt, RetiredChild};
pub mod text;
pub mod tool_surface;
mod tree_store;
mod turns;

#[cfg(test)]
pub use commands::MAX_TREE_COMMANDS;
pub use commands::{AgentCommand, AgentCommandKind, CommandFact};
pub use custody::{CustodyClaim, CustodyHost, HostInstance};
use lineage::TreeLineage;
pub use lineage::{ForkedFrom, NodeLineId, NodePlacement, NodeWorkspace, TreeEpochs};
pub use loss_notice::{LossNoticeSummary, split_loss_notice};
pub use tree_store::{PersistedTree, Revision, TreeStoreError, TreeStoreErrorKind, fence_revision};

impl ProductAgentTree {
    /// One persisted message by id, for a deliverer that holds only the id.
    #[must_use]
    pub fn mail(&self, message_id: &str) -> Option<&MailRecord> {
        self.messages.get(message_id)
    }

    /// One node by id, refusing an unknown id as `grant_denied` rather than
    /// as a missing key: a caller may not learn whether an id it cannot see
    /// exists.
    ///
    /// # Errors
    ///
    /// Refuses when no node carries `id`.
    pub fn node(&self, id: &str) -> Result<&NodeRecord, TopologyError> {
        self.nodes.get(id).ok_or_else(|| {
            TopologyError::new(TopologyErrorCode::GrantDenied, "agent id is unknown")
        })
    }

    /// The node's current attempt; the root has none.
    #[must_use]
    pub fn attempt(&self, agent_id: &str) -> Option<&AttemptRecord> {
        let attempt_id = self.nodes.get(agent_id)?.attempt_id.as_ref()?;
        self.attempts.get(attempt_id)
    }

    /// One workspace row by id.
    #[must_use]
    pub fn workspace(&self, id: &str) -> Option<&WorkspaceRecord> {
        self.workspaces.get(id)
    }

    /// Every node, keyed by agent id. The store writes these rows verbatim.
    pub fn nodes(&self) -> &BTreeMap<String, NodeRecord> {
        &self.nodes
    }

    /// Records the revision a store acknowledged for this handle.
    ///
    /// The store's compare-and-swap token: the next save must
    /// find exactly this revision, so a handle that publishes without
    /// acknowledging is refused rather than allowed to overwrite.
    pub fn acknowledge_revision(&mut self, revision: Revision) {
        self.stored_revision = revision.value();
    }

    /// Every node's compiled grant, keyed by agent id.
    pub fn grants(&self) -> &BTreeMap<String, TopologyGrant> {
        &self.grants
    }

    /// Every attempt the tree has opened, keyed by attempt id; a node's
    /// history is the attempts that name it.
    pub fn attempts(&self) -> &BTreeMap<AttemptId, AttemptRecord> {
        &self.attempts
    }

    /// Every sealed candidate, adopted or not. An unadopted one pins its
    /// workspace against automatic cleanup, but not explicit discard.
    pub fn candidates(&self) -> &BTreeMap<CandidateId, CandidateRecord> {
        &self.candidates
    }

    /// Every checkout the tree is responsible for, including the launch one.
    pub fn workspaces(&self) -> &BTreeMap<String, WorkspaceRecord> {
        &self.workspaces
    }

    /// The whole mailbox, keyed by message id.
    pub fn messages(&self) -> &BTreeMap<String, MailRecord> {
        &self.messages
    }

    /// The operation ledger: what every idempotent call asked and answered.
    pub fn operations(&self) -> &BTreeMap<String, OperationRecord> {
        &self.operations
    }

    /// Summaries live in this tree only, not in fork genesis or carried history.
    #[must_use]
    pub fn retired_children(&self) -> &BTreeMap<String, RetiredChild> {
        &self.retired_children
    }

    pub(crate) fn grant(&self, id: &str) -> Result<&TopologyGrant, TopologyError> {
        self.grants
            .get(id)
            .ok_or_else(|| TopologyError::new(TopologyErrorCode::GrantDenied, "grant is missing"))
    }

    fn require_live(&self) -> Result<(), TopologyError> {
        match self.state {
            // A stored `restored_paused` reads as live (the reopen law).
            TreeAdmissionState::Live
            | TreeAdmissionState::Interrupted
            | TreeAdmissionState::RestoredPaused => Ok(()),
            TreeAdmissionState::TreeTerminal => Err(TopologyError::new(
                TopologyErrorCode::GrantDenied,
                Self::TREE_STOPPED_REFUSAL,
            )),
            TreeAdmissionState::Closed => Err(TopologyError::new(
                TopologyErrorCode::GrantDenied,
                "tree is closed",
            )),
        }
    }

    fn bound_text(&self, value: &str) -> Result<(), TopologyError> {
        if value.len() > MAX_DESCRIPTION_PROMPT_SCHEMA_BYTES {
            return Err(TopologyError::new(
                TopologyErrorCode::BoundExceeded,
                "description, prompt, or schema exceeds 64 KiB",
            ));
        }
        Ok(())
    }

    /// Every node id in preorder from the root: the order every projection
    /// and every rendered tree uses.
    pub fn preorder_ids(&self) -> Vec<String> {
        self.subtree_ids(&self.root_agent_id)
    }

    pub(crate) fn subtree_ids(&self, node: &str) -> Vec<String> {
        let mut out = Vec::new();
        self.collect_subtree(node, &mut out);
        out
    }

    fn collect_subtree(&self, id: &str, out: &mut Vec<String>) {
        out.push(id.to_owned());
        // Nodes are keyed by agent id, so siblings are already in lexical order.
        for child in self
            .nodes
            .values()
            .filter(|node| node.parent_agent_id.as_deref() == Some(id))
        {
            self.collect_subtree(&child.agent_id, out);
        }
    }

    fn bump(&mut self) {
        self.revision = self.revision.saturating_add(1);
    }
}

pub(super) fn valid_id(value: &str) -> bool {
    (1..=ID_PATTERN_MAX).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// The exact root dialect the portable V2 subset requires.
pub const OUTPUT_SCHEMA_DIALECT: &str = "https://json-schema.org/draft/2020-12/schema";

/// The copyable shape quoted by the `spawn_agent` advice and every refusal.
pub const OUTPUT_SCHEMA_EXAMPLE: &str =
    r#"{"type":"object","properties":{"summary":{"type":"string"}},"required":["summary"]}"#;

/// One actionable `output_schema` refusal.
///
/// The message is the model's only repair instruction: the Code Mode `exec`
/// catalog renders nested tools as TypeScript declarations and drops per-field
/// descriptions, so a content-free code is unrecoverable in that composition.
fn output_schema_error(detail: &str) -> TopologyError {
    TopologyError::new(
        TopologyErrorCode::SchemaMismatch,
        format!(
            "output_schema {detail}. Send one closed object schema, like \
             {OUTPUT_SCHEMA_EXAMPLE}, or omit output_schema to take the child's final message. Property types are object, array, string, number, \
             integer, or boolean; no $ref and no combinators. \"$schema\" and \
             \"additionalProperties\": false are filled in when omitted; \"additionalProperties\": \
             true is refused because a submitted result is validated closed."
        ),
    )
}

/// Normalises the benign JSON Schema shapes exact models actually emit into the
/// portable V2 subset before admission.
///
/// A model (`codex · gpt-5.6-luna`, native Code Mode) can burn four
/// `spawn_agent` calls here: the model emitted a correct
/// Draft 2020-12 object schema with no `$schema` and no `additionalProperties`,
/// was refused with a content-free "not PortableToolSchemaV2", then guessed
/// `{"version":2,…}` and `{}`. Both omissions are JSON Schema defaults this
/// product already fixes, and the *normalised* document is what is frozen and
/// handed to the child, so the child is told exactly the closed contract its
/// `submit_result` is validated against. `additionalProperties: true` is the
/// one omission that cannot be filled in truthfully, so it is refused by name.
fn normalize_output_schema(value: &mut serde_json::Value, root: bool) -> Result<(), TopologyError> {
    let Some(object) = value.as_object_mut() else {
        return Ok(());
    };
    if root {
        match object.get("$schema") {
            None => {
                object.insert("$schema".to_owned(), OUTPUT_SCHEMA_DIALECT.into());
            }
            Some(serde_json::Value::String(uri)) if uri == OUTPUT_SCHEMA_DIALECT => {}
            Some(_) => {
                return Err(output_schema_error(
                    "names a dialect other than Draft 2020-12",
                ));
            }
        }
    }
    match object.get("type").and_then(serde_json::Value::as_str) {
        Some("object") => {}
        Some("array") => {
            if let Some(items) = object.get_mut("items") {
                normalize_output_schema(items, false)?;
            }
            return Ok(());
        }
        _ => return Ok(()),
    }
    match object.get("additionalProperties") {
        None => {
            object.insert("additionalProperties".to_owned(), false.into());
        }
        Some(serde_json::Value::Bool(false)) => {}
        Some(_) => {
            return Err(output_schema_error(
                "declares additionalProperties other than false",
            ));
        }
    }
    if !object.contains_key("required") {
        object.insert("required".to_owned(), serde_json::Value::Array(Vec::new()));
    }
    let Some(properties) = object
        .get_mut("properties")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return Ok(());
    };
    for property in properties.values_mut() {
        normalize_output_schema(property, false)?;
    }
    Ok(())
}

fn admit_output_schema(raw: &str) -> Result<(String, String), TopologyError> {
    let mut value: serde_json::Value =
        serde_json::from_str(raw).map_err(|_| output_schema_error("is not JSON"))?;
    // Some exact models double-encode the field: the argument is a JSON string
    // whose content is the schema text. One unwrap is the whole allowance.
    if let serde_json::Value::String(inner) = &value {
        let inner = serde_json::from_str(inner).map_err(|_| output_schema_error("is not JSON"))?;
        value = inner;
    }
    normalize_output_schema(&mut value, true)?;
    // The schema is also `submit_result`'s argument schema, which is an object.
    if value.get("type").and_then(serde_json::Value::as_str) != Some("object") {
        return Err(output_schema_error("is not an object schema"));
    }
    // The V2 reason is a static, content-free string; without it models loop on
    // schema_mismatch (231 rejections across one live corpus) because they cannot
    // tell which closed-dialect rule the authored schema broke.
    let schema = PortableToolSchemaV2::new(value).map_err(|error| {
        TopologyError::new(
            TopologyErrorCode::SchemaMismatch,
            format!(
                "output_schema is not PortableToolSchemaV2: {error}; every object needs \
                 $schema=https://json-schema.org/draft/2020-12/schema at the root, type, \
                 properties, required (array), additionalProperties=false"
            ),
        )
    })?;
    let frozen =
        String::from_utf8(schema.document().canonical_bytes().as_ref().to_vec()).map_err(|_| {
            TopologyError::new(
                TopologyErrorCode::SchemaMismatch,
                "admitted schema is not UTF-8",
            )
        })?;
    Ok((frozen, schema.digest().to_string()))
}

fn validate_output_json(schema_json: &str, output_json: &str) -> Result<(), TopologyError> {
    let value: serde_json::Value = serde_json::from_str(schema_json).map_err(|_| {
        TopologyError::new(
            TopologyErrorCode::SchemaMismatch,
            "frozen output schema is not JSON",
        )
    })?;
    let schema = PortableToolSchemaV2::new(value).map_err(|_| {
        TopologyError::new(
            TopologyErrorCode::SchemaMismatch,
            "frozen output schema is not PortableToolSchemaV2",
        )
    })?;
    schema.parse_instance(output_json).map_err(|error| {
        TopologyError::new(
            TopologyErrorCode::SchemaMismatch,
            text::errors::topology_output_schema_mismatch_message(&error.to_string()),
        )
    })?;
    Ok(())
}

/// `text` truncated on a character boundary.
pub(crate) fn bounded_text(text: &str, limit: usize) -> String {
    text[..text.floor_char_boundary(limit)].to_owned()
}

pub(crate) use workspaces::MintSettled;

pub use records::{
    AbandonedChildTurn, AttemptFailure, AttemptRecord, BlockedReason, CandidateKind,
    CandidateRecord, DiscardWorkspaceOutput, FoldAnchor, MailDisposition, MailDurableState,
    MailRecord, NodeRecord, OperationRecord, SpawnAgentOutput, SubmitResultOutput, UsageRow,
    WorkspaceReceipt, WorkspaceRecord,
};
