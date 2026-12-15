use plakous::sessions::SessionLocator;

use crate::hosted::binding::{CompositionSelection, TargetSelection};
use crate::hosted::sessions::{
    RootProfile, RunnerDisplay, SessionNode, canonical_product_session_id,
};
use crate::orchestration::store::sql::{
    self, OptionalExtension as _, Result, Sql, from_i64, integer_projection, params, projection,
};

use super::{decode, encode, to_i64};

/// Persisted product metadata. Native file identity, queues and projections
/// are not part of this row. Frozen tools and carry are stored in their
/// exact encoded form; their construction and reconciliation belong to the host.
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(
    missing_docs,
    reason = "the fields mirror the fixed product sessions row"
)]
pub struct SessionRow {
    pub id: String,
    pub revision: u64,
    pub create_operation_id: String,
    pub workspace_root: String,
    pub workspace_identity: String,
    pub created_at: u64,
    pub updated_at: u64,
    pub account: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub title: Option<String>,
    pub source_session_id: Option<String>,
    pub source_operation_id: Option<String>,
    pub locator: Option<SessionLocator>,
    pub composition: CompositionSelection,
    pub target: TargetSelection,
    pub frozen_tools: Option<String>,
    pub carry_intent: Option<String>,
    pub node: SessionNode,
    pub root_profile: Option<RootProfile>,
    pub runner: Option<RunnerDisplay>,
    pub title_override: Option<String>,
    pub archived: bool,
    pub account_choices: std::collections::BTreeMap<String, String>,
}

pub(super) fn load(db: &impl Sql, id: &str) -> Result<Option<SessionRow>> {
    db.one(
        projection!(
            "SELECT ", ("revision"), ",create_operation_id,workspace_root,",
            ("created_at"), ",", ("updated_at"), ",account,model,effort,title,source_session_id,source_operation_id,locator,composition,target_selection,frozen_tools,carry_intent,node_tree_id,node_agent_id,root_profile,runner_display,title_override,",
            ("archived"), ",account_choices,workspace_identity FROM sessions WHERE id=?1"
        ),
        params![id],
        |row| {
            Ok(SessionRow {
                id: id.to_owned(),
                revision: from_i64(row.get(0)?)?,
                create_operation_id: row.get(1)?,
                workspace_root: row.get(2)?,
                created_at: from_i64(row.get(3)?)?,
                updated_at: from_i64(row.get(4)?)?,
                account: row.get(5)?,
                model: row.get(6)?,
                effort: row.get(7)?,
                title: row.get(8)?,
                source_session_id: row.get(9)?,
                source_operation_id: row.get(10)?,
                locator: row.get::<Option<String>>(11)?.map(|s| s.parse()).transpose().map_err(|_| sql::Error::Shape)?,
                composition: CompositionSelection::parse_config(&row.get::<String>(12)?).map_err(|_| sql::Error::Shape)?,
                target: decode(&row.get::<String>(13)?)?,
                frozen_tools: row.get(14)?,
                carry_intent: row.get(15)?,
                node: SessionNode::parse(&row.get::<String>(16)?, &row.get::<String>(17)?).map_err(|_| sql::Error::Shape)?,
                root_profile: row.get::<Option<String>>(18)?.as_deref().map(RootProfile::decode).transpose().map_err(|_| sql::Error::Shape)?,
                runner: row.get::<Option<String>>(19)?.as_deref().map(RunnerDisplay::decode).transpose().map_err(|_| sql::Error::Shape)?,
                title_override: row.get(20)?,
                archived: row.get(21)?,
                account_choices: decode(&row.get::<String>(22)?)?,
                workspace_identity: row.get(23)?,
            })
        },
    ).optional()
}

/// The SQLite `sessions.composition` CHECK constraint predates the `code-mode-*`
/// wire names; store the legacy tokens on the row and normalize on read via
/// `CompositionSelection::parse` so existing Cloudflare DO tables need no DDL
/// rebuild.
const fn stored_composition(composition: CompositionSelection) -> &'static str {
    match composition {
        CompositionSelection::Direct => "direct",
        CompositionSelection::FollowCatalog => "plakous-default",
        CompositionSelection::CodeModeJs => "js-ptc",
        CompositionSelection::CodeModePy => "py-ptc",
    }
}

