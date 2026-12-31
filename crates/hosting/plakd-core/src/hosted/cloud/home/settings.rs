use std::collections::BTreeMap;

use plakd_wire_types::HostedSettings;
use serde::{Deserialize, Serialize};

use super::super::sql::Bind::{Null, Text, U64};
use super::super::sql::Sql;
use super::super::{Error, Result};
use super::{HomeTransaction, IngressIdentity};
use crate::hosted::line_settings::admit_hosted_settings;

/// Home runner-roots table added in schema revision 6.
pub(super) const V6_SCHEMA: &[(&str, &str)] = &[(
    "home_runner_roots",
    "CREATE TABLE home_runner_roots(name TEXT PRIMARY KEY, machine TEXT NOT NULL, roots TEXT NOT NULL) WITHOUT ROWID",
)];

/// Maximum rows loaded into memory per keyset-paginated batch during the
/// schema revision 8 settings normalization.
const MIGRATE_V8_BATCH_SIZE: usize = 16;

/// Schema revision 8 migration: strips removed external-agent fields and the
/// removed `amp` pack exposure key from every persisted `home_settings` JSON
/// row so stores upgraded from revision 6 or 7 deserialize under strict
/// `HostedLineTools` / `HostedTemplateTools` decoding.
///
/// Iterates in keyset-paginated batches inside the caller's admission
/// transaction to bound memory on Workers, and fails closed on malformed JSON
/// rather than advancing `schema_revision` over unmigrated rows.
pub(super) fn migrate_v8_strip_external_agents(tx: &impl Sql) -> Result<()> {
    let mut cursor: Option<u64> = None;
    loop {
        let mut batch = Vec::with_capacity(MIGRATE_V8_BATCH_SIZE);
        match cursor {
            None => tx.visit(
                "SELECT revision, document FROM home_settings ORDER BY revision ASC LIMIT 16",
                &[],
                |row| {
                    batch.push((row.u64(0)?, row.text(1)?.to_owned()));
                    Ok(())
                },
            )?,
            Some(last) => tx.visit(
                "SELECT revision, document FROM home_settings WHERE revision > ?1 ORDER BY revision ASC LIMIT 16",
                &[U64(last)],
                |row| {
                    batch.push((row.u64(0)?, row.text(1)?.to_owned()));
                    Ok(())
                },
            )?,
        }
        if batch.is_empty() {
            break;
        }
        for (revision, document) in &batch {
            if let Some(updated) = strip_legacy_external_agents_json(document)? {
                tx.run(
                    "UPDATE home_settings SET document=?1 WHERE revision=?2",
                    &[Text(&updated), U64(*revision)],
                )?;
            }
        }
        let fetched = batch.len();
        cursor = batch.last().map(|(revision, _)| *revision);
        if fetched < MIGRATE_V8_BATCH_SIZE {
            break;
        }
    }
    Ok(())
}

/// Decodes an internal `Home.settingsAt` RPC reply (`null` or a settings JSON
/// document), tolerating only the four retired built-in Amp keys
/// (`line_tools.root_external_agents`, `line_tools.external_agent_default_mode`,
/// `line_tools.templates.*.external_agents`, and
/// `line_tools.templates.*.exposure.amp`) during mixed-version Cloudflare
/// deferred Durable Object rollouts while a rev-7 Home serves a newer Line.
///
/// External HTTP `PUT /api/settings` and `PUT /admin/settings` must never call
/// this helper; they decode strictly into [`HostedSettings`].
///
/// # Errors
/// Returns a JSON error if `reply` is malformed or contains any unknown field
/// other than the retired built-in Amp keys.
pub fn decode_internal_settings(
    reply: &str,
) -> std::result::Result<Option<HostedSettings>, serde_json::Error> {
    match serde_json::from_str::<Option<HostedSettings>>(reply) {
        Ok(Some(mut settings)) => {
            if let Some(tools) = &mut settings.line_tools {
                for template in tools.templates.values_mut() {
                    template.exposure.remove("amp");
                }
            }
            Ok(Some(settings))
        }
        Ok(None) => Ok(None),
        Err(original) => {
            let Ok(Some(normalized)) = strip_legacy_external_agents_json(reply) else {
                return Err(original);
            };
            serde_json::from_str::<HostedSettings>(&normalized).map(Some)
        }
    }
}

