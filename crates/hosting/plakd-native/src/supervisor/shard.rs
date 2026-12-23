//! Worker shard event loop, actor slot cache, warm-line retention, and LRU eviction.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures_util::lock::Mutex as AsyncMutex;
use plakd_core::Error;
use plakd_core::line;
use plakd_core::line::actor::{HostError, LineActor, LineHost as _};
use plakd_core::line::codemode;
use plakd_core::line::history;
use plakd_core::line::ops::{self, QueueTracker};
use plakd_core::line::topology;
use plakd_core::sql::{Database as _, Error as SqlError};
use plakd_core::tree::{TreeActor, TreeAdmission, TreeStoreError};
use plakous::sessions::AgentSessions;
use tokio::sync::{mpsc, oneshot};
use tokio::task::LocalSet;

use crate::alarms::now_unix_ms;
use crate::line_host::{LineRuntimeContext, NativeLineHost, SharedDatabase, spawn_history_server};

use super::SupervisorCounters;
use super::line::{LineMsg, LineSlot, LineSlotState, handle_line_msg, line_slot_evictable};
use super::tree::{ActiveTreeCall, NativeTreePlatform, TreeMsg, TreeSlot, handle_tree_msg};

const SWEEP_INTERVAL: Duration = Duration::from_secs(1);

pub(super) enum ShardMsg {
    Tree(TreeMsg),
    Line(LineMsg),
    IsQuiescent { reply: oneshot::Sender<bool> },
    Shutdown,
}

pub(super) struct ShardState {
    pub(super) trees: RefCell<HashMap<String, Rc<TreeSlot>>>,
    pub(super) lines: RefCell<HashMap<String, Rc<LineSlot>>>,
    pub(super) ctx: LineRuntimeContext,
    pub(super) counters: Arc<SupervisorCounters>,
    line_warm_ms: u64,
    max_open_actors: usize,
}

impl ShardState {
    fn get_or_open_tree(self: &Rc<Self>, tree_id: &str) -> Result<Rc<TreeSlot>, TreeStoreError> {
        if let Some(existing) = self.trees.borrow().get(tree_id) {
            existing.last_used_ms.set(now_unix_ms());
            return Ok(Rc::clone(existing));
        }
        self.evict_if_over_cap(true);
        let platform = NativeTreePlatform {
            tree_id: tree_id.to_owned(),
            bus: self.ctx.bus.clone(),
            alarms: Arc::clone(&self.ctx.alarms),
            stores: Arc::clone(&self.ctx.stores),
            runner_config: Arc::clone(&self.ctx.runner_config),
            runner_link: self.ctx.runner_link.clone(),
            runner_version: self.ctx.runner_version.clone(),
        };
        let stores = Arc::clone(&self.ctx.stores);
        let id_owned = tree_id.to_owned();
        let actor = TreeActor::open(
            id_owned.clone(),
            move || {
                stores
                    .open_tree(&id_owned)
                    .map(SharedDatabase)
                    .map_err(|error| TreeStoreError::unavailable(error.to_string()))
            },
            platform,
        )?;
        let slot = Rc::new(TreeSlot {
            actor: Rc::new(actor),
            init_gate: Rc::new(AsyncMutex::new(())),
            inited: Cell::new(false),
            deliver_gate: Rc::new(AsyncMutex::new(())),
            alarm_gate: Rc::new(AsyncMutex::new(())),
            last_used_ms: Cell::new(now_unix_ms()),
            active_calls: Cell::new(0),
        });
        self.trees
            .borrow_mut()
            .insert(tree_id.to_owned(), Rc::clone(&slot));
        self.counters.open_trees.fetch_add(1, Ordering::AcqRel);
        Ok(slot)
    }

    pub(super) async fn ensure_tree(
        self: &Rc<Self>,
        tree_id: &str,
    ) -> Result<Rc<TreeSlot>, TreeStoreError> {
        let slot = self.get_or_open_tree(tree_id)?;
        if !slot.inited.get() {
            slot.active_calls.set(slot.active_calls.get() + 1);
            let _guard = ActiveTreeCall(Rc::clone(&slot));
            let _init_lock = slot.init_gate.lock().await;
            if !slot.inited.get() {
                slot.actor.init().await;
                slot.inited.set(true);
            }
        }
        Ok(slot)
    }

