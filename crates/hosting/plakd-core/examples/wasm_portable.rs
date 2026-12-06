use plakd_core::hosted::{activity, effort};

const _: fn(&str) -> bool = activity::is_topology_tool;
const _: fn(&str) -> Option<&'static str> = effort::parse;

fn main() {}

#[cfg(target_arch = "wasm32")]
const _: fn(plakd_core::hosted::cloud::sql::DoDatabase) = |database| {
    use plakd_core::orchestration::{
        cell_budget::CellAgentBudget,
        epoch::OrchestrationSnapshot,
        store::DoTreeStore,
        tree::{ProductAgentTree, TreeStore},
    };

    fn tree_port(_: &dyn TreeStore) {}
    if let Ok(store) = DoTreeStore::open("tree".to_owned(), database, 0) {
        tree_port(&store);
    }
    let _ = ProductAgentTree::append_epoch;
    let _ = ProductAgentTree::pending_mail;
    let _ = ProductAgentTree::place_genesis_root;
    let _ = CellAgentBudget::for_snapshot(&OrchestrationSnapshot::unpinned("tuple"));
};