/// Lossless JSON tree used only by the rev-8 settings scrubber and internal
/// `settingsAt` compatibility decoder. Unlike `serde_json::Value`, it never
/// special-cases `$serde_json::private::RawValue` keys when the workspace
/// enables `serde_json/raw_value`, and preserves object key order.
enum JsonNode {
    Null,
    Bool(bool),
    Int(i64),
    Uint(u64),
    Float(f64),
    Str(String),
    Array(Vec<Self>),
    Object(Vec<(String, Self)>),
}

impl Serialize for JsonNode {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::Null => serializer.serialize_unit(),
            Self::Bool(value) => serializer.serialize_bool(*value),
            Self::Int(value) => serializer.serialize_i64(*value),
            Self::Uint(value) => serializer.serialize_u64(*value),
            Self::Float(value) => serializer.serialize_f64(*value),
            Self::Str(value) => serializer.serialize_str(value),
            Self::Array(items) => {
                use serde::ser::SerializeSeq as _;
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(item)?;
                }
                seq.end()
            }
            Self::Object(entries) => {
                use serde::ser::SerializeMap as _;
                let mut map = serializer.serialize_map(Some(entries.len()))?;
                for (key, value) in entries {
                    map.serialize_entry(key, value)?;
                }
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for JsonNode {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = JsonNode;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("any valid JSON value")
            }

            fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(JsonNode::Null)
            }

            fn visit_bool<E>(self, value: bool) -> std::result::Result<Self::Value, E> {
                Ok(JsonNode::Bool(value))
            }

            fn visit_i64<E>(self, value: i64) -> std::result::Result<Self::Value, E> {
                Ok(JsonNode::Int(value))
            }

            fn visit_u64<E>(self, value: u64) -> std::result::Result<Self::Value, E> {
                Ok(JsonNode::Uint(value))
            }

            fn visit_f64<E>(self, value: f64) -> std::result::Result<Self::Value, E> {
                Ok(JsonNode::Float(value))
            }

            fn visit_str<E>(self, value: &str) -> std::result::Result<Self::Value, E> {
                Ok(JsonNode::Str(value.to_owned()))
            }

            fn visit_string<E>(self, value: String) -> std::result::Result<Self::Value, E> {
                Ok(JsonNode::Str(value))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element()? {
                    items.push(item);
                }
                Ok(JsonNode::Array(items))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut entries = Vec::new();
                while let Some((key, value)) = map.next_entry()? {
                    entries.push((key, value));
                }
                Ok(JsonNode::Object(entries))
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

fn retain_without(entries: &mut Vec<(String, JsonNode)>, key: &str) -> bool {
    let before = entries.len();
    entries.retain(|(existing, _)| existing != key);
    entries.len() != before
}

fn ensure_unique_keys(
    entries: &[(String, JsonNode)],
    context: &str,
) -> std::result::Result<(), serde_json::Error> {
    use serde::de::Error as _;

    let mut seen = std::collections::BTreeSet::new();
    for (key, _) in entries {
        if !seen.insert(key.as_str()) {
            return Err(serde_json::Error::custom(format!(
                "duplicate key `{key}` in {context}"
            )));
        }
    }
    Ok(())
}

/// Strips only the retired built-in Amp keys from a persisted `home_settings`
/// JSON object using [`JsonNode`] so unrelated fields (including arbitrary
/// header maps) are preserved verbatim without `serde_json::Value` raw-value
/// mangling. Returns `Ok(None)` when the document contains none of those keys.
fn strip_legacy_external_agents_json(
    document: &str,
) -> std::result::Result<Option<String>, serde_json::Error> {
    use serde::de::Error as _;

    let mut node: JsonNode = serde_json::from_str(document)?;
    let JsonNode::Object(ref mut root) = node else {
        return Err(serde_json::Error::custom(
            "home_settings document must be a JSON object",
        ));
    };
    ensure_unique_keys(root, "home_settings")?;
    let mut changed = false;
    if let Some((_, line_tools_val)) = root.iter_mut().find(|(key, _)| key == "line_tools")
        && !matches!(line_tools_val, JsonNode::Null)
    {
        let JsonNode::Object(line_tools) = line_tools_val else {
            return Err(serde_json::Error::custom(
                "line_tools must be a JSON object",
            ));
        };
        ensure_unique_keys(line_tools, "line_tools")?;
        changed |= retain_without(line_tools, "root_external_agents");
        changed |= retain_without(line_tools, "external_agent_default_mode");
        if let Some((_, templates_val)) = line_tools.iter_mut().find(|(key, _)| key == "templates")
        {
            let JsonNode::Object(templates) = templates_val else {
                return Err(serde_json::Error::custom(
                    "line_tools.templates must be a JSON object",
                ));
            };
            ensure_unique_keys(templates, "line_tools.templates")?;
            for (_, template_val) in templates.iter_mut() {
                let JsonNode::Object(template) = template_val else {
                    return Err(serde_json::Error::custom(
                        "line_tools template entry must be a JSON object",
                    ));
                };
                ensure_unique_keys(template, "line_tools template entry")?;
                changed |= retain_without(template, "external_agents");
                let mut remove_empty_exposure = false;
                if let Some((_, exposure_val)) =
                    template.iter_mut().find(|(key, _)| key == "exposure")
                {
                    let JsonNode::Object(exposure) = exposure_val else {
                        return Err(serde_json::Error::custom(
                            "line_tools template exposure must be a JSON object",
                        ));
                    };
                    ensure_unique_keys(exposure, "line_tools template exposure")?;
                    if retain_without(exposure, "amp") {
                        changed = true;
                        if exposure.is_empty() {
                            remove_empty_exposure = true;
                        }
                    }
                }
                if remove_empty_exposure {
                    retain_without(template, "exposure");
                }
            }
        }
    }
    if !changed {
        return Ok(None);
    }
    serde_json::to_string(&node).map(Some)
}

/// Maximum encoded bytes kept for one runner's cached roots list.
const MAX_RUNNER_ROOTS_BYTES: usize = 64 * 1024;

/// The workspace roots a paired runner last reported on its current machine.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RunnerRoots {
    /// Stable machine identity that reported `roots`.
    pub machine: String,
    /// Workspace root paths reported by the runner's directory listing.
    pub roots: Vec<String>,
}