    pub(super) fn ensure_line(self: &Rc<Self>, line_id: &str) -> Result<Rc<LineSlot>, HostError> {
        if let Some(existing) = self.lines.borrow().get(line_id) {
            existing.last_used_ms.set(now_unix_ms());
            existing.warm_deadline_ms.set(None);
            return Ok(Rc::clone(existing));
        }
        self.evict_if_over_cap(true);
        let db_arc = self
            .ctx
            .stores
            .open_line_state(line_id)
            .map_err(|error| -> HostError { Box::new(error) })?;
        let db = SharedDatabase(db_arc);
        let line_key = format!("line:{line_id}");
        let now = now_unix_ms();
        let state = match db.transaction(|tx| line::admit(tx, line_key.clone(), now)) {
            Ok(object) => {
                codemode::sweep(&db).map_err(|error| -> HostError { Box::new(error) })?;
                let session_backend = self
                    .ctx
                    .stores
                    .open_line_session(line_id)
                    .map_err(|error| -> HostError { Box::new(error) })?;
                let sessions = AgentSessions::new(session_backend)
                    .map_err(|error| -> HostError { Box::new(error) })?;
                let (topology_port, topology_rx) = topology::topology_port();
                let (history_port, history_rx) = history::history_port();
                let shard_weak = Rc::downgrade(self);
                let line_id_owned = line_id.to_owned();
                let on_quiet: Rc<dyn Fn()> = Rc::new(move || {
                    if let Some(shard) = shard_weak.upgrade() {
                        shard.handle_line_quiet(&line_id_owned);
                    }
                });
                let host = NativeLineHost::new(
                    line_id.to_owned(),
                    db.clone(),
                    self.ctx.clone(),
                    topology_port,
                    history_port,
                    on_quiet,
                );
                let actor = Rc::new(LineActor::new(host, object, sessions));
                actor.host().bind_actor(Rc::downgrade(&actor));
                spawn_history_server(self.ctx.bus.clone(), Rc::downgrade(&actor), history_rx);
                if let Ok(alarm) = db.transaction(|tx| actor.object().bind(tx)?.next_alarm()) {
                    actor.host().alarm(alarm);
                }
                actor.attach_topology(topology_rx);
                LineSlotState::Admitted(actor)
            }
            Err(Error::Sql(SqlError::NewerRevision { .. })) => LineSlotState::RetryLater,
            Err(error) => {
                if line::refusal(&error).is_some() {
                    LineSlotState::Refused
                } else {
                    drop(db);
                    let _ = self.ctx.stores.close_line(line_id);
                    return Err(Box::new(error));
                }
            }
        };
        let slot = Rc::new(LineSlot {
            state,
            queue_tracker: Rc::new(RefCell::new(QueueTracker::new())),
            warm_deadline_ms: Cell::new(None),
            last_used_ms: Cell::new(now_unix_ms()),
            active_calls: Cell::new(0),
        });
        self.lines
            .borrow_mut()
            .insert(line_id.to_owned(), Rc::clone(&slot));
        self.counters.open_lines.fetch_add(1, Ordering::AcqRel);
        Ok(slot)
    }

    fn handle_line_quiet(&self, line_id: &str) {
        let should_release = {
            let lines = self.lines.borrow();
            let Some(slot) = lines.get(line_id) else {
                return;
            };
            if slot.active_calls.get() > 0 {
                return;
            }
            match &slot.state {
                LineSlotState::Admitted(actor) if ops::is_idle(actor) => {
                    if self.line_warm_ms == 0 || !actor.warm() {
                        true
                    } else {
                        let deadline = now_unix_ms()
                            .saturating_add(i64::try_from(self.line_warm_ms).unwrap_or(i64::MAX));
                        slot.warm_deadline_ms.set(Some(deadline));
                        false
                    }
                }
                _ => false,
            }
        };
        if should_release {
            self.evict_line(line_id);
        }
    }

    fn sweep(&self) {
        let now = now_unix_ms();
        let expired_lines: Vec<String> = self
            .lines
            .borrow()
            .iter()
            .filter_map(|(id, slot)| {
                if slot.active_calls.get() > 0 {
                    return None;
                }
                match &slot.state {
                    LineSlotState::Admitted(actor) => {
                        if !ops::is_idle(actor) {
                            return None;
                        }
                        if self.line_warm_ms == 0 || !actor.warm() {
                            return Some(id.clone());
                        }
                        match slot.warm_deadline_ms.get() {
                            Some(deadline) if now >= deadline => Some(id.clone()),
                            Some(_) => None,
                            None => {
                                let deadline = now.saturating_add(
                                    i64::try_from(self.line_warm_ms).unwrap_or(i64::MAX),
                                );
                                slot.warm_deadline_ms.set(Some(deadline));
                                None
                            }
                        }
                    }
                    LineSlotState::RetryLater | LineSlotState::Refused => None,
                }
            })
            .collect();

        for line_id in expired_lines {
            self.evict_line(&line_id);
        }

        // Remove trees whose storage was forgotten.
        let forgotten_trees: Vec<String> = self
            .trees
            .borrow()
            .iter()
            .filter(|(_, slot)| {
                slot.active_calls.get() == 0
                    && Rc::strong_count(&slot.actor) == 1
                    && slot.actor.admission() == TreeAdmission::Forgotten
            })
            .map(|(id, _)| id.clone())
            .collect();
        for tree_id in forgotten_trees {
            self.remove_tree_slot(&tree_id, false);
        }

        self.evict_if_over_cap(false);
    }

