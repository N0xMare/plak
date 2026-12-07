use js_sys::Function;
use plakd_core::hosted::cloud::home::wire;
use plakd_core::hosted::cloud::home::{
    CloseNode, DirectoryProjection, Home, HomeTransaction, IngressIdentity, NewSession,
    PairingChange, PairingProof, RunnerPin, SettingsUpdate, StopSession, SubmitSession,
};
use plakd_core::hosted::cloud::sql::{Database, Error as SqlError};
use plakd_core::hosted::cloud::{Acknowledgement, DueTimer, Error, Result};
use plakd_core::hosted::sessions::digest_parts;
use plakd_wire_types::HostedSettings;
use serde::Serialize;
use serde_json::json;
use wasm_bindgen::prelude::{JsError, wasm_bindgen};

use crate::database::{DoDatabase, DoTransaction};

enum Request {
    New(NewSession, String, String),
    Stop(StopSession),
    Submit(SubmitSession),
    Close(CloseNode),
}

/// Parsed input, ready to reserve without decoding client input inside the barrier.
#[wasm_bindgen]
pub struct HomeTreeRequest {
    identity: IngressIdentity,
    request: Request,
}

#[wasm_bindgen]
impl HomeTreeRequest {
    pub fn create(
        identity: &str,
        request: &str,
        tree: String,
        session: String,
    ) -> std::result::Result<Self, JsError> {
        let request: NewSession = serde_json::from_str(request)?;
        if !request.valid() {
            return Err(JsError::new("invalid creation request"));
        }
        Ok(Self {
            identity: serde_json::from_str(identity)?,
            request: Request::New(request, tree, session),
        })
    }

    pub fn stop(identity: &str, request: &str) -> std::result::Result<Self, JsError> {
        let request: StopSession = serde_json::from_str(request)?;
        if !request.valid() {
            return Err(JsError::new("invalid stop request"));
        }
        Ok(Self {
            identity: serde_json::from_str(identity)?,
            request: Request::Stop(request),
        })
    }

    pub fn submit(identity: &str, request: &str) -> std::result::Result<Self, JsError> {
        let request: SubmitSession = serde_json::from_str(request)?;
        if !request.valid() {
            return Err(JsError::new("invalid submit request"));
        }
        Ok(Self {
            identity: serde_json::from_str(identity)?,
            request: Request::Submit(request),
        })
    }

    pub fn close_node(identity: &str, request: &str) -> std::result::Result<Self, JsError> {
        let request: CloseNode = serde_json::from_str(request)?;
        if !request.valid() {
            return Err(JsError::new("invalid close request"));
        }
        Ok(Self {
            identity: serde_json::from_str(identity)?,
            request: Request::Close(request),
        })
    }
}

/// Bind the Rust activation to one DO context. No operation repeats admission.
#[wasm_bindgen]
pub struct HomeActivation {
    database: DoDatabase,
    home: std::result::Result<Home, (u64, u64)>,
}

#[wasm_bindgen]
impl HomeActivation {
    #[wasm_bindgen(constructor)]
    pub fn new(host: Function, candidate_id: &str, now: i64) -> std::result::Result<Self, JsError> {
        let database = DoDatabase::new(host)?;
        let home = match Home::open(&database, candidate_id, now) {
            Ok(home) => Ok(home),
            Err(Error::Sql(SqlError::NewerRevision { stored, readable })) => {
                Err((stored, readable))
            }
            Err(error) => return Err(error.into()),
        };
        Ok(Self { database, home })
    }

    pub fn admission(&self) -> std::result::Result<String, JsError> {
        let result = match &self.home {
            Ok(home) => json!({
                "kind": "admitted",
                "revision": home.schema_revision().to_string(),
                "generation": home.generation().to_string(),
                "homeId": home.id(),
            }),
            Err((stored, readable)) => json!({
                "kind": "retry_later",
                "revision": stored.to_string(),
                "supportedRevision": readable.to_string(),
            }),
        };
        encode(&result)
    }

    pub fn is_owner(identity: &str, owner: &str, now: i64) -> std::result::Result<bool, JsError> {
        let identity: IngressIdentity = serde_json::from_str(identity)?;
        Ok(identity.is_owner(owner, now))
    }

