//! Portable settled sessions, one unchanged admin export per directory row.
mod files;
use crate::{Connection, Error, Host, Result, routes, transport};
use plakd_wire_types::{session_export::Envelope, wire::SessionActivity};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const SETTINGS: &str = "/admin/settings";
const VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    version: u32,
    exported_at: u64,
    host_url: String,
    pub settings_present: bool,
    settings_etag: String,
    settings_sha256: String,
    pub sessions: Vec<Entry>,
    pub skipped_busy: Vec<String>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub id: String,
    title: Option<String>,
    archived: bool,
    sha256: String,
}

// Use the client's existing ring-backed SHA-256 provider, not a second
// implementation. Only the digest is used; there is no TLS transcript.
fn digest(bytes: &[u8]) -> Result<String> {
    let suite = rustls::crypto::ring::cipher_suite::TLS13_AES_128_GCM_SHA256
        .tls13()
        .ok_or_else(|| Error::Protocol("SHA-256 unavailable".into()))?;
    let mut hex = String::with_capacity(64);
    for byte in suite.common.hash_provider.hash(bytes).as_ref() {
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

fn valid_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}
fn check_id(seen: &mut BTreeSet<String>, id: &str) -> Result<()> {
    if !valid_id(id) || !seen.insert(id.to_ascii_lowercase()) {
        return Err(Error::Config(
            "invalid or duplicate archive session ID".into(),
        ));
    }
    Ok(())
}
fn settings_present(body: &[u8]) -> Result<bool> {
    match serde_json::from_slice(body) {
        Ok(Value::Null) => Ok(false),
        Ok(Value::Object(fields)) => Ok(!fields.is_empty()),
        _ => Err(Error::Config("invalid settings document".into())),
    }
}
fn http_error(path: &str, status: u16) -> Error {
    Error::Http {
        status,
        path: path.to_owned(),
        body: String::new(),
    }
}
// Never display a response body: an admin error can quote a submitted document.
fn redacted(mut error: Error) -> Error {
    if let Error::Http { body, .. } = &mut error {
        body.clear();
    }
    error
}
async fn settings(host: &Host) -> Result<(String, Vec<u8>)> {
    let reply = transport::admin(host, "GET", SETTINGS, None).await?;
    if reply.status != 200 {
        return Err(http_error(SETTINGS, reply.status));
    }
    let etag = reply
        .etag
        .filter(|s| valid_etag(s))
        .ok_or_else(|| Error::Protocol("missing or invalid settings ETag".into()))?;
    Ok((etag, reply.body))
}
fn valid_etag(s: &str) -> bool {
    s.strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .is_some_and(|v| v.parse::<u64>().is_ok_and(|n| n.to_string() == v))
}
fn session_file(id: &str) -> String {
    format!("sessions/{id}.json")
}
fn envelope(bytes: &[u8]) -> Result<Envelope> {
    Envelope::read(bytes)
        .ok()
        .filter(Envelope::admitted)
        .ok_or_else(|| Error::Config("unsupported session export envelope".into()))
}
fn busy(ids: &[String]) -> Error {
    Error::Config(format!(
        "busy sessions: {}; wait or use --skip-busy",
        ids.join(", ")
    ))
}

/// Fetch the directory once, then let the export endpoint make the final
/// settlement check. No archive is published on refusal.
pub async fn export_all(
    connection: &mut Connection,
    dir: &Path,
    include_archived: bool,
    skip_busy: bool,
    force: bool,
) -> Result<Manifest> {
    let (settings_etag, settings) = settings(connection.host()).await?;
    let mut rows = connection.sessions(include_archived).await?;
    rows.sort_by(|a, b| a.session.cmp(&b.session));
    let mut seen = BTreeSet::new();
    let mut skipped_busy = Vec::new();
    let mut settled = Vec::new();
    for row in rows {
        check_id(&mut seen, &row.session)?;
        if matches!(
            row.activity,
            SessionActivity::Busy | SessionActivity::Continuing
        ) || row.live_work.processes > 0
            || row.live_work.children > 0
        {
            skipped_busy.push(row.session);
        } else {
            settled.push(row);
        }
    }
    if !skip_busy && !skipped_busy.is_empty() {
        return Err(busy(&skipped_busy));
    }
    let mut stage = files::Stage::new(dir, force)?;
    let mut sessions = Vec::new();
    for row in settled {
        let id = row.session;
        let body = match routes::export(connection.host(), &id).await {
            Err(Error::Http { status: 409, .. }) => {
                if !skip_busy {
                    return Err(busy(&[id]));
                }
                skipped_busy.push(id);
                continue;
            }
            result => result.map_err(redacted)?,
        };
        // The row's title may be one the host made from the first message;
        // restoring that would turn it into one the user gave.
        let title = envelope(&body)?.title;
        stage.write(&session_file(&id), &body)?;
        sessions.push(Entry {
            id,
            title,
            archived: row.archived,
            sha256: digest(&body)?,
        });
    }
    skipped_busy.sort();
    let manifest = Manifest {
        version: VERSION,
        exported_at: SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        host_url: connection.host().origin(),
        settings_present: settings_present(&settings)?,
        settings_etag,
        settings_sha256: digest(&settings)?,
        sessions,
        skipped_busy,
    };
    stage.write("settings.json", &settings)?;
    stage.write(
        "manifest.json",
        &serde_json::to_vec_pretty(&manifest).map_err(|e| Error::Decode(e.into()))?,
    )?;
    stage.publish()?;
    Ok(manifest)
}

fn verified(path: &Path, expected: &str) -> Result<Vec<u8>> {
    let body = files::read(path)?;
    if digest(&body)? != expected {
        return Err(Error::Config(format!(
            "SHA-256 checksum mismatch: {}",
            path.display()
        )));
    }
    Ok(body)
}

/// Replaces only the `principals` field of `incoming` with `target`'s existing
/// `principals` array, keeping all other fields and exact JSON integer precision.
pub fn preserve_principals(incoming: Value, target: &Value) -> Result<Value> {
    let Value::Object(mut incoming_obj) = incoming else {
        return Err(Error::Config(
            "incoming settings must be a JSON object".into(),
        ));
    };
    if incoming_obj.contains_key("document") {
        return Err(Error::Config(
            "incoming settings has an unexpected wrapper envelope (contains 'document')".into(),
        ));
    }
    if incoming_obj
        .get("principals")
        .is_some_and(|value| !value.is_array())
    {
        return Err(Error::Config(
            "incoming settings 'principals' must be an array".into(),
        ));
    }
    let Value::Object(target_obj) = target else {
        return Err(Error::Config(
            "cannot preserve principals: target host has no settings yet".into(),
        ));
    };
    let Some(Value::Array(principals)) = target_obj.get("principals") else {
        return Err(Error::Config(
            "cannot preserve principals: target host settings have no principals list".into(),
        ));
    };
    if !principals.iter().all(Value::is_string) {
        return Err(Error::Config(
            "cannot preserve principals: target host principals must be strings".into(),
        ));
    }
    incoming_obj.insert("principals".to_owned(), Value::Array(principals.clone()));
    Ok(Value::Object(incoming_obj))
}

/// A locally verified plan; session bodies are checked again when submitted
/// so memory stays bounded by a single export, even for a large fleet.
pub struct Archive {
    dir: PathBuf,
    settings: Vec<u8>,
    manifest: Manifest,
}
impl Archive {
    pub fn open(dir: &Path) -> Result<Self> {
        files::directory(dir)?;
        let invalid = || Error::Config("invalid fleet manifest".into());
        let mut manifest: Manifest =
            serde_json::from_slice(&files::read(&dir.join("manifest.json"))?)
                .map_err(|_| invalid())?;
        if manifest.version != VERSION || !valid_etag(&manifest.settings_etag) {
            return Err(invalid());
        }
        let settings = verified(&dir.join("settings.json"), &manifest.settings_sha256)?;
        if settings_present(&settings)? != manifest.settings_present {
            return Err(invalid());
        }
        manifest.sessions.sort_by(|a, b| a.id.cmp(&b.id));
        let mut seen = BTreeSet::new();
        for id in &manifest.skipped_busy {
            check_id(&mut seen, id)?;
        }
        files::directory(&dir.join("sessions"))?;
        for entry in &manifest.sessions {
            check_id(&mut seen, &entry.id)?;
            envelope(&verified(
                &dir.join(session_file(&entry.id)),
                &entry.sha256,
            )?)?;
        }
        Ok(Self {
            dir: dir.into(),
            settings,
            manifest,
        })
    }
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }
    pub async fn push_settings(&self, host: &Host, overwrite: bool) -> Result<()> {
        self.push_settings_with_options(host, overwrite, false)
            .await
    }
    pub async fn push_settings_with_options(
        &self,
        host: &Host,
        overwrite: bool,
        preserve: bool,
    ) -> Result<()> {
        if !self.manifest.settings_present {
            return Ok(());
        }
        let (etag, current) = settings(host).await?;
        let has_current = settings_present(&current)?;
        let payload = if preserve {
            if !has_current {
                return Err(Error::Config(
                    "cannot preserve principals: target host has no settings yet".into(),
                ));
            }
            let incoming: Value = serde_json::from_slice(&self.settings)
                .map_err(|_| Error::Config("invalid settings document".into()))?;
            let target: Value = serde_json::from_slice(&current)
                .map_err(|_| Error::Protocol("invalid target settings document".into()))?;
            let merged = preserve_principals(incoming, &target)?;
            serde_json::to_vec(&merged).map_err(|e| Error::Decode(e.into()))?
        } else {
            if has_current && !overwrite {
                return Err(Error::Config(
                    "target already has settings; use --skip-settings or --overwrite-settings"
                        .into(),
                ));
            }
            self.settings.clone()
        };
        let reply = transport::admin_with_headers(
            host,
            "PUT",
            SETTINGS,
            &[("if-match", etag)],
            Some(payload),
        )
        .await?;
        match reply.status {
            200 | 204 => Ok(()),
            status => Err(Error::Http {
                path: SETTINGS.into(),
                status,
                body: match status {
                    412 => "settings ETag mismatch: settings changed concurrently on the host; re-run import",
                    400 => "host rejected settings document: verify settings.json schema/content",
                    _ => "",
                }.into(),
            }),
        }
    }
    pub async fn import_session(&self, host: &Host, entry: &Entry) -> Result<Imported> {
        self.import_session_with_adopt(host, entry, false).await
    }
    pub async fn import_session_with_adopt(
        &self,
        host: &Host,
        entry: &Entry,
        adopt: bool,
    ) -> Result<Imported> {
        files::directory(&self.dir.join("sessions"))?;
        let bytes = verified(&self.dir.join(session_file(&entry.id)), &entry.sha256)?;
        let reply = if adopt {
            routes::import_adopt(host, bytes).await
        } else {
            routes::import(host, bytes).await
        }
        .map_err(redacted)?;
        let result: Imported = serde_json::from_value(reply)
            .map_err(|_| Error::Protocol("invalid import response".into()))?;
        if !valid_id(&result.tree_id)
            || !matches!(
                (result.kind.as_str(), result.session.as_deref()),
                ("pending", None) | ("created", Some(_))
            )
            || result.session.as_deref().is_some_and(|s| !valid_id(s))
        {
            return Err(Error::Protocol("invalid import response".into()));
        }
        Ok(result)
    }
}