pub(super) fn insert(db: &impl Sql, s: &SessionRow) -> Result<usize> {
    db.run(
        "INSERT INTO sessions(id, revision, create_operation_id, workspace_root, workspace_identity, created_at, updated_at, account, model, effort, title, source_session_id, source_operation_id, locator, composition, target_selection, frozen_tools, carry_intent, node_tree_id, node_agent_id, root_profile, runner_display, title_override, archived, account_choices) VALUES (?1,1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24)",
        params![s.id, s.create_operation_id, s.workspace_root, s.workspace_identity, to_i64(s.created_at)?, to_i64(s.updated_at)?, s.account, s.model, s.effort, s.title, s.source_session_id, s.source_operation_id, s.locator.map(|v| v.to_string()), stored_composition(s.composition), encode(&s.target)?, s.frozen_tools, s.carry_intent, s.node.tree_id, s.node.agent_id, profile(s)?, runner(s)?, s.title_override, s.archived, encode(&s.account_choices)?],
    )
}

pub(super) fn update(db: &impl Sql, s: &SessionRow, next: u64) -> Result<usize> {
    // A loaded record carries the view head, not a replacement genesis binding.
    db.run(
        "UPDATE sessions SET revision=?2, workspace_root=?4, workspace_identity=?5, updated_at=?7, account=?8, model=?9, effort=?10, title=?11, source_session_id=?12, source_operation_id=?13, locator=COALESCE(locator,?14), composition=?15, target_selection=?17, frozen_tools=COALESCE(frozen_tools,?18), carry_intent=?19, root_profile=COALESCE(root_profile,?22), account_choices=?24 WHERE id=?1 AND revision=?3 AND create_operation_id=?16 AND created_at=?6 AND node_tree_id=?20 AND node_agent_id=?21 AND (root_profile IS NULL OR root_profile IS ?22) AND runner_display IS ?23",
        params![s.id, to_i64(next)?, to_i64(s.revision)?, s.workspace_root, s.workspace_identity, to_i64(s.created_at)?, to_i64(s.updated_at)?, s.account, s.model, s.effort, s.title, s.source_session_id, s.source_operation_id, s.locator.map(|v| v.to_string()), stored_composition(s.composition), s.create_operation_id, encode(&s.target)?, s.frozen_tools, s.carry_intent, s.node.tree_id, s.node.agent_id, profile(s)?, runner(s)?, encode(&s.account_choices)?],
    )
}

fn profile(row: &SessionRow) -> Result<Option<String>> {
    row.root_profile
        .as_ref()
        .map(RootProfile::encode)
        .transpose()
        .map_err(|_| sql::Error::Shape)
}

fn runner(row: &SessionRow) -> Result<Option<String>> {
    row.runner
        .as_ref()
        .map(RunnerDisplay::encode)
        .transpose()
        .map_err(|_| sql::Error::Shape)
}

pub(super) fn save(db: &impl Sql, row: &SessionRow) -> Result<u64> {
    canonical_product_session_id(&row.id).map_err(|_| sql::Error::Shape)?;
    row.node.validate().map_err(|_| sql::Error::Shape)?;
    row.target.validate().map_err(|_| sql::Error::Shape)?;
    if row.revision == 0 {
        if insert(db, row)? != 1 {
            return Err(sql::Error::Shape);
        }
        if db.hosted() {
            db.run(
                "INSERT INTO conversation_ids VALUES(?1,'root')",
                params![row.id],
            )?;
        }
        if !bind_identity(
            db,
            "create",
            &row.create_operation_id,
            &row.id,
            &row.id,
            None,
            None,
        )? {
            return Err(sql::Error::Shape);
        }
        return Ok(1);
    }
    let next = row.revision.checked_add(1).ok_or(sql::Error::Shape)?;
    if update(db, row, next)? != 1 {
        return Err(sql::Error::Shape);
    }
    Ok(next)
}

pub(super) fn bind_identity(
    db: &impl Sql,
    kind: &str,
    identity: &str,
    owner: &str,
    digest: &str,
    disposition: Option<&str>,
    outcome: Option<&str>,
) -> Result<bool> {
    Ok(db.run(
        "INSERT INTO identity_bindings(identity,kind,owner_session_id,binding_digest,terminal_disposition,terminal_outcome) VALUES(?1,?2,?3,?4,?5,?6)
         ON CONFLICT(identity) DO UPDATE SET terminal_disposition=excluded.terminal_disposition,terminal_outcome=excluded.terminal_outcome
         WHERE kind=excluded.kind AND owner_session_id=excluded.owner_session_id
           AND binding_digest=excluded.binding_digest
           AND (terminal_disposition IS NULL OR terminal_disposition=excluded.terminal_disposition)
           AND (terminal_outcome IS NULL OR terminal_outcome IS excluded.terminal_outcome)
           AND NOT(terminal_disposition IS NOT NULL AND excluded.terminal_disposition IS NULL)",
        params![identity, kind, owner, digest, disposition, outcome],
    )? == 1)
}