    pub fn allows(&self, identity: &str, now: i64) -> std::result::Result<bool, JsError> {
        let identity = serde_json::from_str(identity)?;
        Ok(self.run(|home| home.allows(&identity, now))?)
    }

    pub fn principal_tag(principal: &str) -> String {
        digest_parts(&["home-socket", principal])
    }

    pub fn settings(&self) -> std::result::Result<String, JsError> {
        let settings = self.run(|home| home.settings())?;
        encode(&json!({"revision": settings.revision.to_string(), "document": settings.document}))
    }

    pub fn settings_at(&self, revision: u64) -> std::result::Result<String, JsError> {
        encode(&self.run(|home| home.settings_at(revision))?)
    }

    pub fn put_settings(&self, expected: &str, body: &str) -> std::result::Result<String, JsError> {
        let (Ok(expected), Ok(document)): (_, std::result::Result<HostedSettings, _>) =
            (expected.parse::<u64>(), serde_json::from_str(body))
        else {
            return encode(&json!({"kind":"invalid"}));
        };
        match self.run(|home| home.put_settings(expected, &document)) {
            Ok(SettingsUpdate::Updated { revision, removed }) => {
                encode(&json!({"kind":"updated","revision":revision.to_string(),"removed":removed}))
            }
            Ok(SettingsUpdate::Stale) => encode(&json!({"kind":"stale"})),
            Err(Error::Operation(_)) => encode(&json!({"kind":"invalid"})),
            Err(error) => Err(error.into()),
        }
    }

    pub fn runner_pin(&self, name: &str) -> std::result::Result<String, JsError> {
        encode(&self.run(|home| home.runner_pin(name))?)
    }

    pub fn apply_pair_proof(
        &self,
        name: &str,
        expected: &str,
        pin: &str,
    ) -> std::result::Result<bool, JsError> {
        let expected: Option<RunnerPin> = serde_json::from_str(expected)?;
        let pin: RunnerPin = serde_json::from_str(pin)?;
        Ok(self.run(|home| {
            home.apply_pairing_proof(
                PairingChange::Pair(name),
                expected.as_ref(),
                &PairingProof::Bound(pin),
            )
        })?)
    }

    pub fn directory(&self) -> std::result::Result<String, JsError> {
        encode(&self.run(|home| home.directory())?)
    }

    pub fn wire_input(
        &self,
        line: &str,
        hello: bool,
        binary: &str,
    ) -> std::result::Result<String, JsError> {
        let home = self
            .home
            .as_ref()
            .map_err(|_| JsError::new("home is not admitted"))?;
        encode(&if hello {
            wire::hello(home, line, binary)?
        } else {
            wire::dispatch(line)?
        })
    }

    pub fn wire_reply(id: u64, reply: &str) -> std::result::Result<String, JsError> {
        Ok(wire::reply(id, reply)?)
    }

    pub fn wire_list(&self, id: u64, filter: &str) -> std::result::Result<String, JsError> {
        Ok(wire::list(
            id,
            self.run(|home| home.directory())?,
            &serde_json::from_str(filter)?,
        )?)
    }

    pub fn wire_watch(&self, watch: &str) -> std::result::Result<String, JsError> {
        Ok(wire::watch(
            self.run(|home| home.directory())?,
            &serde_json::from_str(watch)?,
        )?)
    }

    pub fn wire_options(
        &self,
        id: u64,
        workspace: &str,
        now_secs: u64,
    ) -> std::result::Result<String, JsError> {
        let (settings, pins, directory) = self.run(|home| {
            Ok((
                home.settings()?.document,
                home.runner_pins()?,
                home.directory()?,
            ))
        })?;
        let probe: Option<wire::WorkspaceProbe> = serde_json::from_str(workspace)?;
        Ok(wire::options(
            id,
            settings.as_ref(),
            &pins,
            directory,
            probe.as_ref(),
            now_secs,
        )?)
    }

    pub fn wire_live(
        attachment: u64,
        seq: u64,
        deltas: &str,
    ) -> std::result::Result<String, JsError> {
        encode(&wire::live(attachment, seq, serde_json::from_str(deltas)?)?)
    }