#[derive(Deserialize, Serialize)]
pub struct Imported {
    pub kind: String,
    pub tree_id: String,
    pub session: Option<String>,
}

impl Entry {
    /// The portable envelope does not restore directory overrides. Reapply
    /// the title first, before making a newly created session read-only.
    pub async fn restore_metadata(&self, connection: &mut Connection, session: &str) -> Result<()> {
        use plakd_wire_types::wire::Op;
        if self.title.is_some() {
            connection
                .call(Op::RenameSession {
                    session: session.to_owned(),
                    title: self.title.clone(),
                })
                .await?;
        }
        if self.archived {
            connection
                .call(Op::ArchiveSession {
                    session: session.to_owned(),
                    archived: true,
                })
                .await?;
        }
        Ok(())
    }
    pub fn has_metadata(&self) -> bool {
        self.title.is_some() || self.archived
    }
}

#[test]
fn settings_etags_are_quoted_canonical_revisions() {
    for value in ["0", "1", "123456789", "18446744073709551615"] {
        assert!(valid_etag(&format!("\"{value}\"")));
    }
    for value in ["", "00", "007", "+5", "-1", "18446744073709551616"] {
        assert!(!valid_etag(&format!("\"{value}\"")));
    }
    assert!(!valid_etag("7"));
}

