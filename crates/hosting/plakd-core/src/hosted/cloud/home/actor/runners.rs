use std::collections::BTreeMap;

use futures_util::future::{Either, join_all, select};
use plakd_wire_types::machines::Readings;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::super::{PairingChange, PairingProof, RunnerPin};
use super::{HomeActor, HomePlatform, HomeResponse, IngressIdentity, Result};
use crate::hosted::cloud::runner::{
    Expected, RunnerRoute, channel,
    directories::{self, Directories, DirectoryQuery},
    pairing::prove_pairing,
    workspace::{self, WorkspaceVerdict},
};

/// Last non-secret machine load sample reported by the relay.
#[derive(Deserialize, Serialize)]
pub struct RunnerLoad {
    /// Running jobs.
    pub jobs: Option<u64>,
    /// One-minute average.
    pub load1: Option<f64>,
    /// Bytes in use.
    pub mem_used: Option<u64>,
    /// Total bytes.
    pub mem_total: Option<u64>,
    /// Unix milliseconds at the relay.
    pub sampled_at: i64,
    /// The runner's last readings of once a minute, for `/api/machines`. A
    /// runner or relay without them, or readings this build cannot decode,
    /// leave none.
    #[serde(default, skip_serializing, deserialize_with = "readings")]
    pub readings: Option<Readings>,
}

fn readings<'de, D: serde::Deserializer<'de>>(
    value: D,
) -> std::result::Result<Option<Readings>, D::Error> {
    Ok(serde_json::from_value(Value::deserialize(value)?).ok())
}

/// A successful relay probe. A failed probe is unknown, not offline.
#[derive(Deserialize, Serialize)]
pub struct RunnerRelayStatus {
    /// Whether the runner leg is connected.
    pub online: bool,
    /// Open hosted channels.
    pub channels: u64,
    /// Advertised capacity when available.
    pub channel_cap: Option<u64>,
    /// Last reported machine load.
    pub load: Option<RunnerLoad>,
}

impl RunnerRelayStatus {
    /// The namespace key and route of a relay that names this exact pin.
    #[must_use]
    pub fn route(relay: &str, home: &str, machine: &str) -> Option<(String, String)> {
        let (deployment, hash, path) = channel::route(relay, home)?;
        (!home.is_empty()
            && hash == crate::hosted::cloud::runner::hex(&Sha256::digest(machine.as_bytes())))
        .then(|| (format!("{deployment}/{hash}"), path))
    }

    /// Decode a RunnerLink reply. Absence of a cap or load is supported;
    /// malformed or missing online evidence is never treated as offline.
    #[must_use]
    pub fn read(raw: &str) -> Option<Self> {
        const SAFE: u64 = 9_007_199_254_740_991;
        let mut reply: Value = serde_json::from_str(raw).ok()?;
        if !reply["online"].as_bool()? {
            return Some(Self {
                online: false,
                channels: 0,
                channel_cap: None,
                load: None,
            });
        }
        Some(Self {
            online: true,
            channels: reply["channels"].as_u64().filter(|n| *n <= SAFE)?,
            channel_cap: reply["cap"].as_u64().filter(|n| (1..=SAFE).contains(n)),
            load: serde_json::from_value(reply["load"].take()).ok(),
        })
    }
}

#[derive(Serialize)]
pub(super) struct RunnerRow {
    pub(super) name: String,
    pub(super) runner_id: String,
    pub(super) online: Option<bool>,
    channels: u64,
    channel_cap: Option<u64>,
    load: Option<RunnerLoad>,
    pub(super) roots: Option<Vec<String>>,
}

impl<P: HomePlatform> HomeActor<P> {
    pub(super) fn route(&self, name: &str, machine: &str) -> Option<RunnerRoute> {
        let config = self.host().runner_config()?;
        if !config.paired(name, machine)
            || self.run(|tx| tx.runner_pin(name)).ok()??.machine != machine
        {
            return None;
        }
        config.route(
            self.host().runner_opener()?,
            self.host().runner_version(),
            name,
        )
    }

    pub(super) fn expected(&self, route: &RunnerRoute) -> Expected {
        route.expected(format!("home:{}", self.host().random_id()))
    }

    pub(super) async fn placement(
        &self,
        name: &str,
        machine: &str,
        path: &str,
    ) -> WorkspaceVerdict {
        let Some(route) = self.route(name, machine) else {
            return WorkspaceVerdict::Unchecked;
        };
        workspace::validate(route.host.as_ref(), self.expected(&route), path)
            .await
            .unwrap_or(WorkspaceVerdict::Unchecked)
    }

    /// Map aliases still routed to their paired machine to that machine id.
    pub fn paired_runners(&self) -> Result<BTreeMap<String, String>> {
        let config = self.host().runner_config();
        Ok(self
            .run(|tx| tx.runner_pins())?
            .into_iter()
            .filter(|(name, pin)| {
                config
                    .as_ref()
                    .is_some_and(|c| c.paired(name, &pin.machine))
            })
            .map(|(name, pin)| (name, pin.machine))
            .collect())
    }

    /// What the relay says of a paired machine, or none when it cannot say.
    pub(super) async fn presence(&self, name: &str, machine: &str) -> Option<RunnerRelayStatus> {
        let probe = self.host().runner_presence_query(name, machine);
        match select(probe, self.host().sleep(2_000)).await {
            Either::Left((status, _)) => status,
            Either::Right(_) => None,
        }
    }

