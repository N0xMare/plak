use super::{
    AttemptId, AttemptRecord, BTreeMap, CandidateId, CandidateRecord, DEFAULT_DIRECT_CHILDREN,
    DEFAULT_GRANT_DEPTH, DEFAULT_TREE_NODES, MailRecord, NodePlacement, NodeRecord, NodeStatus,
    OperationRecord, OrchestrationSnapshot, PathBuf, PersistedTree, ProductAgentTree, Tier,
    TopologyError, TopologyErrorCode, TopologyGrant, TreeAdmissionState, TreeLineage,
    WorkspaceMode, WorkspaceRecord, WorkspaceStatus, WriterMode, valid_id,
};

impl ProductAgentTree {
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
            branch: None,
            active_turn: false,
            line_id: None,
            epoch_no: 0,
            // The root runs where the tree's port runs its effects.
            placement,
            parent_composition: None,
        };
        let grant = TopologyGrant {
            visible_ids: vec![root_agent_id.clone()],
            may_spawn: true,
            may_adopt: true,
            max_depth: DEFAULT_GRANT_DEPTH,
            max_nodes: DEFAULT_TREE_NODES as u8,
            max_children: DEFAULT_DIRECT_CHILDREN as u8,
            ..TopologyGrant::default()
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
        Ok(Self {
            tree_id,
            nodes: BTreeMap::from([(root_agent_id.clone(), root)]),
            grants: BTreeMap::from([(root_agent_id.clone(), grant)]),
            workspaces: BTreeMap::from([(workspace_id, workspace)]),
            root_agent_id,
            revision: 1,
            stored_revision: 0,
            host_generation: 1,
            state: TreeAdmissionState::Live,
            writer_mode,
            selected_tuple: selected_tuple.clone(),
            launch_checkout,
            snapshot: OrchestrationSnapshot::unpinned(selected_tuple),
            lineage: TreeLineage::default(),
            attempts: BTreeMap::new(),
            candidates: BTreeMap::new(),
            messages: BTreeMap::new(),
            inbound: BTreeMap::new(),
            next_message_sequence: 1,
            operations: BTreeMap::new(),
            retired_children: BTreeMap::new(),
            root_pending_spawns: false,
            commands: BTreeMap::new(),
            feed_cursors: BTreeMap::new(),
        })
    }
}

impl PersistedTree {
    /// Rebuilds the tree and its mailbox index without applying reopen transitions.
    #[must_use]
    pub fn from_rows(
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
        ordered_messages.sort_by(|a, b| super::mailbox::mail_order(&a.message_id, &b.message_id));
        for mail in ordered_messages {
            inbound
                .entry(mail.to.clone())
                .or_default()
                .push(mail.message_id.clone());
        }
        let root_pending_spawns = nodes.values().any(|node| {
            node.status == NodeStatus::Pending
                && node.parent_agent_id.as_deref() == Some(&root_agent_id)
        });
        Self(ProductAgentTree {
            tree_id,
            root_agent_id,
            revision,
            stored_revision: revision,
            host_generation,
            state,
            writer_mode,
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
            root_pending_spawns,
            commands: BTreeMap::new(),
            feed_cursors: BTreeMap::new(),
        })
    }
}

fn root_workspace_id(tree_id: &str, root_agent_id: &str) -> Result<String, TopologyError> {
    if !valid_id(tree_id) || !valid_id(root_agent_id) {
        return Err(TopologyError::new(
            TopologyErrorCode::SchemaMismatch,
            "tree or root id is not a portable agent id",
        ));
    }
    let workspace_id = ProductAgentTree::copy_workspace_id(root_agent_id);
    if !valid_id(&workspace_id) {
        return Err(TopologyError::new(
            TopologyErrorCode::SchemaMismatch,
            "root workspace id is not portable",
        ));
    }
    Ok(workspace_id)
}
