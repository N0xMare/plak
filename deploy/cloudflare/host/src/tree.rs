use std::sync::Arc;

use js_sys::Function;
use plakd_core::TreeStoreErrorKind;
use plakd_core::runner::RunnerRoute;
use plakd_core::runner::channel::RunnerConfig;
use plakd_core::tree::{TreeCoordinator, VcsHost, refused_delivery, refused_forgetting};
use wasm_bindgen::JsValue;
use wasm_bindgen::prelude::{JsError, wasm_bindgen};

use crate::database::DoDatabase;
use plakous::runtime::{WasmRuntime, WasmUtcClock};

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = console, js_name = warn)]
    fn console_warn(message: &str);
}

#[wasm_bindgen]
pub struct TreeBinding {
    coordinator: Option<TreeCoordinator<DoDatabase>>,
    revision: u64,
    readable: Option<u64>,
    refusal: Option<String>,
    refused_forgetting: bool,
}

#[wasm_bindgen]
impl TreeBinding {
    #[wasm_bindgen(constructor)]
    pub fn open(host: Function, id: &str, now: i64) -> Result<Self, JsError> {
        let database = DoDatabase::new(host.clone())?;
        let coordinator = match TreeCoordinator::open(id.to_owned(), database, now) {
            Ok(coordinator) => coordinator,
            Err(error) => match error.kind {
                TreeStoreErrorKind::NewerRevision { stored, readable } => {
                    return Ok(Self {
                        coordinator: None,
                        revision: stored,
                        readable: Some(readable),
                        refusal: None,
                        refused_forgetting: false,
                    });
                }
                TreeStoreErrorKind::OlderRevision { stored, .. } => {
                    let probe = DoDatabase::new(host)?;
                    let refused_forgetting = match refused_forgetting(&probe) {
                        Ok(forgetting) => forgetting,
                        Err(_) => {
                            console_warn("tree.refused_forgetting.probe_failed");
                            false
                        }
                    };
                    return Ok(Self {
                        coordinator: None,
                        revision: stored,
                        readable: None,
                        refusal: Some(error.detail),
                        refused_forgetting,
                    });
                }
                _ => return Err(error.into()),
            },
        };
        Ok(Self {
            revision: coordinator.schema_revision(),
            coordinator: Some(coordinator),
            readable: None,
            refusal: None,
            refused_forgetting: false,
        })
    }

    /// Hands the coordinator the paired runners Home proved, as Home's
    /// `pairedRunners` JSON (`{name: stable runner id}`), so a spawn naming
    /// another machine is checked against them. `null` or a malformed
    /// reply pairs none.
    pub fn pair_machines(&self, paired: &str) {
        if let Some(coordinator) = &self.coordinator {
            coordinator.pair_machines(serde_json::from_str(paired).ok().flatten());
        }
    }

    pub fn admission(&self) -> AdmissionReply {
        AdmissionReply {
            revision: self.revision,
            generation: self.coordinator.as_ref().map(TreeCoordinator::generation),
            supported_revision: self.readable,
            refusal: self.refusal.clone(),
        }
    }

    /// The fenced receipts a tree whose store this build refused answers
    /// `batch` with, as JSON.
    #[expect(clippy::unused_self, reason = "the worker holds only the binding")]
    pub fn refused_deliveries(&self, batch: &str) -> Result<String, JsError> {
        let batch: Vec<_> = decode(batch)?;
        encode(batch.iter().map(refused_delivery).collect::<Vec<_>>())
    }

    pub fn deliver(
        &self,
        stream: &str,
        batch: &str,
        ack: i64,
        now: i64,
    ) -> Result<String, JsError> {
        let stream = decode(stream)?;
        let batch: Vec<_> = decode(batch)?;
        encode(self.current()?.deliver(&stream, &batch, ack, now)?)
    }

    pub fn attach(&self, node: &str, cursor: Option<u64>) -> Result<String, JsError> {
        encode(self.current()?.attach(node, cursor)?)
    }

    pub fn wire_attach(&self, node: &str, read: &str) -> Result<String, JsError> {
        encode(self.current()?.wire_attach(node, &decode(read)?)?)
    }

