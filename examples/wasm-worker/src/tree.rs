use std::collections::BTreeMap;
use std::path::PathBuf;

use js_sys::Function;
use plakd_core::hosted::cloud::sql::Sql as _;
use plakd_core::orchestration::{
    epoch::OrchestrationSnapshot,
    store::DoTreeStore,
    tree::{
        MailDisposition, MailDurableState, MailRecord, NodeLineId, NodePlacement, NodeWorkspace,
        PersistedTree, ProductAgentTree, TreeStore, TreeStoreError, TreeStoreErrorKind,
    },
};
use plakous_host_protocol::topology::{MessagePriority, MessagePurpose, WriterMode};
use serde_json::json;
use wasm_bindgen::prelude::*;

use crate::database::DoDatabase;

const TREE: &str = "worker-tree";
const WIDE: u64 = 9_007_199_254_740_993;

#[wasm_bindgen]
pub struct TreeProof {
    store: DoTreeStore<DoDatabase>,
}

#[wasm_bindgen]
impl TreeProof {
    #[wasm_bindgen(constructor)]
    pub fn new(host: Function) -> Result<TreeProof, JsValue> {
        let database = DoDatabase::new(host).map_err(js)?;
        let store = DoTreeStore::open(TREE.to_owned(), database, 0).map_err(js)?;
        Ok(Self { store })
    }

    pub fn seed(&self) -> Result<String, JsValue> {
        let root = ProductAgentTree::bootstrap_root_at(
            TREE.to_owned(),
            TREE.to_owned(),
            "fixture".to_owned(),
            PathBuf::from("/checkout"),
            "initial".to_owned(),
            WriterMode::SingleLease,
            NodePlacement {
                runner_id: Some("runner-a".to_owned()),
                workspace: Some(NodeWorkspace {
                    root: PathBuf::from("/checkout"),
                    cwd: PathBuf::from("/checkout/subdir"),
                }),
            },
        )
        .map_err(js)?;
        let mut child = root.node(TREE).map_err(js)?.clone();
        child.agent_id = "child".to_owned();
        child.parent_agent_id = Some(TREE.to_owned());
        child.depth = 1;
        let mut nodes = root.nodes().clone();
        nodes
            .get_mut(TREE)
            .ok_or_else(|| js("missing root"))?
            .line_id = Some(NodeLineId::parse("01234567-89ab-cdef-0123-456789abcdef").map_err(js)?);
        nodes.insert(child.agent_id.clone(), child);
        let mail = MailRecord {
            message_id: "m1".to_owned(),
            from: "child".to_owned(),
            to: TREE.to_owned(),
            body: "fixture café".to_owned(),
            purpose: MessagePurpose::Question,
            priority: MessagePriority::Deferred,
            in_reply_to: None,
            disposition: MailDisposition::Queued,
            durable: MailDurableState::Accepted,
        };
        let mut tree = PersistedTree::from_rows(
            root.tree_id.clone(),
            root.root_agent_id.clone(),
            WIDE,
            root.host_generation,
            root.state,
            root.writer_mode,
            root.selected_tuple.clone(),
            root.launch_checkout.clone(),
            root.header_snapshot().clone(),
            nodes,
            root.grants().clone(),
            BTreeMap::new(),
            BTreeMap::new(),
            root.workspaces().clone(),
            BTreeMap::from([("m1".to_owned(), mail)]),
            BTreeMap::new(),
        )
        .with_feed_rows(
            BTreeMap::new(),
            BTreeMap::from([("runtime".to_owned(), WIDE + 6)]),
        )
        .rows()
        .clone();
        tree.stored_revision = 0;
        let published = self.store.save(&tree, self.store.claim()).map_err(js)?;
        tree.acknowledge_revision(published);
        self.inspect()
    }