/// The mutable settings version is independent of the document codec revision.
#[derive(Debug, Serialize)]
pub struct SettingsSnapshot {
    /// Current CAS revision (zero until the first push).
    pub revision: u64,
    /// Resolved W11 settings, if configured.
    pub document: Option<HostedSettings>,
}

impl SettingsSnapshot {
    pub(super) fn allows(&self, identity: &IngressIdentity, now_ms: i64) -> bool {
        identity.valid_at(now_ms)
            && self
                .document
                .as_ref()
                .is_some_and(|settings| settings.principals.contains(&identity.principal))
    }
}

/// Socket closure happens synchronously after SQL commits, never in a transaction.
pub trait SocketRegistry {
    /// Close every socket admitted under this principal.
    fn close_principal(&self, principal: &str);
}

/// Result of a settings compare-and-set.
#[derive(Debug)]
pub enum SettingsUpdate {
    /// The expected revision did not match; nothing changed.
    Stale,
    /// Settings were published.
    Updated {
        /// Published CAS revision.
        revision: u64,
        /// Principals to revoke once SQL commits.
        removed: Vec<String>,
    },
}

impl SettingsUpdate {
    /// Close only the principals removed by a committed update.
    pub fn revoke(&self, sockets: &impl SocketRegistry) {
        if let Self::Updated { removed, .. } = self {
            for principal in removed {
                sockets.close_principal(principal);
            }
        }
    }
}