#[test]
fn preserve_principals_replaces_only_principals_and_keeps_integer_precision() {
    let incoming: Value = serde_json::from_str(
        r#"{
            "revision": 1,
            "principals": ["source@example.test"],
            "profiles": {"main": {"root": "lead"}},
            "templates": {"lead": {"model": "gpt-5.4"}},
            "prompts": {"system": "new"},
            "exact_u64": 18446744073709551615,
            "exact_safe_plus": 9007199254740993
        }"#,
    )
    .unwrap();
    let target = serde_json::json!({
        "revision": 1,
        "principals": ["target@example.test"],
        "profiles": {"old": {}},
        "prompts": {"system": "old"}
    });
    let merged = preserve_principals(incoming, &target).unwrap();
    assert_eq!(
        merged["principals"],
        serde_json::json!(["target@example.test"])
    );
    assert_eq!(merged["profiles"]["main"]["root"], "lead");
    assert_eq!(merged["templates"]["lead"]["model"], "gpt-5.4");
    assert_eq!(merged["prompts"]["system"], "new");
    assert_eq!(merged["exact_u64"].as_u64(), Some(u64::MAX));
    assert_eq!(
        merged["exact_safe_plus"].as_u64(),
        Some(9_007_199_254_740_993)
    );

    assert!(preserve_principals(serde_json::json!({}), &Value::Null).is_err());
    assert!(preserve_principals(serde_json::json!([]), &target).is_err());
    assert!(
        preserve_principals(
            serde_json::json!({"revision": "1", "document": {}}),
            &target
        )
        .is_err()
    );
    assert!(preserve_principals(serde_json::json!({"principals": 1}), &target).is_err());
}
