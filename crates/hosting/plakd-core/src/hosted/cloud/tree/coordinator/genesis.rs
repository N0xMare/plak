use plakous::sessions::SessionLocator;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::rows;
use crate::hosted::product::{SessionRow, line_object, listed_title};
use crate::hosted::sessions::projector::OperatorNotice;
use crate::hosted::sessions::{SessionNode, TranscriptRow, digest_parts};
use crate::orchestration::protocol::NodeStatus;
use crate::orchestration::store::conversations::child_id;
use crate::orchestration::tree::hosted::{HostedRunners, line_create_id, line_for_node};
use crate::orchestration::tree::{NodePlacement, NodeRecord, NodeWorkspace, OperationRecord};

use super::super::{CreateTree, CreateTreeReceipt, HistorySeed, TreeProfile, TreeProjection};
use super::{
    Database, Expectations, LineControl, ProductAgentTree, Result, Stream, TopologyErrorCode,
    TreeCoordinator, TreeStoreError, encode, refusal, topology_error,
};
use crate::hosted::sessions::RunnerDisplay;
use crate::orchestration::tree::{AgentCommand, NodeLineId};

const GENESIS: &str = "hosted:genesis";
/// Aggregate JSON byte ceiling for projected rows carried into a forked Tree
/// (well under Cloudflare DO SQLite's 2 MiB single-row outbox limit).
const FORK_IMPORT_BYTES: usize = 1024 * 1024;
/// Maximum projected transcript rows carried into a forked Tree.
const FORK_IMPORT_ROWS: usize = 2_000;

/// Directory projection and terminal Line streams from the same Tree revision.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DirectoryUpdate {
    /// Latest-wins directory row.
    pub projection: TreeProjection<Option<Value>>,
    /// Closed Lines that no longer publish live deltas.
    pub closed_lines: Vec<String>,
}

/// What a fork of this session copies: the root line's committed head and
/// the exact binding the session was created with, so the fork runs as its
/// source does even after the settings change.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForkSource {
    /// The root line, which exports the history.
    pub source_line: NodeLineId,
    /// Its committed head.
    pub source_head: String,
    /// The settings revision the source was created under.
    pub settings_revision: u64,
    /// The source's profile name, frozen root epoch and composition.
    pub profile: TreeProfile,
    /// The source's runner placement and workspace.
    pub runner: RunnerDisplay,
    /// Bounded projected root transcript rows carried into the fork.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub imported_rows: Vec<TranscriptRow>,
}

#[derive(Serialize, Deserialize)]
struct GenesisContext {
    home_id: String,
    settings_revision: u64,
    profile_name: Option<String>,
    seed: Option<HistorySeed>,
    /// Whether the workspace is cloned before the root line is created.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    clone: bool,
}