    pub fn wire_live_text(
        attachment: u64,
        seq: u64,
        offset: u64,
        delta: &str,
    ) -> std::result::Result<String, JsError> {
        Ok(wire::live_text(
            attachment,
            seq,
            offset,
            serde_json::from_str(delta)?,
        )?)
    }

    pub fn wire_detached(attachment: u64) -> std::result::Result<String, JsError> {
        Ok(wire::detached(attachment)?)
    }

    pub fn wire_draft_accepted(
        attachment: u64,
        seq: u64,
        client_id: &str,
        draft: &str,
    ) -> std::result::Result<String, JsError> {
        Ok(wire::draft_accepted(
            attachment,
            seq,
            client_id.parse()?,
            draft,
        )?)
    }

    pub fn wire_status(
        id: u64,
        attachment: u64,
        baselines_sent: u64,
    ) -> std::result::Result<String, JsError> {
        encode(&wire::status(id, attachment, baselines_sent)?)
    }

    pub fn owns_tree(&self, id: &str) -> std::result::Result<bool, JsError> {
        Ok(self.run(|home| home.owns_tree(id))?)
    }

    pub fn project_directory(&self, frame: &str) -> std::result::Result<String, JsError> {
        let frame: DirectoryProjection = serde_json::from_str(frame)?;
        encode(&self.run(|home| home.project_directory(&frame))?)
    }

    pub fn reserve(
        &self,
        input: &HomeTreeRequest,
        now: i64,
    ) -> std::result::Result<String, JsError> {
        match &input.request {
            Request::New(request, tree, session) => encode(
                &self.run(|home| home.new_session(&input.identity, request, tree, session, now))?,
            ),
            Request::Stop(request) => {
                encode(&self.run(|home| home.stop_session(&input.identity, request, now))?)
            }
            Request::Submit(request) => {
                encode(&self.run(|home| home.submit_session(&input.identity, request, now))?)
            }
            Request::Close(request) => {
                encode(&self.run(|home| home.close_node(&input.identity, request, now))?)
            }
        }
    }

    pub fn pending_delivery(&self, dst: &str) -> std::result::Result<String, JsError> {
        let (batch, ack) = self.run(|home| {
            let protocol = home.protocol();
            Ok((protocol.pending(dst, 1)?, protocol.ack_watermark(dst)?))
        })?;
        encode(&json!({"batch":batch,"ack":ack}))
    }

    pub fn settle_delivery(&self, receipt: &str, now: i64) -> std::result::Result<String, JsError> {
        let receipt = serde_json::from_str(receipt)?;
        let (acknowledgement, invalid_applied) =
            self.run(|home| home.settle_delivery(&receipt, now))?;
        encode(&json!({
            "settled": acknowledgement == Acknowledgement::Settled,
            "invalid_applied": invalid_applied,
        }))
    }

    pub fn retry_delivery(
        &self,
        dst: &str,
        seq: i64,
        deadline: i64,
    ) -> std::result::Result<(), JsError> {
        self.run(|home| home.protocol().retry_at(dst, seq, deadline))?;
        Ok(())
    }

    pub fn due_deliveries(&self, now: i64) -> std::result::Result<String, JsError> {
        let timers = self.run(|home| home.protocol().due_timers(now, 32))?;
        let due: Vec<_> = timers
            .into_iter()
            .filter_map(|timer| match timer.effect {
                DueTimer::Redelivery { dst, .. } => Some(dst),
                DueTimer::Local { .. } => None,
            })
            .collect();
        encode(&due)
    }

    pub fn schedule_socket_expiry(
        &self,
        deadline: Option<i64>,
    ) -> std::result::Result<Option<i64>, JsError> {
        Ok(self.run(|home| home.schedule_socket_expiry(deadline))?)
    }
}

impl HomeActivation {
    fn run<T>(
        &self,
        operation: impl FnOnce(HomeTransaction<'_, DoTransaction<'_>>) -> Result<T>,
    ) -> Result<T> {
        let home = self
            .home
            .as_ref()
            .map_err(|_| Error::Protocol("home is not admitted"))?;
        self.database.transaction(|tx| operation(home.bind(tx)?))
    }
}

fn encode(value: &impl Serialize) -> std::result::Result<String, JsError> {
    Ok(serde_json::to_string(value)?)
}
