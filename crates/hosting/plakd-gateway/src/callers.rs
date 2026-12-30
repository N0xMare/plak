//! `<home>/gateway/callers.json`. The gateway is the only writer. A caller id
//! is never reused, and the file stores a hash of the secret, never the key.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use plakous::gateway::protocol::TextError;
use plakous::gateway::protocol::admin::{CallerRow, DisableTarget};
use plakous::gateway::protocol::scope::{
    AccountGlob, CallerId, CallerKey, Capability, ScopeSet, SourceNet,
};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use super::io_file::write_private;
use plakous::auth::private_fs::WriteError;

#[derive(Clone, Debug)]
pub(crate) struct CallerRecord {
    pub caller: CallerId,
    pub scopes: ScopeSet,
    pub sources: Vec<SourceNet>,
    pub issued_at_unix_ms: u64,
    secret_sha256: [u8; 32],
    pub revoked_at_unix_ms: Option<u64>,
    /// How often it was stopped from signing in to an account it could sign in
    /// to, since the gateway started. Not stored: no call outlives that.
    withdrawals: u64,
}

#[derive(Debug, Deserialize)]
struct File {
    version: u32,
    callers: Vec<Stored>,
}

#[derive(Clone, Debug, serde::Serialize, Deserialize)]
struct Stored {
    caller: String,
    scopes: String,
    sources: Vec<String>,
    issued_at_unix_ms: u64,
    secret_sha256: String,
    revoked_at_unix_ms: Option<u64>,
}

#[derive(Debug)]
pub(crate) enum CallerError {
    Exists,
    Unknown,
    ScopeLimit,
    Io(String),
    Write(WriteError),
    Malformed(String),
}

pub(crate) struct Callers {
    path: std::path::PathBuf,
    records: Vec<CallerRecord>,
}

impl Callers {
    pub(crate) fn load(path: &Path) -> Result<Self, CallerError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(CallerError::Io(error.to_string())),
        };
        let records = if text.trim().is_empty() {
            Vec::new()
        } else {
            let file: File = serde_json::from_str(&text)
                .map_err(|error| CallerError::Malformed(error.to_string()))?;
            if file.version != 1 {
                return Err(CallerError::Malformed(
                    "callers.json version is not 1".to_owned(),
                ));
            }
            file.callers
                .into_iter()
                .map(decode_stored)
                .collect::<Result<Vec<_>, _>>()?
        };
        let mut callers = Self {
            path: path.to_path_buf(),
            records,
        };
        // A build before protocol 4 reads the revoked ones too, and does not
        // start with one that kept `login`.
        let mut next = callers.records.clone();
        let revoked = next
            .iter_mut()
            .filter(|record| record.revoked_at_unix_ms.is_some());
        let mut kept = false;
        for record in revoked {
            let without = record.scopes.without_login();
            kept |= without != record.scopes;
            record.scopes = without;
        }
        if kept {
            callers.store(next)?;
        }
        Ok(callers)
    }

    pub(crate) fn add(
        &mut self,
        caller: CallerId,
        scopes: ScopeSet,
        sources: Vec<SourceNet>,
    ) -> Result<CallerKey, CallerError> {
        if sources.is_empty() {
            return Err(CallerError::Malformed(
                "a caller key needs at least one source network".to_owned(),
            ));
        }
        if self.records.iter().any(|record| record.caller == caller) {
            return Err(CallerError::Exists);
        }
        let secret = random_secret()?;
        let key = CallerKey::from_secret(caller.clone(), *secret);
        let mut next = self.records.clone();
        next.push(CallerRecord {
            caller,
            scopes,
            sources,
            issued_at_unix_ms: now_ms(),
            secret_sha256: hash_secret(key.secret()),
            revoked_at_unix_ms: None,
            withdrawals: 0,
        });
        self.store(next)?;
        Ok(key)
    }

    pub(crate) fn rotate(&mut self, caller: &CallerId) -> Result<CallerKey, CallerError> {
        let index = self.live_index(caller)?;
        let secret = random_secret()?;
        let key = CallerKey::from_secret(caller.clone(), *secret);
        let mut next = self.records.clone();
        next[index].secret_sha256 = hash_secret(key.secret());
        next[index].issued_at_unix_ms = now_ms();
        self.store(next)?;
        Ok(key)
    }

    /// Lets a live caller sign in to `accounts` too, or to none any more when
    /// there are none. Its key and other scopes stay. The change is to what it
    /// holds now, so another change at the same time is not undone.
    pub(crate) fn set_login(
        &mut self,
        caller: &CallerId,
        accounts: Vec<AccountGlob>,
    ) -> Result<ScopeSet, CallerError> {
        let index = self.live_index(caller)?;
        let mut next = self.records.clone();
        let record = &mut next[index];
        record.scopes = if accounts.is_empty() {
            let left = record.scopes.without_login();
            record.withdrawals += u64::from(left != record.scopes);
            left
        } else {
            let more = record.scopes.with_login(accounts);
            more.ok_or(CallerError::ScopeLimit)?
        };
        let scopes = record.scopes.clone();
        self.store(next)?;
        Ok(scopes)
    }

    /// The scopes of a live caller.
    pub(crate) fn scopes(&self, caller: &CallerId) -> Option<&ScopeSet> {
        let index = self.live_index(caller).ok()?;
        Some(&self.records[index].scopes)
    }

    /// Notes that the kill switch now stops what `target` names, for each
    /// caller that could sign in there.
    pub(crate) fn note_stopped(&mut self, target: &DisableTarget) {
        for record in &mut self.records {
            let mut logins =
                record.scopes.scopes().iter().filter(|scope| {
                    matches!(scope.capability, Capability::Login | Capability::Admin)
                });
            let stopped = logins.any(|scope| match target {
                DisableTarget::All {} => true,
                DisableTarget::Account { account } => scope.accounts.matches(account),
                DisableTarget::Caller { caller } => record.caller == *caller,
            });
            record.withdrawals += u64::from(stopped);
        }
    }

    /// What the caller of a call may do now, when the key it came with, as
    /// `read` then, is still its key. A call that `starts` a login may not
    /// outlive a withdrawal, though the account was given back or is another
    /// one: whoever wanted it starts again.
    pub(crate) fn scopes_now(&self, read: &CallerRecord, starts: bool) -> Option<&ScopeSet> {
        let now = &self.records[self.live_index(&read.caller).ok()?];
        let crossed = starts && now.withdrawals != read.withdrawals;
        (now.secret_sha256 == read.secret_sha256 && !crossed).then_some(&now.scopes)
    }

    pub(crate) fn remove(&mut self, caller: &CallerId) -> Result<(), CallerError> {
        let index = self.live_index(caller)?;
        let mut next = self.records.clone();
        next[index].revoked_at_unix_ms = Some(now_ms());
        next[index].scopes = next[index].scopes.without_login();
        self.store(next)
    }

    fn store(&mut self, next: Vec<CallerRecord>) -> Result<(), CallerError> {
        let file = StoredFile {
            version: 1,
            callers: next.iter().map(encode_stored).collect(),
        };
        let bytes = serde_json::to_vec_pretty(&file)
            .map_err(|error| CallerError::Malformed(error.to_string()))?;
        let saved = write_private(&self.path, &bytes);
        if !matches!(saved, Err(WriteError::Refused(_))) {
            self.records = next;
        }
        saved.map_err(CallerError::Write)
    }

    /// Authenticates a key. A miss and a revoked key are the same answer.
    pub(crate) fn authenticate(&self, key: &CallerKey) -> Option<&CallerRecord> {
        let digest = hash_secret(key.secret());
        self.records.iter().find(|record| {
            record.caller == *key.id()
                && record.revoked_at_unix_ms.is_none()
                && constant_eq(&record.secret_sha256, &digest)
        })
    }

    /// Every caller, for a reader of protocol `version`. One before 4 knows no
    /// `login`, and is told what else a caller may do.
    pub(crate) fn rows(&self, version: u16) -> Vec<CallerRow> {
        let told = |scopes: &ScopeSet| match version {
            ..4 => scopes.without_login(),
            _ => scopes.clone(),
        };
        self.records
            .iter()
            .map(|record| CallerRow {
                caller: record.caller.clone(),
                scopes: told(&record.scopes),
                sources: record.sources.clone(),
                issued_at_unix_ms: record.issued_at_unix_ms,
                revoked_at_unix_ms: record.revoked_at_unix_ms,
            })
            .collect()
    }

    fn live_index(&self, caller: &CallerId) -> Result<usize, CallerError> {
        self.records
            .iter()
            .position(|record| record.caller == *caller && record.revoked_at_unix_ms.is_none())
            .ok_or(CallerError::Unknown)
    }
}

