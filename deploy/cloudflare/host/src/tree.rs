use js_sys::Function;
use plakd_core::hosted::cloud::tree::TreeCoordinator;
use plakd_core::orchestration::tree::TreeStoreErrorKind;
use wasm_bindgen::prelude::{JsError, wasm_bindgen};

use crate::admission::AdmissionReply;
use crate::database::DoDatabase;

#[wasm_bindgen]
pub struct TreeBinding {
    coordinator: Option<TreeCoordinator<DoDatabase>>,
    revision: u64,
    readable: Option<u64>,
}

#[wasm_bindgen]
impl TreeBinding {
    #[wasm_bindgen(constructor)]
    pub fn open(host: Function, id: &str, now: i64) -> Result<Self, JsError> {
        let database = DoDatabase::new(host)?;
        let coordinator = match TreeCoordinator::open(id.to_owned(), database, now) {
            Ok(coordinator) => coordinator,
            Err(error) => match error.kind {
                TreeStoreErrorKind::NewerRevision { stored, readable } => {
                    return Ok(Self {
                        coordinator: None,
                        revision: stored,
                        readable: Some(readable),
                    });
                }
                _ => return Err(error.into()),
            },
        };
        Ok(Self {
            revision: coordinator.schema_revision(),
            coordinator: Some(coordinator),
            readable: None,
        })
    }

    /// The tree object's runner host instance, `<object key>:<generation>`,
    /// for its tree operation steps. It binds through the same runner route
    /// and channel as a line (`RunnerConfig::route`, `Link::connect`) and
    /// holds no line.
    pub fn runner_instance(&self, key: &str) -> Option<String> {
        self.coordinator
            .as_ref()
            .map(|coordinator| format!("{key}:{}", coordinator.generation()))
    }

    pub fn admission(&self) -> AdmissionReply {
        AdmissionReply {
            revision: self.revision,
            generation: self.coordinator.as_ref().map(TreeCoordinator::generation),
            supported_revision: self.readable,
        }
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

    pub fn close_for_delete(&self, now: i64) -> Result<bool, JsError> {
        Ok(self.current()?.close_for_delete(now)?)
    }

    /// The line objects to erase after a delete, as JSON, or `null` while
    /// a line control is undelivered.
    pub fn lines_after_close(&self) -> Result<String, JsError> {
        encode(self.current()?.lines_after_close()?)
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
        use plakd_core::hosted::cloud::Acknowledgement;
        Ok(self.current()?.acknowledge(&decode(reply)?, now)? == Acknowledgement::Settled)
    }

    pub fn retry_at(&self, dst: &str, seq: i64, deadline: i64) -> Result<bool, JsError> {
        Ok(self.current()?.retry_at(dst, seq, deadline)?)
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
