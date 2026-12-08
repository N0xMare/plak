use super::{
    Arc, AttemptId, AttemptRecord, BTreeMap, BTreeSet, CandidateId, CandidateRecord,
    CellAgentBudget, DEFAULT_DIRECT_CHILDREN, DEFAULT_GRANT_DEPTH, DEFAULT_TREE_ATTEMPTS,
    DEFAULT_TREE_NODES, MAX_TREE_ATTEMPTS, MailRecord, NodeRecord, NodeStatus, OperationRecord,
    OrchestrationSnapshot, PathBuf, ProductAgentTree, Tier, TopologyError, TopologyErrorCode,
    TopologyGrant, TreeAdmissionState, WorkspaceMode, WorkspaceRecord, WorkspaceStatus, WriterMode,
    valid_id,
};
use super::{NodePlacement, TreeLineage};

impl ProductAgentTree {
    /// Freezes root placement before the first genesis publication. Reopened
    /// trees verify their persisted placement instead of calling this setter.
    ///
    /// # Errors
    /// Refuses changing placement after any durable publication.
    pub fn place_genesis_root(&mut self, placement: NodePlacement) -> Result<(), TopologyError> {
        if self.stored_revision != 0 {
            return Err(TopologyError::new(
                TopologyErrorCode::SchemaMismatch,
                "root placement is already committed",
            ));
        }
        if let Some(root) = self.nodes.get_mut(&self.root_agent_id) {
            root.placement = placement;
        }
        Ok(())
    }

    /// Builds genesis on the coordinator from admitted placement facts.
    pub fn bootstrap_root_at(
        tree_id: String,
        root_agent_id: String,
        root_role: String,
        launch_checkout: PathBuf,
        selected_tuple: String,
        writer_mode: WriterMode,
        placement: NodePlacement,
    ) -> Result<Self, TopologyError> {
        let workspace_id = root_workspace_id(&tree_id, &root_agent_id)?;
        Ok(Self::bootstrap_admitted_root(
            tree_id,
            root_agent_id,
            root_role,
            launch_checkout,
            workspace_id,
            selected_tuple,
            writer_mode,
            None,
            placement,
        ))
    }

    fn bootstrap_admitted_root(
        tree_id: String,
        root_agent_id: String,
        root_role: String,
        launch_checkout: PathBuf,
        workspace_id: String,
        selected_tuple: String,
        writer_mode: WriterMode,
        branch: Option<String>,
        placement: NodePlacement,
    ) -> Self {
        let root = NodeRecord {
            fold_order: Some(0),
            abandoned_turn: None,
            agent_id: root_agent_id.clone(),
            parent_agent_id: None,
            depth: 0,
            description: root_role,
            prompt: String::new(),
            output_schema_json: String::new(),
            schema_digest: String::new(),
            template: None,
            tuple_id: selected_tuple.clone(),
            account: String::new(),
            effort: None,
            status: NodeStatus::Running,
            workspace_id: workspace_id.clone(),
            tier: Tier::Mutate,
            attempt_id: None,
            session_locator: None,
            path: launch_checkout.clone(),
            branch,
            active_turn: false,
            line_id: None,
            epoch_no: 0,
            // The root runs where the tree's port runs its effects.
            placement,
            parent_composition: None,
        };
        let grant = TopologyGrant {
            visible_ids: vec![root_agent_id.clone()],
            message_peers: Vec::new(),
            managed_ids: Vec::new(),
            may_spawn: true,
            may_adopt: true,
            max_depth: DEFAULT_GRANT_DEPTH,
            max_nodes: DEFAULT_TREE_NODES as u8,
            max_children: DEFAULT_DIRECT_CHILDREN as u8,
            interrupt_ids: Vec::new(),
            close_ids: Vec::new(),
        };
        let workspace = WorkspaceRecord {
            conflict_base: None,
            resolves: None,
            conflict_target: None,
            conflict_paths: Vec::new(),
            input_candidate_id: None,
            workspace_id: workspace_id.clone(),
            owner_agent_id: root_agent_id.clone(),
            path: launch_checkout.clone(),
            mode: WorkspaceMode::Inherit,
            status: WorkspaceStatus::Active,
            base_commit: None,
            base_content: None,
            base_change_id: None,
            generation: 0,
            adopter_agent_id: None,
        };
        Self::bootstrap_root_records(tree_id, selected_tuple, writer_mode, root, grant, workspace)
    }