#[derive(serde::Serialize)]
struct StoredFile {
    version: u32,
    callers: Vec<Stored>,
}

fn encode_stored(record: &CallerRecord) -> Stored {
    Stored {
        caller: record.caller.as_str().to_owned(),
        scopes: record.scopes.to_string(),
        sources: record.sources.iter().map(ToString::to_string).collect(),
        issued_at_unix_ms: record.issued_at_unix_ms,
        secret_sha256: hex_encode(&record.secret_sha256),
        revoked_at_unix_ms: record.revoked_at_unix_ms,
    }
}

fn decode_stored(stored: Stored) -> Result<CallerRecord, CallerError> {
    let malformed = |error: TextError| CallerError::Malformed(error.to_string());
    let secret_sha256 = hex_decode(&stored.secret_sha256)
        .ok_or_else(|| CallerError::Malformed("caller secret hash is malformed".to_owned()))?;
    Ok(CallerRecord {
        caller: CallerId::new(stored.caller).map_err(malformed)?,
        scopes: ScopeSet::parse(&stored.scopes).map_err(malformed)?,
        sources: stored
            .sources
            .iter()
            .map(|source| SourceNet::parse(source).map_err(malformed))
            .collect::<Result<Vec<_>, _>>()?,
        issued_at_unix_ms: stored.issued_at_unix_ms,
        secret_sha256,
        revoked_at_unix_ms: stored.revoked_at_unix_ms,
        withdrawals: 0,
    })
}

fn hash_secret(secret: &[u8; 32]) -> [u8; 32] {
    let digest = Sha256::digest(secret);
    let mut out = [0_u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn constant_eq(left: &[u8; 32], right: &[u8; 32]) -> bool {
    use subtle::ConstantTimeEq as _;
    bool::from(left.ct_eq(right))
}

fn random_secret() -> Result<zeroize::Zeroizing<[u8; 32]>, CallerError> {
    let mut bytes = zeroize::Zeroizing::new([0_u8; 32]);
    getrandom::fill(&mut *bytes).map_err(|error| CallerError::Io(error.to_string()))?;
    Ok(bytes)
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    out
}

fn hex_decode(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 {
        return None;
    }
    let mut out = [0_u8; 32];
    for (index, byte) in out.iter_mut().enumerate() {
        let high = hex_nibble(text.as_bytes()[index * 2])?;
        let low = hex_nibble(text.as_bytes()[index * 2 + 1])?;
        *byte = (high << 4) | low;
    }
    Some(out)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}