    /// Where a call-detail request reads `call_id`, as JSON; `null` when the
    /// tree is gone.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "wasm_bindgen passes exported arguments by value"
    )]
    pub fn call_target(&self, agent: Option<String>, call_id: &str) -> Result<String, JsError> {
        encode(self.current()?.call_target(agent.as_deref(), call_id)?)
    }

    pub fn wire_agent(&self, agent: &str, read: &str) -> Result<String, JsError> {
        encode(self.current()?.wire_agent(agent, &decode(read)?)?)
    }

    pub fn topology(&self) -> Result<String, JsError> {
        encode(self.current()?.topology_view()?)
    }

    pub fn root_turn(&self) -> Result<Option<String>, JsError> {
        Ok(self.current()?.root_turn()?)
    }

    /// The root's fork source as JSON, or `null` while the session is busy.
    pub fn fork_source(&self) -> Result<String, JsError> {
        encode(self.current()?.fork_source()?)
    }

    pub fn root_line(&self) -> Result<Option<String>, JsError> {
        Ok(self.current()?.root_line()?)
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "wasm_bindgen passes exported string arrays by value"
    )]
    pub fn close_for_delete(&self, now: i64, held: Vec<String>) -> Result<bool, JsError> {
        Ok(self.current()?.close_for_delete(now, &held)?)
    }

    /// The line objects to erase after a delete, as JSON, or `null` while
    /// a line control is undelivered or the runner still holds the tree's
    /// copies and pins.
    pub fn lines_after_close(&self, now: i64) -> Result<String, JsError> {
        encode(self.current()?.lines_after_close(now)?)
    }

    pub fn has_line(&self, source: &str) -> Result<bool, JsError> {
        Ok(self.current()?.has_line(source)?)
    }

    pub fn directory(&self) -> Result<String, JsError> {
        encode(self.current()?.directory()?)
    }

    pub fn alarm(&self, now: i64) -> Result<String, JsError> {
        encode(self.current()?.alarm(now)?)
    }

    pub fn next_alarm(&self) -> Result<Option<i64>, JsError> {
        Ok(self.current()?.next_alarm()?)
    }

    pub fn acknowledge(&self, reply: &str, now: i64) -> Result<bool, JsError> {
        use plakd_core::Acknowledgement;
        Ok(self.current()?.acknowledge(&decode(reply)?, now)? == Acknowledgement::Settled)
    }

    pub fn retry_at(&self, dst: &str, seq: i64, deadline: i64) -> Result<bool, JsError> {
        Ok(self.current()?.retry_at(dst, seq, deadline)?)
    }

    pub fn delivery_failed(&self, dst: &str) -> Result<u32, JsError> {
        Ok(self.current()?.delivery_failed(dst)?)
    }

    pub fn mark_forgetting(&self) -> Result<(), JsError> {
        Ok(self.current()?.mark_forgetting()?)
    }

    /// Whether this tree was marked deleted. Works for both admitted trees and
    /// refused older-revision trees without writing to a refused store.
    pub fn forgetting(&self) -> Result<bool, JsError> {
        if let Some(coordinator) = &self.coordinator {
            Ok(coordinator.forgetting()?)
        } else {
            Ok(self.refusal.is_some() && self.refused_forgetting)
        }
    }

    pub fn owe_publication(
        &self,
        revision: u64,
        due_at: i64,
        failed: bool,
    ) -> Result<bool, JsError> {
        Ok(self.current()?.owe_publication(revision, due_at, failed)?)
    }

    pub fn paid_publication(&self, revision: u64) -> Result<bool, JsError> {
        Ok(self.current()?.paid_publication(revision)?)
    }

    pub fn owed_publication(&self) -> Result<String, JsError> {
        encode(self.current()?.owed_publication()?)
    }

    /// Runs the tree's due VCS stages on its paired runner (spec 03
    /// §14.4), as `key`'s host instance. `opener` opens relay legs
    /// (`openRunner`); `home`, `edge_key` and `runners` are the deployment's
    /// runner configuration, as a line takes it.
    pub async fn run_vcs(
        &self,
        key: String,
        opener: JsValue,
        home: String,
        edge_key: String,
        runners: String,
    ) -> Result<(), JsError> {
        let coordinator = self.current()?;
        let host = RelayVcs {
            runners: RunnerConfig::parse(&home, &edge_key, &runners),
            opener,
            instance: format!("{key}:{}", coordinator.generation()),
        };
        plakous::runtime::scope(
            WasmRuntime::new(),
            Arc::new(WasmUtcClock),
            coordinator.run_vcs(&host),
        )
        .await?;
        Ok(())
    }
}

/// The tree's runner routes over the deployment's relay.
struct RelayVcs {
    runners: RunnerConfig,
    opener: JsValue,
    instance: String,
}

impl VcsHost for RelayVcs {
    fn route(&self, name: &str) -> Option<RunnerRoute> {
        self.runners.route(
            crate::runner::opener(&self.opener),
            crate::runner::version(),
            name,
        )
    }

    fn instance(&self) -> String {
        self.instance.clone()
    }

    fn now_ms(&self) -> i64 {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "a millisecond timestamp fits i64"
        )]
        let now = js_sys::Date::now() as i64;
        now
    }
}

impl TreeBinding {
    fn current(&self) -> Result<&TreeCoordinator<DoDatabase>, JsError> {
        self.coordinator
            .as_ref()
            .ok_or_else(|| JsError::new("tree object needs a newer revision"))
    }
}

fn decode<T: serde::de::DeserializeOwned>(json: &str) -> Result<T, JsError> {
    serde_json::from_str(json).map_err(Into::into)
}

fn encode<T: serde::Serialize>(value: T) -> Result<String, JsError> {
    serde_json::to_string(&value).map_err(Into::into)
}

/// Result of the core admission transaction. JavaScript maps it to an RPC reply.
#[wasm_bindgen]
pub struct AdmissionReply {
    #[wasm_bindgen(readonly)]
    pub revision: u64,
    #[wasm_bindgen(readonly)]
    pub generation: Option<u64>,
    #[wasm_bindgen(readonly)]
    pub supported_revision: Option<u64>,
    refusal: Option<String>,
}

#[wasm_bindgen]
impl AdmissionReply {
    /// Why this build refused the tree's store for good. The session must
    /// be deleted.
    #[wasm_bindgen(getter)]
    pub fn refusal(&self) -> Option<String> {
        self.refusal.clone()
    }
}