/// Public runner identity and endpoint keys attested by the §2.9 edge bind.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RunnerPin {
    /// The proven runner's stable identity.
    pub machine: String,
    /// Public runner endpoint key.
    pub runner_key: String,
    /// Public host endpoint key the runner consented to.
    pub host_key: String,
}

/// Requested runner operation. Admin starts proof acquisition; it cannot make proof.
#[derive(Clone, Copy, Debug)]
pub enum PairingChange<'a> {
    /// Save a proven pin under this configured runner alias.
    Pair(&'a str),
    /// Remove the pairing after terminal-job proof for this runner alias.
    Unpair(&'a str),
}

/// Output of the trusted pairing hook, not an admin DTO. Unpair evidence
/// must cover all retained jobs for the pin being removed.
#[derive(Debug)]
pub enum PairingProof {
    /// A proven authenticated edge bind for the exact pin.
    Bound(RunnerPin),
    /// Evidence that no jobs remain live on the exact pin.
    TerminalJobs(RunnerPin),
}

/// One session with an agent on a machine.
pub(super) struct MachineSession {
    pub(super) tree: String,
    pub(super) session: String,
    pub(super) working: bool,
}

impl<S: Sql> HomeTransaction<'_, S> {
    /// Owner inspection must work even when a previous settings codec is obsolete.
    pub fn stored_settings(&self) -> Result<(u64, Option<String>)> {
        Ok(self
            .object
            .sql()
            .optional(
                "SELECT revision,document FROM home_settings ORDER BY revision DESC LIMIT 1",
                &[],
                |row| Ok((row.u64(0)?, Some(row.text(1)?.to_owned()))),
            )?
            .unwrap_or_default())
    }

    /// Read the settings snapshot; the unconfigured home starts at revision 0.
    pub fn settings(&self) -> Result<SettingsSnapshot> {
        let (revision, document) = self.stored_settings()?;
        Ok(SettingsSnapshot {
            revision,
            document: document.as_deref().map(serde_json::from_str).transpose()?,
        })
    }

    /// Read the immutable settings revision selected by an admitted Tree.
    pub fn settings_at(&self, revision: u64) -> Result<Option<HostedSettings>> {
        let document = self.object.sql().optional(
            "SELECT document FROM home_settings WHERE revision=?1",
            &[U64(revision)],
            |row| Ok(row.text(0)?.to_owned()),
        )?;
        document
            .map(|document| serde_json::from_str(&document).map_err(Error::from))
            .transpose()
    }

    /// Recheck admission against the latest allowlist, not a socket's old snapshot.
    pub fn allows(&self, identity: &IngressIdentity, now_ms: i64) -> Result<bool> {
        Ok(self.settings()?.allows(identity, now_ms))
    }

    /// A settings push contains exactly the W11 document and never carries runner
    /// pins. Its strict decoder refuses any attempted inline pin mutation.
    pub fn put_settings(&self, expected: u64, document: &HostedSettings) -> Result<SettingsUpdate> {
        let tx = self.object.sql();
        let current = tx.optional(
            "SELECT revision FROM home_settings ORDER BY revision DESC LIMIT 1",
            &[],
            |row| row.u64(0),
        )?;
        if current.unwrap_or_default() != expected {
            return Ok(SettingsUpdate::Stale);
        }
        admit_hosted_settings(document).map_err(|error| Error::Operation(Box::new(error)))?;
        let revision = expected.checked_add(1).ok_or(Error::CounterExhausted)?;
        // An owner can replace obsolete template spellings. Only the old
        // allowlist matters for closing sockets after commit.
        let mut removed = Vec::new();
        tx.visit(
            "SELECT p.value FROM home_settings s, json_each(s.document,'$.principals') p
             WHERE s.revision=?1",
            &[U64(expected)],
            |row| {
                let principal = row.text(0)?.to_owned();
                if !document.principals.contains(&principal) {
                    removed.push(principal);
                }
                Ok(())
            },
        )?;
        tx.run(
            "INSERT INTO home_settings VALUES(?1,?2)",
            &[U64(revision), Text(&serde_json::to_string(document)?)],
        )?;
        // Leave a queued or created tree's exact revision available to its lines.
        super::lifecycle::prune_settings(tx)?;
        // Saving settings is the manual refresh of the lines' MCP listings.
        self.forget_mcp_listings()?;
        Ok(SettingsUpdate::Updated { revision, removed })
    }

    /// Read a runner's current proof-owned public pin.
    pub fn runner_pin(&self, name: &str) -> Result<Option<RunnerPin>> {
        let pin = self.object.sql().optional(
            "SELECT pin FROM home_runner_pin WHERE name=?1",
            &[Text(name)],
            |row| Ok(row.text(0)?.to_owned()),
        )?;
        pin.map(|document| serde_json::from_str(&document).map_err(Error::from))
            .transpose()
    }

    /// List all proven runner pins ordered by alias name.
    pub fn runner_pins(&self) -> Result<Vec<(String, RunnerPin)>> {
        let mut pins = Vec::new();
        self.object.sql().visit(
            "SELECT name,pin FROM home_runner_pin ORDER BY name ASC",
            &[],
            |row| {
                let name = row.text(0)?.to_owned();
                let document = row.text(1)?.to_owned();
                pins.push((name, document));
                Ok(())
            },
        )?;
        pins.into_iter()
            .map(|(name, document)| {
                let pin: RunnerPin = serde_json::from_str(&document)?;
                Ok((name, pin))
            })
            .collect()
    }

    /// Whether a session placed on runner `name`, or with an open child
    /// placed on it (by the stable runner id its pin proves), has a running
    /// turn or an undelivered Home request. Without such a session, the
    /// runner's pin is the hosted terminal-job evidence for an unpair; idle
    /// sessions keep their placement, and new sessions need a new pin.
    ///
    /// # Errors
    /// Returns an error if SQL fails.
    pub fn runner_has_live_sessions(&self, name: &str) -> Result<bool> {
        let machine = self.runner_pin(name)?.map(|pin| pin.machine);
        Ok(self
            .object
            .sql()
            .optional(
                "SELECT tree FROM home_directory WHERE row IS NOT NULL
                 AND (json_extract(row,'$.runner.name')=?1
                   OR EXISTS (SELECT 1 FROM json_each(row,'$.remote_runners') WHERE value=?2))
                 AND (json_extract(row,'$.busy')=1
                   OR EXISTS (SELECT 1 FROM object_protocol_outbox WHERE dst=home_directory.tree))
                 LIMIT 1",
                &[Text(name), machine.as_deref().map_or(Null, Text)],
                |_| Ok(()),
            )?
            .is_some())
    }

    /// The sessions with an agent on `machine`, those at work there first. A
    /// row stored before the tree named its working machines counts for the
    /// session's own.
    ///
    /// # Errors
    /// Returns an error if SQL fails.
    pub(super) fn machine_sessions(&self, machine: &str) -> Result<Vec<MachineSession>> {
        let mut sessions = Vec::new();
        self.object.sql().visit(
            "SELECT substr(tree,6),json_extract(row,'$.session'),
             CAST(CASE WHEN json_type(row,'$.working_runners') IS NULL
               THEN coalesce(json_extract(row,'$.busy')=1
                 AND json_extract(row,'$.runner.runner_id')=?1,0)
               ELSE EXISTS (SELECT 1 FROM json_each(row,'$.working_runners') WHERE value=?1)
             END AS TEXT) AS working
             FROM home_directory WHERE row IS NOT NULL
             AND json_extract(row,'$.session') IS NOT NULL
             AND (json_extract(row,'$.runner.runner_id')=?1
               OR EXISTS (SELECT 1 FROM json_each(row,'$.remote_runners') WHERE value=?1))
             ORDER BY working DESC, json_extract(row,'$.updated_at') DESC",
            &[Text(machine)],
            |row| {
                sessions.push(MachineSession {
                    tree: row.text(0)?.to_owned(),
                    session: row.text(1)?.to_owned(),
                    working: row.text(2)? == "1",
                });
                Ok(())
            },
        )?;
        Ok(sessions)
    }

    /// The lines of any session whose work on `account` has not started. A row
    /// stored before the tree named them has none.
    ///
    /// # Errors
    /// Returns an error if SQL fails.
    pub(super) fn unstarted_lines(&self, account: &str) -> Result<Vec<String>> {
        let mut lines = Vec::new();
        self.object.sql().visit(
            "SELECT json_extract(value,'$.line')
             FROM home_directory, json_each(row,'$.unstarted')
             WHERE row IS NOT NULL AND json_extract(value,'$.account')=?1",
            &[Text(account)],
            |row| {
                lines.push(row.text(0)?.to_owned());
                Ok(())
            },
        )?;
        Ok(lines)
    }

    /// Settle the operation only with the corresponding proof, and only if the
    /// pin still matches the one observed when proof acquisition began.
    pub fn apply_pairing_proof(
        &self,
        change: PairingChange<'_>,
        expected: Option<&RunnerPin>,
        proof: &PairingProof,
    ) -> Result<bool> {
        let name = match change {
            PairingChange::Pair(name) | PairingChange::Unpair(name) => name,
        };
        if self.runner_pin(name)?.as_ref() != expected {
            return Ok(false);
        }
        match (change, proof) {
            (PairingChange::Pair(_), PairingProof::Bound(pin)) => {
                // A different pin needs an explicit unpair (with its terminal evidence).
                if let Some(current) = expected {
                    return Ok(current == pin);
                }
                return Ok(self.object.sql().run(
                    "INSERT INTO home_runner_pin VALUES(?1,?2,?3) ON CONFLICT(machine) DO NOTHING",
                    &[
                        Text(name),
                        Text(&pin.machine),
                        Text(&serde_json::to_string(pin)?),
                    ],
                )? == 1);
            }
            (PairingChange::Unpair(_), PairingProof::TerminalJobs(pin))
                if expected == Some(pin) =>
            {
                self.object
                    .sql()
                    .run("DELETE FROM home_runner_pin WHERE name=?1", &[Text(name)])?;
                self.object
                    .sql()
                    .run("DELETE FROM home_runner_roots WHERE name=?1", &[Text(name)])?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Reads the last reported workspace roots for each runner, keyed by runner alias.
    pub fn runner_roots(&self) -> Result<BTreeMap<String, RunnerRoots>> {
        let mut rows = Vec::new();
        self.object.sql().visit(
            "SELECT name,machine,roots FROM home_runner_roots ORDER BY name ASC",
            &[],
            |row| {
                rows.push((
                    row.text(0)?.to_owned(),
                    row.text(1)?.to_owned(),
                    row.text(2)?.to_owned(),
                ));
                Ok(())
            },
        )?;
        let mut out = BTreeMap::new();
        for (name, machine, encoded) in rows {
            let roots: Vec<String> = serde_json::from_str(&encoded)?;
            out.insert(name, RunnerRoots { machine, roots });
        }
        Ok(out)
    }

    /// Records `roots` last reported by runner `name` on `machine` when that
    /// runner is still paired with `machine` and the stored roots differ.
    /// Returns `true` if a row was inserted or updated.
    pub fn set_runner_roots(&self, name: &str, machine: &str, roots: &[String]) -> Result<bool> {
        if name.is_empty() || name.len() > 128 || machine.is_empty() || machine.len() > 128 {
            return Err(Error::Protocol("malformed runner roots identity"));
        }
        let encoded = serde_json::to_string(roots)?;
        if encoded.len() > MAX_RUNNER_ROOTS_BYTES {
            return Err(Error::Protocol("runner roots exceed bound"));
        }
        let changed = self.object.sql().run(
            "INSERT INTO home_runner_roots(name,machine,roots)
             SELECT ?1,?2,?3
             WHERE EXISTS (SELECT 1 FROM home_runner_pin WHERE name=?1 AND machine=?2)
             ON CONFLICT(name) DO UPDATE SET machine=excluded.machine,roots=excluded.roots
             WHERE home_runner_roots.machine<>excluded.machine
                OR home_runner_roots.roots<>excluded.roots",
            &[Text(name), Text(machine), Text(&encoded)],
        )?;
        Ok(changed != 0)
    }
}