    pub fn inspect(&self) -> Result<String, JsValue> {
        let tree = self.read()?;
        let mail = tree
            .pending_mail(TREE)
            .into_iter()
            .next()
            .ok_or_else(|| js("missing mail"))?;
        let place = &tree.node(TREE).map_err(js)?.placement;
        Ok(json!({
            "revision": tree.revision.to_string(),
            "activation": self.store.generation().to_string(),
            "fence": self.store.claim().fence.to_string(),
            "cursor": tree.feed_cursor("runtime").to_string(),
            "epoch": tree.epochs().current.to_string(),
            "epoch_tuple": tree.current_epoch().root_tuple,
            "mail": mail.body,
            "large_command_bytes": tree.commands().get("large").map(|command| command.text.len()),
            "disposition": mail.disposition,
            "placement": place,
            "line": tree.node(TREE).map_err(js)?.line_id.as_ref().map(NodeLineId::as_str),
        })
        .to_string())
    }

    pub fn modify(&self, refuse: bool, large: bool) -> Result<String, JsValue> {
        let mut tree = self.read()?;
        tree.redeliver_mail("m1", MailDisposition::Steered);
        let snapshot = OrchestrationSnapshot::unpinned("next");
        tree.append_epoch(snapshot).map_err(js)?;
        if large {
            tree.record_command(plakd_core::orchestration::tree::AgentCommand::intent(
                "large".to_owned(),
                TREE.to_owned(),
                None,
                plakd_core::orchestration::tree::AgentCommandKind::RootBatch,
                "aé".repeat(1_000_000),
                Vec::new(),
            ))
            .map_err(js)?;
        }
        let saved = self.store.save(&tree, self.store.claim());
        if refuse {
            let error = saved.err().ok_or_else(|| js("expected save refusal"))?;
            if error.kind != TreeStoreErrorKind::StorageFull {
                return Err(js(error));
            }
        } else {
            let _published = saved.map_err(js)?;
            let refused = self.store.save(&tree, self.store.claim());
            if !refused.is_err_and(|e| matches!(e.kind, TreeStoreErrorKind::StaleRevision { .. })) {
                return Err(js("revision CAS did not refuse the old image"));
            }
        }
        self.inspect()
    }

    pub fn refuses_stale(&self, active: &TreeProof) -> Result<bool, JsValue> {
        let mut tree = active.read()?;
        tree.redeliver_mail("m1", MailDisposition::Queued);
        Ok(self
            .store
            .save(&tree, self.store.claim())
            .is_err_and(|error| error.detail.contains("stale tree coordinator generation"))
            && active
                .store
                .save(&tree, self.store.claim())
                .is_err_and(|error| {
                    error.kind == TreeStoreErrorKind::NotInCustody
                        || matches!(error.kind, TreeStoreErrorKind::HostedElsewhere(_))
                }))
    }
}

#[wasm_bindgen]
impl TreeProof {
    pub fn rollback_alongside(&self) -> Result<String, JsValue> {
        let mut tree = self.read()?;
        tree.redeliver_mail("m1", MailDisposition::Steered);
        let refused = self.store.save_with(&tree, self.store.claim(), |tx| {
            let wrote = tx.optional("SELECT disposition FROM agent_messages", &[], |row| {
                Ok(row.text(0)? == "steered")
            })?;
            if wrote != Some(true) {
                return Err(TreeStoreError::corrupt(
                    "missing proposed mail in same transaction",
                ));
            }
            Err::<(), _>(TreeStoreError::unavailable("injected coordinator refusal"))
        });
        if !refused.is_err_and(|error| error.detail == "injected coordinator refusal") {
            return Err(js("expected rollback from the composed transaction"));
        }
        self.inspect()
    }
}

impl TreeProof {
    fn read(&self) -> Result<ProductAgentTree, JsValue> {
        self.store
            .load(TREE)
            .map_err(js)?
            .map(|persisted| persisted.rows().clone())
            .ok_or_else(|| js("missing tree"))
    }
}

fn js(error: impl std::fmt::Debug) -> JsValue {
    JsValue::from_str(&format!("{error:?}"))
}