    pub(super) async fn runner_rows(&self) -> Result<Vec<RunnerRow>> {
        let (pins, mut known) = self.run(|tx| Ok((tx.runner_pins()?, tx.runner_roots()?)))?;
        let probes = pins.into_iter().map(|(name, pin)| {
            let roots = known
                .remove(&name)
                .filter(|r| r.machine == pin.machine)
                .map(|r| r.roots);
            async move {
                let status = self.presence(&name, &pin.machine).await;
                let online = status.as_ref().map(|s| s.online);
                let live = status.filter(|s| s.online);
                RunnerRow {
                    name,
                    runner_id: pin.machine,
                    online,
                    channels: live.as_ref().map_or(0, |s| s.channels),
                    channel_cap: live.as_ref().and_then(|s| s.channel_cap),
                    load: live.and_then(|s| s.load),
                    roots,
                }
            }
        });
        Ok(join_all(probes).await)
    }

    pub(super) async fn runner_directories(
        &self,
        name: &str,
        body: Option<&str>,
    ) -> Result<HomeResponse> {
        #[derive(Serialize)]
        struct DirectoryResponse<'a> {
            runner: &'a str,
            #[serde(flatten)]
            listing: directories::DirectoryListing,
            #[serde(flatten)]
            outcome: Value,
        }
        let Some(text) = body else {
            return Ok(HomeResponse::empty(400));
        };
        let Some(pin) = self.run(|tx| tx.runner_pin(name))? else {
            return Ok(HomeResponse::empty(404));
        };
        let Some(query) = DirectoryQuery::parse(text) else {
            return Ok(HomeResponse::empty(400));
        };
        let listing = match self.route(name, &pin.machine) {
            Some(route) => {
                directories::list_directories(route.host.as_ref(), self.expected(&route), &query)
                    .await
                    .ok()
            }
            None => None,
        };
        let mut listing_body = directories::DirectoryListing::default();
        let outcome = match listing {
            Some(Directories::Listed(list)) => {
                let _ = self.run(|tx| tx.set_runner_roots(name, &pin.machine, &list.roots));
                listing_body = list;
                json!({})
            }
            Some(Directories::Refused { reason }) => json!({"refused":reason}),
            Some(Directories::Unsupported) => json!({"unsupported":true}),
            None => json!({"unavailable":true}),
        };
        HomeResponse::encoded(
            200,
            &DirectoryResponse {
                runner: name,
                listing: listing_body,
                outcome,
            },
        )
    }

    pub(super) async fn pair_runner(
        &self,
        identity: &IngressIdentity,
        name: &str,
        body: Option<&str>,
    ) -> Result<HomeResponse> {
        #[derive(Deserialize)]
        struct Candidate {
            relay: String,
            runner_key: String,
        }
        let (Some((home, key)), Some(opener)) =
            (self.host().pairing_endpoint(), self.host().runner_opener())
        else {
            return Ok(HomeResponse::Unsupported);
        };
        let Some(input) = body
            .and_then(|s| serde_json::from_str::<Candidate>(s).ok())
            .filter(|c| !c.relay.is_empty() && !c.runner_key.is_empty())
        else {
            return Ok(HomeResponse::empty(400));
        };
        let expected = self.run(|tx| tx.runner_pin(name))?;
        let proved = match prove_pairing(
            opener,
            home.into(),
            self.home.id().into(),
            self.host().runner_version(),
            key,
            &input.relay,
            &input.runner_key,
        )
        .await
        {
            Ok(p) => p,
            Err(e) => return Ok(HomeResponse::json(422, json!({"error":e.to_string()}))),
        };
        if !self.owner(identity) {
            return Ok(HomeResponse::Refused);
        }
        let pin = RunnerPin {
            machine: proved.pin.machine.clone(),
            runner_key: proved.pin.runner_key.clone(),
            host_key: proved.pin.host_key.clone(),
        };
        if !self.run(|tx| {
            tx.apply_pairing_proof(
                PairingChange::Pair(name),
                expected.as_ref(),
                &PairingProof::Bound(pin),
            )
        })? {
            return Ok(HomeResponse::empty(409));
        }
        Ok(HomeResponse::json(200, json!(proved)))
    }

    pub(super) fn unpair_runner(&self, name: &str) -> Result<HomeResponse> {
        self.run(|tx| {
            let Some(pin) = tx.runner_pin(name)? else {
                return Ok(HomeResponse::empty(404));
            };
            let removed = !tx.runner_has_live_sessions(name)?
                && tx.apply_pairing_proof(
                    PairingChange::Unpair(name),
                    Some(&pin),
                    &PairingProof::TerminalJobs(pin.clone()),
                )?;
            Ok(HomeResponse::empty(if removed { 204 } else { 409 }))
        })
    }

    pub(super) fn stage_runner_pin(&self, name: &str, body: Option<&str>) -> Result<HomeResponse> {
        if !self.host().test_hooks_enabled() {
            return Ok(HomeResponse::empty(404));
        }
        let Some(pin) = body.and_then(|s| serde_json::from_str::<RunnerPin>(s).ok()) else {
            return Ok(HomeResponse::empty(400));
        };
        if !(1..=128).contains(&pin.machine.len())
            || !pin
                .machine
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
        {
            return Ok(HomeResponse::empty(400));
        }
        self.run(|tx| {
            tx.apply_pairing_proof(PairingChange::Pair(name), None, &PairingProof::Bound(pin))
        })?;
        Ok(HomeResponse::empty(204))
    }
}