impl<D: Database + Send + Sync> TreeCoordinator<D> {
    pub(super) fn create(
        &self,
        tx: &D::Tx<'_>,
        slot: &mut Option<ProductAgentTree>,
        request: &CreateTree,
        operation_id: &str,
        now: i64,
    ) -> Result<Value> {
        let (id, epoch, runner) = (&request.tree_id, &request.profile.epoch, &request.runner);
        if id != self.store.tree_id()
            || request.home_id.is_empty()
            || request.settings_revision == 0
            || runner.validate().is_err()
            || !epoch.digest_matches()
            || (request.clone.is_some() && request.seed.is_some())
        {
            return refusal(TopologyErrorCode::SchemaMismatch, "invalid tree genesis");
        }
        let canonical = encode(request)?.to_string();
        let digest = digest_parts(&[operation_id, &canonical]);
        if let Some(tree) = slot {
            if tree
                .operations()
                .get(GENESIS)
                .is_some_and(|prior| prior.request_digest == digest)
            {
                return encode(CreateTreeReceipt::Created);
            }
            return refusal(
                TopologyErrorCode::RequestKeyConflict,
                "tree genesis already bound to another create",
            );
        }
        let line = line_for_node(id, id).map_err(topology_error)?;
        if request.seed.as_ref().is_some_and(|seed| {
            seed.source_line == line
                || seed.source_head.parse::<SessionLocator>().is_err()
                || seed.history_digest.len() != 64
                || !seed
                    .history_digest
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        }) {
            return refusal(
                TopologyErrorCode::SchemaMismatch,
                "invalid portable history seed",
            );
        }
        let placement = NodePlacement {
            runner_id: Some(runner.runner_id.clone()),
            workspace: Some(NodeWorkspace {
                root: runner.workspace_root.clone(),
                cwd: runner.workspace_cwd.clone(),
            }),
        };
        let mut tree = match ProductAgentTree::bootstrap_root_at(
            id.clone(),
            id.clone(),
            "root".to_owned(),
            runner.workspace_cwd.clone(),
            epoch.root_tuple.clone(),
            placement,
        ) {
            Ok(tree) => tree,
            Err(error) => return refusal(error.code, error.message),
        };
        if let Err(error) = tree.install_hosted_genesis(epoch.clone(), line, self.generation()) {
            return refusal(error.code, error.message);
        }
        tree.put_hosted_operation(OperationRecord {
            operation_id: GENESIS.to_owned(),
            caller_agent_id: id.clone(),
            tool_name: "hosted_genesis".to_owned(),
            request_digest: digest,
            canonical_request: encode(GenesisContext {
                home_id: request.home_id.clone(),
                settings_revision: request.settings_revision,
                profile_name: request.profile.name.clone(),
                seed: request.seed.clone(),
                clone: request.clone.is_some(),
            })?
            .to_string(),
            terminal_response: None,
            terminal_code: None,
            fold: None,
        });
        let now_u64 = now.max(0).unsigned_abs();

        rows::save_session(
            tx,
            &tree,
            &SessionRow {
                id: request.session_id.clone(),
                revision: 0,
                create_operation_id: operation_id.to_owned(),
                workspace_root: runner.workspace_root.to_string_lossy().into_owned(),
                workspace_identity: digest_parts(&[
                    &runner.runner_id,
                    &runner.workspace_root.to_string_lossy(),
                ]),
                created_at: now_u64,
                updated_at: now_u64,
                title: None,
                locator: None,
                composition: request.profile.composition,
                node: SessionNode::genesis(id),
                runner: Some(runner.clone()),
                archived: false,
            },
        )?;
        if request.seed.is_some() {
            for (index, row) in request
                .imported_rows
                .iter()
                .take(FORK_IMPORT_ROWS)
                .enumerate()
            {
                if let Ok(ordinal) = u32::try_from(index) {
                    rows::notice(
                        tx,
                        &request.session_id,
                        &OperatorNotice::imported(ordinal, row.clone()),
                    )?;
                }
            }
        }
        match &request.clone {
            Some(repository) => self.begin_clone(tx, &mut tree, repository, runner, now)?,
            None => self.enqueue_create(tx, &tree, id, now)?,
        }
        *slot = Some(tree);
        encode(CreateTreeReceipt::Created)
    }

    /// The source of a fork of this session, once no node runs a turn and
    /// no command is unresolved; `None` while work is outstanding or before
    /// the root line committed a head. The source line's export decides
    /// whether the head is exportable.
    pub fn fork_source(&self) -> Result<Option<ForkSource>> {
        self.store.inspect(|tx, tree| {
            let Some(tree) = tree else {
                return Ok(None);
            };
            if super::account::moving(tree)?
                || tree.nodes().values().any(|node| node.active_turn)
                || tree.commands().values().any(AgentCommand::unresolved)
            {
                return Ok(None);
            }
            let root = tree.node(&tree.root_agent_id).map_err(topology_error)?;
            let (Some(source_line), Some(source_head)) =
                (root.line_id.clone(), root.session_locator.clone())
            else {
                return Ok(None);
            };
            let context = genesis_context(tree)?;

            let session = rows::root_session(tx, tree)?;
            // The frozen epoch names the account the source was created on.
            let mut epoch = tree
                .caller_epoch(&tree.root_agent_id)
                .map_err(topology_error)?
                .clone();
            if epoch.root_account != root.account {
                epoch = epoch.with_root_bind(
                    root.account.clone(),
                    epoch.root_tuple.clone(),
                    epoch.root_effort.clone(),
                );
            }
            let runner = session
                .runner
                .ok_or_else(|| TreeStoreError::corrupt("root session has no runner"))?;
            let views = Self::attachment(tx, tree, &tree.root_agent_id)?;
            let imported_rows = fork_import_rows(views.rows.into_values());
            Ok(Some(ForkSource {
                source_line,
                source_head,
                settings_revision: context.settings_revision,
                profile: TreeProfile {
                    name: context.profile_name,
                    epoch,
                    composition: session.composition,
                },
                runner,
                imported_rows,
            }))
        })
    }