    fn evict_if_over_cap(&self, for_new: bool) {
        let limit = if for_new {
            self.max_open_actors.saturating_sub(1)
        } else {
            self.max_open_actors
        };
        while self.counters.total_open_actors() > limit {
            let mut candidate: Option<(bool, String, i64)> = None;
            for (id, slot) in self.trees.borrow().iter() {
                if slot.active_calls.get() == 0 && Rc::strong_count(&slot.actor) == 1 {
                    let ts = slot.last_used_ms.get();
                    if candidate.as_ref().is_none_or(|(_, _, best)| ts < *best) {
                        candidate = Some((true, id.clone(), ts));
                    }
                }
            }
            for (id, slot) in self.lines.borrow().iter() {
                if slot.active_calls.get() == 0 && line_slot_evictable(slot) {
                    let ts = slot.last_used_ms.get();
                    if candidate.as_ref().is_none_or(|(_, _, best)| ts < *best) {
                        candidate = Some((false, id.clone(), ts));
                    }
                }
            }
            let Some((is_tree, id, _)) = candidate else {
                break;
            };
            if is_tree {
                self.remove_tree_slot(&id, true);
            } else {
                self.evict_line(&id);
            }
        }
    }

    fn remove_tree_slot(&self, tree_id: &str, close_store: bool) {
        let removed = self.trees.borrow_mut().remove(tree_id);
        if let Some(slot) = removed {
            self.counters.open_trees.fetch_sub(1, Ordering::AcqRel);
            drop(slot);
            if close_store {
                let _ = self.ctx.stores.close_tree(tree_id);
            }
        }
    }

    fn evict_line(&self, line_id: &str) {
        let removed = self.lines.borrow_mut().remove(line_id);
        if let Some(slot) = removed {
            self.counters.open_lines.fetch_sub(1, Ordering::AcqRel);
            drop(slot);
            let _ = self.ctx.stores.close_line(line_id);
        }
    }

    fn is_quiescent(&self) -> bool {
        for slot in self.lines.borrow().values() {
            if slot.active_calls.get() > 0 {
                return false;
            }
            if let LineSlotState::Admitted(actor) = &slot.state {
                if Rc::strong_count(actor) > 1 {
                    return false;
                }
                if actor
                    .state()
                    .ok()
                    .flatten()
                    .is_some_and(|state| state.unsettled())
                {
                    return false;
                }
            }
        }
        for slot in self.trees.borrow().values() {
            if slot.active_calls.get() > 0 || Rc::strong_count(&slot.actor) > 1 {
                return false;
            }
        }
        true
    }
}

pub(super) fn run_worker_shard(
    mut rx: mpsc::Receiver<ShardMsg>,
    ctx: LineRuntimeContext,
    counters: Arc<SupervisorCounters>,
    line_warm_ms: u64,
    max_open_actors: usize,
) {
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };

    let local = LocalSet::new();
    local.block_on(&rt, async move {
        let shard = Rc::new(ShardState {
            trees: RefCell::new(HashMap::new()),
            lines: RefCell::new(HashMap::new()),
            ctx,
            counters,
            line_warm_ms,
            max_open_actors,
        });

        let mut sweep_interval = tokio::time::interval(SWEEP_INTERVAL);
        sweep_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                _ = sweep_interval.tick() => {
                    shard.sweep();
                }
                msg = rx.recv() => {
                    let Some(msg) = msg else { break };
                    if matches!(msg, ShardMsg::Shutdown) {
                        break;
                    }
                    let shard = Rc::clone(&shard);
                    tokio::task::spawn_local(async move {
                        handle_shard_msg(&shard, msg).await;
                    });
                }
            }
        }

        // Release all cached actor slots before exiting the LocalSet.
        let tree_count = shard.trees.borrow().len();
        shard.trees.borrow_mut().clear();
        shard
            .counters
            .open_trees
            .fetch_sub(tree_count, Ordering::AcqRel);
        let line_count = shard.lines.borrow().len();
        shard.lines.borrow_mut().clear();
        shard
            .counters
            .open_lines
            .fetch_sub(line_count, Ordering::AcqRel);
    });
}

async fn handle_shard_msg(shard: &Rc<ShardState>, msg: ShardMsg) {
    match msg {
        ShardMsg::Tree(tree_msg) => handle_tree_msg(shard, tree_msg).await,
        ShardMsg::Line(line_msg) => handle_line_msg(shard, line_msg).await,
        ShardMsg::IsQuiescent { reply } => {
            let _ = reply.send(shard.is_quiescent());
        }
        ShardMsg::Shutdown => {}
    }
}
