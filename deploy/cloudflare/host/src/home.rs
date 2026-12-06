use js_sys::Function;
use plakd_core::hosted::cloud::home::{
    DirectoryProjection, Home, HomeTransaction, IngressIdentity, NewSession, SettingsUpdate,
    StopSession,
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

    pub fn directory(&self) -> std::result::Result<String, JsError> {
        encode(&self.run(|home| home.directory())?)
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

    pub fn next_alarm(&self) -> std::result::Result<Option<i64>, JsError> {
        Ok(self.run(|home| home.protocol().next_alarm())?)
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