    pub(super) fn enqueue_create(
        &self,
        tx: &D::Tx<'_>,
        tree: &ProductAgentTree,
        id: &str,
        now: i64,
    ) -> Result<()> {
        let node = tree.node(id).map_err(topology_error)?.clone();
        let seed = (id == tree.root_agent_id)
            .then(|| genesis_context(tree))
            .transpose()?
            .and_then(|context| context.seed);
        self.create_line(tx, tree, node, line_create_id(&tree.tree_id, id), seed, now)
    }

    /// Creates the line `node` names, as the tree records that agent now.
    pub(super) fn create_line(
        &self,
        tx: &D::Tx<'_>,
        tree: &ProductAgentTree,
        node: NodeRecord,
        operation_id: String,
        seed: Option<HistorySeed>,
        now: i64,
    ) -> Result<()> {
        self.create_line_with_pins(tx, tree, node, operation_id, seed, None, None, now)
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "internal helper forwarding optional carried pins onto LineControl::Create"
    )]
    pub(super) fn create_line_with_pins(
        &self,
        tx: &D::Tx<'_>,
        tree: &ProductAgentTree,
        node: NodeRecord,
        operation_id: String,
        seed: Option<HistorySeed>,
        pinned_composition: Option<plakd_wire_types::CompositionSelection>,
        pinned_mcp: Option<std::collections::BTreeMap<String, Value>>,
        now: i64,
    ) -> Result<()> {
        let context = genesis_context(tree)?;
        let id = node.agent_id.as_str();
        let template = match &node.template {
            Some(template) => Some(template.as_str().to_owned()),
            None => tree
                .caller_epoch(id)
                .map_err(topology_error)?
                .root_template
                .clone(),
        };
        // A child spawned onto another paired runner is created there.
        let session_runner = Self::runner_name(tx, tree)?;
        let paired = self.paired();
        let runner = tree
            .hosted_resolved_machine(
                id,
                HostedRunners {
                    session: session_runner.as_deref(),
                    paired: paired.as_ref(),
                },
            )
            .map_err(topology_error)?
            .map(str::to_owned);
        let tools = tree.line_tool_contracts(id).map_err(topology_error)?;
        let line = node
            .line_id
            .clone()
            .ok_or_else(|| TreeStoreError::corrupt("node has no line"))?;
        let composition = (id == tree.root_agent_id)
            .then(|| rows::root_session(tx, tree))
            .transpose()?
            .map(|session| session.composition);
        self.enqueue_control(
            tx,
            &line,
            &format!("create:{line}"),
            Expectations::default(),
            &LineControl::Create {
                line: line.clone(),
                operation_id,
                node: Box::new(node),
                home_id: context.home_id,
                settings_revision: context.settings_revision,
                seed,
                composition,
                template,
                runner,
                tools,
                pinned_composition,
                pinned_mcp,
            },
            now,
        )
    }

    pub(super) fn conversation(
        tx: &D::Tx<'_>,
        tree: &ProductAgentTree,
        id: &str,
    ) -> Result<Option<String>> {
        if id == tree.root_agent_id {
            return rows::root_session_id(tx, tree).map(Some);
        }
        tree.node(id)
            .map_err(topology_error)?
            .session_locator
            .as_ref()
            .map(|head| {
                let locator: SessionLocator = head
                    .parse()
                    .map_err(|_| TreeStoreError::corrupt("invalid child head"))?;
                Ok(child_id(
                    &tree.tree_id,
                    id,
                    &locator.session_id().to_string(),
                    &locator.branch_id().to_string(),
                ))
            })
            .transpose()
    }

    /// Latest directory projection for Home. A lost publication is repaired
    /// by reading this snapshot again, not by replaying project RPCs.
    pub fn directory(&self) -> Result<Option<DirectoryUpdate>> {
        self.store.inspect(|tx, tree| {
            let Some(tree) = tree else {
                return Ok(None);
            };

            let session = rows::root_session(tx, tree)?;
            let root = tree.node(&tree.root_agent_id).map_err(topology_error)?;
            let context = genesis_context(tree)?;
            let attention = rows::view_state(tx, &session.id)?
                .map(|(_, state)| {
                    let intents = rows::host_intents(tx, &session.id)?;
                    Ok::<_, TreeStoreError>(state.attention(
                        &intents,
                        &root.account,
                        session.updated_at,
                        super::account::continue_at(tree)?,
                    ))
                })
                .transpose()?
                .unwrap_or_default();
            let title = match session.title {
                Some(title) => Some(title),
                None => rows::first_message(tx, &session.id)?
                    .as_deref()
                    .and_then(listed_title),
            };
            let unstarted: Vec<_> = (tree.hosted_unstarted_lines())
                .map(|(line, account)| {
                    serde_json::json!({"line": line_object(line), "account": account})
                })
                .collect();
            let projection = TreeProjection {
                proto: 1,
                stream: Stream {
                    src: format!("tree:{}", tree.tree_id),
                    dst: "home".to_owned(),
                },
                revision: tree.revision,
                body: Some(serde_json::json!({
                    "session": session.id,
                    "node": session.node,
                    "title": title,
                    "workspace": session.workspace_root,
                    "runner": session.runner,
                    "profile": context.profile_name,
                    "account": root.account,
                    "status": root.status,
                    // A child's turn keeps the session busy too, so its
                    // runner cannot be unpaired under it, nor can any other
                    // runner an open child was placed on.
                    // A clone holds its runner the same way.
                    "busy": tree.cloning()
                        || tree.nodes().values().any(|node| node.active_turn),
                    "cloned": context.clone && root.session_locator.is_some(),
                    "attention": attention,
                    "working_children": tree.hosted_working_children(),
                    "remote_runners": tree.hosted_remote_runner_ids(),
                    // `busy` by machine, for what each one is doing.
                    "working_runners": tree.hosted_working_runner_ids(),
                    // `busy` counts no prompt that has not started. Home wakes
                    // these after a sign-in to their account.
                    "unstarted": unstarted,
                    "archived": session.archived,
                    "created_at": session.created_at,
                    "updated_at": session.updated_at,
                })),
            };
            let closed_lines = tree
                .nodes()
                .values()
                .filter(|node| node.status == NodeStatus::Closed)
                .filter_map(|node| node.line_id.as_ref().map(line_object))
                .chain(super::account::retired_lines(tree)?)
                .collect();
            Ok(Some(DirectoryUpdate {
                projection,
                closed_lines,
            }))
        })
    }
}

