use super::{OrchestrationSnapshot, ProductAgentTree};
use crate::orchestration::protocol::{MAX_DIRECT_CHILDREN, MAX_TREE_DEPTH, MAX_TREE_NODES};

impl ProductAgentTree {
    /// Refusal shown after stop-all until the next admitted root prompt.
    pub const TREE_STOPPED_REFUSAL: &str = "delegation is stopped for this turn; send a new prompt after all agents \
         have retired, or resolve any recovery-required agents first";

    /// Refusal shown when a rebind arrives while a spawn is mid-mint.
    pub const TREE_EPOCH_REBIND_PENDING_SPAWNS: &str =
        "cannot rebind while this tree epoch still has pending spawns";

    /// Applies the current epoch’s writer policy and spawn bounds.
    pub(super) fn clamp_root_ceilings(&mut self, snapshot: &OrchestrationSnapshot) {
        self.writer_mode = snapshot.writer_mode;
        if let Some(root_grant) = self.grants.get_mut(&self.root_agent_id) {
            root_grant.max_depth = snapshot.max_depth.clamp(1, MAX_TREE_DEPTH);
            root_grant.max_nodes = snapshot.max_nodes.clamp(1, MAX_TREE_NODES as u8);
            root_grant.max_children = snapshot.max_children.clamp(1, MAX_DIRECT_CHILDREN as u8);
        }
    }
}