    fn bootstrap_root_records(
        tree_id: String,
        selected_tuple: String,
        writer_mode: WriterMode,
        root: NodeRecord,
        grant: TopologyGrant,
        workspace: WorkspaceRecord,
    ) -> Self {
        let root_agent_id = root.agent_id.clone();
        let launch_checkout = root.path.clone();
        let mut nodes = BTreeMap::new();
        nodes.insert(root_agent_id.clone(), root);
        let mut grants = BTreeMap::new();
        grants.insert(root_agent_id.clone(), grant);
        let mut workspaces = BTreeMap::new();
        workspaces.insert(workspace.workspace_id.clone(), workspace);
        let mut allowed = BTreeSet::new();
        allowed.insert(selected_tuple.clone());
        Self {
            tree_id,
            root_agent_id,
            revision: 1,
            stored_revision: 0,
            host_generation: 1,
            state: TreeAdmissionState::Live,
            writer_mode,
            allowed_tuples: allowed,
            selected_tuple: selected_tuple.clone(),
            launch_checkout,
            snapshot: OrchestrationSnapshot::unpinned(selected_tuple),
            lineage: TreeLineage::default(),
            nodes,
            grants,
            attempts: BTreeMap::new(),
            candidates: BTreeMap::new(),
            workspaces,
            messages: BTreeMap::new(),
            inbound: BTreeMap::new(),
            next_message_sequence: 1,
            operations: BTreeMap::new(),
            retired_children: BTreeMap::new(),
            root_pending_spawns: 0,
            commands: BTreeMap::new(),
            feed_cursors: BTreeMap::new(),
            max_attempts: DEFAULT_TREE_ATTEMPTS,
            cell_budgets: BTreeMap::from([(
                0,
                Arc::new(CellAgentBudget::for_snapshot(
                    &OrchestrationSnapshot::unpinned(String::new()),
                )),
            )]),
        }
    }

    /// Rebuilds a tree from the rows a store handed back, exactly as they
    /// were written. Applying the reopen law — paused admission, no restored
    /// turn — is [`Self::reopen`]'s job, not this one's.
    pub fn from_persisted(
        tree_id: String,
        root_agent_id: String,
        revision: u64,
        host_generation: u64,
        state: TreeAdmissionState,
        writer_mode: WriterMode,
        selected_tuple: String,
        launch_checkout: PathBuf,
        snapshot: OrchestrationSnapshot,
        nodes: BTreeMap<String, NodeRecord>,
        grants: BTreeMap<String, TopologyGrant>,
        attempts: BTreeMap<AttemptId, AttemptRecord>,
        candidates: BTreeMap<CandidateId, CandidateRecord>,
        workspaces: BTreeMap<String, WorkspaceRecord>,
        messages: BTreeMap<String, MailRecord>,
        operations: BTreeMap<String, OperationRecord>,
    ) -> Self {
        let mut allowed_tuples = BTreeSet::new();
        allowed_tuples.insert(selected_tuple.clone());
        for node in nodes.values() {
            allowed_tuples.insert(node.tuple_id.clone());
        }
        let mut inbound = BTreeMap::<String, Vec<String>>::new();
        // Each recipient retains its newest acknowledged records, including
        // the high-water id, so pruning never loses the minting sequence.
        let next_message_sequence = messages
            .keys()
            .filter_map(|id| id.strip_prefix('m')?.parse::<u64>().ok())
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        let mut ordered_messages: Vec<_> = messages.values().collect();
        // Generated ids are canonical m<positive decimal sequence>. Length then
        // lexical order preserves their insertion order across the digit boundary.
        ordered_messages.sort_by(|left, right| {
            left.message_id
                .len()
                .cmp(&right.message_id.len())
                .then_with(|| left.message_id.cmp(&right.message_id))
        });
        for mail in ordered_messages {
            inbound
                .entry(mail.to.clone())
                .or_default()
                .push(mail.message_id.clone());
        }
        let pending = pending_spawn_counts(&nodes, &root_agent_id);
        let cell_budgets =
            BTreeMap::from([(0, Arc::new(CellAgentBudget::for_snapshot(&snapshot)))]);
        Self {
            tree_id,
            root_agent_id,
            revision,
            stored_revision: revision,
            host_generation,
            state,
            writer_mode,
            allowed_tuples,
            selected_tuple,
            launch_checkout,
            snapshot,
            lineage: TreeLineage::default(),
            nodes,
            grants,
            attempts,
            candidates,
            workspaces,
            messages,
            inbound,
            next_message_sequence,
            operations,
            retired_children: BTreeMap::new(),
            root_pending_spawns: pending.1,
            commands: BTreeMap::new(),
            feed_cursors: BTreeMap::new(),
            max_attempts: MAX_TREE_ATTEMPTS,
            cell_budgets,
        }
    }
}

fn root_workspace_id(tree_id: &str, root_agent_id: &str) -> Result<String, TopologyError> {
    if !valid_id(tree_id) || !valid_id(root_agent_id) {
        return Err(TopologyError::new(
            TopologyErrorCode::SchemaMismatch,
            "tree or root id is not a portable agent id",
        ));
    }
    let workspace_id = format!("ws-{root_agent_id}");
    if !valid_id(&workspace_id) {
        return Err(TopologyError::new(
            TopologyErrorCode::SchemaMismatch,
            "root workspace id is not portable",
        ));
    }
    Ok(workspace_id)
}

/// The pending spawns persisted rows hold, all and the root's own: a node
/// still `pending` is a spawn that has not settled.
fn pending_spawn_counts(nodes: &BTreeMap<String, NodeRecord>, root_agent_id: &str) -> (u32, u32) {
    let pending = || {
        nodes
            .values()
            .filter(|node| node.status == NodeStatus::Pending)
    };
    let count = |count: usize| u32::try_from(count).unwrap_or(u32::MAX);
    (
        count(pending().count()),
        count(
            pending()
                .filter(|node| node.parent_agent_id.as_deref() == Some(root_agent_id))
                .count(),
        ),
    )
}