pub(super) fn seeded_root(tree: &ProductAgentTree, id: &str) -> Result<bool> {
    Ok(id == tree.root_agent_id && genesis_context(tree)?.seed.is_some())
}

fn genesis_context(tree: &ProductAgentTree) -> Result<GenesisContext> {
    let genesis = tree
        .operations()
        .get(GENESIS)
        .ok_or_else(|| TreeStoreError::corrupt("missing hosted genesis"))?;
    serde_json::from_str(&genesis.canonical_request)
        .map_err(|error| TreeStoreError::corrupt(error.to_string()))
}

/// Newest suffix of `transcript` that fits inside the fork-carry byte and row
/// bounds, prefixed with a single `Truncated` marker when older rows were
/// omitted so the forked session keeps its recent transcript intact without
/// risking DO SQLite outbox row limits.
fn fork_import_rows(
    transcript: impl DoubleEndedIterator<Item = TranscriptRow>,
) -> Vec<TranscriptRow> {
    let mut kept = Vec::new();
    let mut bytes = 0usize;
    let mut omitted = false;
    for row in transcript.rev() {
        if kept.len() >= FORK_IMPORT_ROWS.saturating_sub(1) {
            omitted = true;
            break;
        }
        let size = serde_json::to_vec(&row).map_or(0, |encoded| encoded.len() + 1);
        if bytes.saturating_add(size) > FORK_IMPORT_BYTES {
            omitted = true;
            break;
        }
        bytes += size;
        kept.push(row);
    }
    kept.reverse();
    if omitted && !matches!(kept.first(), Some(TranscriptRow::Truncated)) {
        kept.insert(0, TranscriptRow::Truncated);
    }
    kept
}
