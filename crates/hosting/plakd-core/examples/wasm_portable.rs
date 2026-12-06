use plakd_core::hosted::{activity, effort};

const _: fn(&str) -> bool = activity::is_topology_tool;
const _: fn(&str) -> Option<&'static str> = effort::parse;

fn main() {}

#[cfg(target_arch = "wasm32")]
const _: fn(plakd_core::hosted::cloud::sql::DoDatabase) = |database| {
    use plakd_core::hosted::{
        product::{CommandEffect, EffectOutcome, SessionRow},
        sessions::projector::{ProductIntents, ReadCache, SessionViews, ViewWrites, project},
    };
    use plakd_core::orchestration::{
        cell_budget::CellAgentBudget,
        epoch::OrchestrationSnapshot,
        store::DoTreeStore,
        tree::{ProductAgentTree, TreeStore},
    };

    fn tree_port(_: &dyn TreeStore) {}
    if let Ok(store) = DoTreeStore::open("tree".to_owned(), database, 0) {
        tree_port(&store);
        let _ = store.product_session("root");
        let _ = store.product_views("root");
        let _ = store.product_intents("root");
    }
    let views = SessionViews::empty();
    let _ = ViewWrites::between(&views, &views);
    let _ = project(
        views,
        &ProductIntents::default(),
        &[],
        &ReadCache::default(),
    );
    let _ = size_of::<(CommandEffect, EffectOutcome, SessionRow)>();
    let _ = ProductAgentTree::append_epoch;
    let _ = ProductAgentTree::pending_mail;
    let _ = ProductAgentTree::place_genesis_root;
    let _ = CellAgentBudget::for_snapshot(&OrchestrationSnapshot::unpinned("tuple"));
};

#[cfg(target_arch = "wasm32")]
const _: fn(wasm_bindgen::JsValue) -> plakd_core::hosted::cloud::Result<()> = |host| {
    use plakd_core::hosted::cloud::{
        Expectations, Object, RevisionCodec,
        sql::{Database as _, DoDatabase},
    };

    let database = DoDatabase::new(host)?;
    database.transaction(|tx| {
        let object = Object::admit(
            tx,
            "line".to_owned(),
            RevisionCodec::initial(1),
            0,
            |_, _| Ok(()),
        )?;
        let protocol = object.bind(tx)?;
        protocol.enqueue(
            "tree",
            "committed-effect",
            Expectations::default(),
            0,
            |_| Ok(serde_json::Value::Null),
        )?;
        let _ = protocol.next_alarm()?;
        Ok(())
    })
};
