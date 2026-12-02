//! The state-key exchange is the only operation that fences the predecessor.
//! A synced intent and the two namespace entries distinguish interrupted
//! operations without trusting a progress counter.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::{
    FILES, SOURCE_KEY, SOURCE_REVISION, artifact, frame, io_error, private_directory, refuse,
};
use crate::home::paths::PlakPaths;
use crate::{CliFailure, CliResult, ProcessOutcome};

const STUB: &[u8] = b"Offline state cut: this predecessor key is fenced. Use the current build's store cut-status.\n";
const INTENT: &str = "promotion-intent.json";
const PROMOTED: &str = "promotion-receipt.json";
const INVERSE: &str = "rollback-intent.json";
const RESTORED: &str = "rollback-receipt.json";
const USED: &str = "candidate-write-admitted";

struct Cut {
    root: PathBuf,
    source: PathBuf,
    native: PathBuf,
    retained: PathBuf,
}

impl Cut {
    fn at(paths: &PlakPaths) -> Self {
        let root = paths.home().join("store-cut");
        Self {
            retained: root.join(SOURCE_KEY),
            root,
            source: paths.state_root().join(SOURCE_KEY),
            native: paths.state_dir(),
        }
    }

    fn record(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn status(&self) -> CliResult<Phase> {
        if !present(&self.root)? {
            return Ok(Phase::NotPromoted);
        }
        private_directory(&self.root)?;
        let intent: Intent = read_json(&self.record(INTENT))?;
        if intent.version != 1
            || [
                &intent.envelope_sha256,
                &intent.source_sha256,
                &intent.candidate_sha256,
            ]
            .into_iter()
            .any(|digest| !artifact::hex(digest, 64))
        {
            return Err(refuse("unrecognized promotion intent"));
        }
        let fenced = is_stub(&self.source)?;
        let backup = is_stub(&self.retained)?;
        let has_candidate = present(&self.native)?;
        let promoted = present(&self.record(PROMOTED))?;
        let rollback = present(&self.record(INVERSE))?;
        let restored = present(&self.record(RESTORED))?;
        if promoted
            && artifact::read(&self.record(PROMOTED), artifact::LIMIT)?
                != artifact::canonical(&intent)?
        {
            return Err(refuse("promotion receipt does not match its intent"));
        }
        if rollback {
            let decision: Rollback = read_json(&self.record(INVERSE))?;
            if decision.version != 1 {
                return Err(refuse("unrecognized rollback intent"));
            }
            if restored
                && artifact::read(&self.record(RESTORED), artifact::LIMIT)?
                    != restoration_receipt(&intent, &decision)?
            {
                return Err(refuse("rollback receipt does not match its intent"));
            }
        }
        match (fenced, backup, has_candidate, promoted, rollback, restored) {
            (false, true, _, false, false, false) if self.source.is_dir() => {
                Ok(Phase::PromotionPrepared)
            }
            (true, false, true, false, false, false) if self.retained.is_dir() => {
                Ok(Phase::PromotionExchanged)
            }
            (true, false, true, true, false, false) if self.retained.is_dir() => {
                Ok(Phase::Promoted)
            }
            (true, false, true, true, true, false) if self.retained.is_dir() => {
                Ok(Phase::RollbackPrepared)
            }
            (false, true, true, true, true, false) if self.source.is_dir() => {
                Ok(Phase::RollbackExchanged)
            }
            (false, true, true, true, true, true) if self.source.is_dir() => Ok(Phase::RolledBack),
            _ => Err(refuse(
                "cut journal and state entries disagree; preserve both images",
            )),
        }
    }
}

#[derive(Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Phase {
    NotPromoted,
    PromotionPrepared,
    PromotionExchanged,
    Promoted,
    RollbackPrepared,
    RollbackExchanged,
    RolledBack,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Intent {
    version: u32,
    envelope_sha256: String,
    source_sha256: String,
    candidate_sha256: String,
}

#[derive(Deserialize)]
struct Envelope {
    version: u32,
    source_key: String,
    source_revision: String,
    destination_key: String,
    destination_fingerprint: String,
    runtime: super::Image,
    product: super::Image,
    source_cut: std::collections::BTreeMap<String, super::CutImage>,
    artifact_inventory: serde_json::Value,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Rollback {
    version: u32,
    discard_candidate: bool,
}

pub(crate) fn status(paths: &PlakPaths, out: &mut dyn io::Write) -> CliResult<ProcessOutcome> {
    let cut = Cut::at(paths);
    let phase = cut.status()?;
    out.write_all(&artifact::canonical(&serde_json::json!({
        "phase": phase,
        "candidate_write_admitted": present(&cut.record(USED))?,
    }))?)
    .map_err(io_error)?;
    Ok(ProcessOutcome::Success)
}

/// Check a migrated home without doing any I/O on fresh native homes.
pub(crate) fn admits_native(paths: &PlakPaths) -> Result<bool, String> {
    let cut = Cut::at(paths);
    let check = || -> CliResult<bool> {
        if cut.status()? != Phase::Promoted {
            return Ok(false);
        }
        let intent: Intent = read_json(&cut.record(INTENT))?;
        if read_envelope(&cut.native, &intent.envelope_sha256).is_err() {
            return Err(refuse(
                "native transfer envelope does not match its promotion receipt",
            ));
        }
        for name in &FILES[..2] {
            if !fs::symlink_metadata(cut.native.join(name)).is_ok_and(|meta| meta.is_file()) {
                return Err(refuse(
                    "native cut database is missing or not a regular file",
                ));
            }
        }
        Ok(true)
    };
    check().map_err(|error| error.message().to_owned())
}

pub(crate) fn protects_entry(paths: &PlakPaths, entry: &Path) -> bool {
    let cut = Cut::at(paths);
    entry == cut.source && fs::symlink_metadata(cut.root).is_ok()
}

/// Before writable native admission, record the irreversible boundary.
/// Opening a writable store may itself change the image, even without a turn.
pub(crate) fn mark_writer(paths: &PlakPaths) -> CliResult<()> {
    let cut = Cut::at(paths);
    if !present(&cut.root)? {
        return Ok(());
    }
    let marker = cut.record(USED);
    if present(&marker)? {
        // Another writer may have published the marker but not synced its
        // parent yet. No writer may pass that window on visibility alone.
        sync_dir(&cut.root)?;
    } else if admits_native(paths).map_err(CliFailure::new)? {
        record(&marker, b"native writer admitted\n")?;
    }
    Ok(())
}

pub(crate) fn promote(
    paths: &PlakPaths,
    staged: &Path,
    approval: &str,
    out: &mut dyn io::Write,
) -> CliResult<ProcessOutcome> {
    promote_with(paths, staged, approval, out, |_| {})
}

fn promote_with(
    paths: &PlakPaths,
    staged: &Path,
    approval: &str,
    out: &mut dyn io::Write,
    boundary: impl Fn(&str),
) -> CliResult<ProcessOutcome> {
    require_platform()?;
    paths.ensure_private_state_home().map_err(CliFailure::new)?;
    let _host =
        crate::host_lock::HostLock::take_home_only(paths, crate::build_identity::binary_id())?;
    let _writers = crate::writers::admission(paths, true)?;
    let cut = Cut::at(paths);
    let phase = cut.status()?;
    if phase == Phase::NotPromoted {
        if present(&cut.native)? {
            return Err(refuse("native destination already exists"));
        }
        let envelope = verify_candidate(staged, approval)?;
        state_directory(&paths.state_root())?;
        state_directory(&cut.source)?;
        let parent = staged
            .parent()
            .ok_or_else(|| refuse("candidate parent is missing"))?;
        if parent
            .canonicalize()
            .map_err(io_error)?
            .starts_with(paths.state_root().canonicalize().map_err(io_error)?)
        {
            return Err(refuse("candidate must be outside native state"));
        }
        let state_dev = fs::metadata(paths.state_root()).map_err(io_error)?.dev();
        if fs::metadata(staged).map_err(io_error)?.dev() != state_dev
            || fs::metadata(paths.home()).map_err(io_error)?.dev() != state_dev
        {
            return Err(refuse("candidate and state keys must be on one filesystem"));
        }
        crate::home::state::with_cut_source(paths, SOURCE_KEY, |sources| {
            for name in FILES {
                let original = cut.source.join(name);
                let db = sources
                    .iter()
                    .find_map(|(path, db)| (path == &original).then_some(db))
                    .ok_or_else(|| refuse("locked source cohort is incomplete"))?;
                if envelope.source_cut.get(name) != Some(&super::source_cut(db)?) {
                    return Err(refuse("stopped source changed after staging"));
                }
            }
            Ok(())
        })?;
        let inventory = super::artifacts::inventory(&cut.source)?;
        if serde_json::to_value(inventory).map_err(|_| refuse("cannot encode stopped artifacts"))?
            != envelope.artifact_inventory
        {
            return Err(refuse("stopped artifacts changed after staging"));
        }
        let intent = Intent {
            version: 1,
            envelope_sha256: approval.to_owned(),
            source_sha256: image_digest(&cut.source, true)?,
            candidate_sha256: image_digest(staged, true)?,
        };
        let tmp = super::private_temp(paths.home())?;
        record_with(
            &tmp.path().join(INTENT),
            &artifact::canonical(&intent)?,
            || boundary("promotion-intent"),
        )?;
        record(&tmp.path().join(SOURCE_KEY), STUB)?;
        rename(tmp.path(), &cut.root, false)?;
        boundary("promotion-prepared");
    } else if !matches!(
        phase,
        Phase::PromotionPrepared | Phase::PromotionExchanged | Phase::Promoted
    ) {
        return Err(refuse(
            "this cut has a rollback decision; promotion is closed",
        ));
    }
    let intent: Intent = read_json(&cut.record(INTENT))?;
    sync_dir(paths.home())?;
    if approval != intent.envelope_sha256 {
        return Err(refuse("transfer approval does not match the recorded cut"));
    }
    if cut.status()? == Phase::PromotionPrepared {
        if !present(&cut.native)? {
            verify_candidate(staged, approval)?;
            check_image(staged, &intent.candidate_sha256)?;
            rename(staged, &cut.native, false)?;
            boundary("candidate-published");
        }
        // A resumed promotion must reacquire the same store and holder
        // fences as a fresh one. Keep them through the namespace exchange.
        check_image(&cut.native, &intent.candidate_sha256)?;
        crate::home::state::with_cut_predecessor(paths, SOURCE_KEY, || {
            check_image(&cut.source, &intent.source_sha256)?;
            rename(&cut.source, &cut.retained, true)
        })?;
        boundary("promotion-exchanged");
    }
    if cut.status()? == Phase::PromotionExchanged {
        check_image(&cut.retained, &intent.source_sha256)?;
        check_image(&cut.native, &intent.candidate_sha256)?;
        sync_dir(&paths.state_root())?;
        sync_dir(&cut.root)?;
        record_with(
            &cut.record(PROMOTED),
            &artifact::canonical(&intent)?,
            || boundary("promotion-receipt"),
        )?;
        boundary("promotion-complete");
    } else {
        // A retry can see a receipt left visible before its directory sync.
        sync_dir(&cut.root)?;
    }
    status(paths, out)
}

pub(crate) fn rollback(
    paths: &PlakPaths,
    discard_candidate: bool,
    out: &mut dyn io::Write,
) -> CliResult<ProcessOutcome> {
    rollback_with(paths, discard_candidate, out, |_| {})
}

fn rollback_with(
    paths: &PlakPaths,
    discard_candidate: bool,
    out: &mut dyn io::Write,
    boundary: impl Fn(&str),
) -> CliResult<ProcessOutcome> {
    require_platform()?;
    paths.ensure_private_state_home().map_err(CliFailure::new)?;
    let _host =
        crate::host_lock::HostLock::take_home_only(paths, crate::build_identity::binary_id())?;
    let _writers = crate::writers::admission(paths, true)?;
    let cut = Cut::at(paths);
    let phase = cut.status()?;
    if phase == Phase::RolledBack {
        sync_dir(&cut.root)?;
        return status(paths, out);
    }
    if !matches!(
        phase,
        Phase::Promoted | Phase::RollbackPrepared | Phase::RollbackExchanged
    ) {
        return Err(refuse("no completed promotion to roll back"));
    }
    let intent: Intent = read_json(&cut.record(INTENT))?;
    let rollback = if phase == Phase::Promoted {
        if !discard_candidate
            && (present(&cut.record(USED))?
                || check_image(&cut.native, &intent.candidate_sha256).is_err())
        {
            return Err(refuse(
                "candidate has write admission or changed bytes; use --discard-candidate to abandon that authority",
            ));
        }
        check_image(&cut.retained, &intent.source_sha256)?;
        let rollback = Rollback {
            version: 1,
            discard_candidate,
        };
        record_with(
            &cut.record(INVERSE),
            &artifact::canonical(&rollback)?,
            || boundary("rollback-intent"),
        )?;
        boundary("rollback-prepared");
        rollback
    } else {
        read_json(&cut.record(INVERSE))?
    };
    if phase != Phase::RollbackExchanged {
        check_image(&cut.retained, &intent.source_sha256)?;
        crate::home::state::with_cut_source(paths, SOURCE_KEY, |_| {
            rename(&cut.source, &cut.retained, true)
        })?;
        boundary("rollback-exchanged");
    }
    check_image(&cut.source, &intent.source_sha256)?;
    sync_dir(&paths.state_root())?;
    sync_dir(&cut.root)?;
    record_with(
        &cut.record(RESTORED),
        &restoration_receipt(&intent, &rollback)?,
        || boundary("rollback-receipt"),
    )?;
    boundary("rollback-complete");
    status(paths, out)
}

fn restoration_receipt(intent: &Intent, rollback: &Rollback) -> CliResult<Vec<u8>> {
    artifact::canonical(&serde_json::json!({
        "version": rollback.version,
        "discard_candidate": rollback.discard_candidate,
        "source_sha256": intent.source_sha256,
    }))
}

fn read_envelope(path: &Path, approval: &str) -> CliResult<Envelope> {
    private_directory(path)?;
    let bytes = artifact::read(&path.join("transfer.json"), artifact::LIMIT)?;
    if artifact::hex_digest(&Sha256::digest(&bytes)) != approval {
        return Err(refuse(
            "transfer envelope does not match its approved digest",
        ));
    }
    let envelope: Envelope =
        serde_json::from_slice(&bytes).map_err(|_| refuse("invalid transfer envelope"))?;
    if envelope.version != 1
        || envelope.source_revision != SOURCE_REVISION
        || envelope.source_key != SOURCE_KEY
        || envelope.destination_key != crate::home::state::state_key()
        || envelope.destination_fingerprint
            != crate::orchestration::store::schema::SCHEMA.base_fingerprint
    {
        return Err(refuse("transfer envelope names a different cohort"));
    }
    Ok(envelope)
}

fn verify_candidate(path: &Path, approval: &str) -> CliResult<Envelope> {
    let envelope = read_envelope(path, approval)?;
    for member in fs::read_dir(path).map_err(io_error)? {
        let member = member.map_err(io_error)?;
        if ![
            "transfer.json",
            FILES[0],
            FILES[1],
            "jobs",
            "sessions",
            "deleted-artifacts",
        ]
        .iter()
        .any(|name| member.file_name() == *name)
        {
            return Err(refuse("candidate has unexpected members"));
        }
    }
    let inventory = super::artifacts::verify_candidate(path)?;
    if serde_json::to_value(inventory).map_err(|_| refuse("cannot encode candidate artifacts"))?
        != envelope.artifact_inventory
    {
        return Err(refuse(
            "candidate artifacts do not match the transfer envelope",
        ));
    }
    for (image, name) in [(&envelope.runtime, FILES[0]), (&envelope.product, FILES[1])] {
        if image.name != name {
            return Err(refuse("candidate image has the wrong name"));
        }
        let mut file = artifact::open(&path.join(name))?;
        let (bytes, hash) = artifact::hash_reader(&mut file, image.bytes, &mut io::sink())?;
        if (bytes, &hash) != (image.bytes, &image.sha256) {
            return Err(refuse(
                "candidate image does not match the transfer envelope",
            ));
        }
    }
    Ok(envelope)
}

fn present(path: &Path) -> CliResult<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.is_symlink() => Ok(true),
        Ok(_) => Err(refuse("linked cut entry")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io_error(error)),
    }
}

fn is_stub(path: &Path) -> CliResult<bool> {
    if !present(path)? || !path.is_file() {
        return Ok(false);
    }
    if artifact::read(path, STUB.len() as u64)? != STUB {
        return Err(refuse("unrecognized source fence"));
    }
    Ok(true)
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> CliResult<T> {
    serde_json::from_slice(&artifact::read(path, artifact::LIMIT)?)
        .map_err(|_| refuse("invalid cut journal record"))
}

fn record(path: &Path, bytes: &[u8]) -> CliResult<()> {
    record_with(path, bytes, || {})
}

fn record_with(path: &Path, bytes: &[u8], boundary: impl FnOnce()) -> CliResult<()> {
    let parent = path
        .parent()
        .ok_or_else(|| refuse("missing cut record parent"))?;
    let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(io_error)?;
    temp.write_all(bytes).map_err(io_error)?;
    boundary();
    temp.as_file().sync_all().map_err(io_error)?;
    match temp.persist_noclobber(path) {
        Ok(_) => {}
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
            if artifact::read(path, artifact::LIMIT)? != bytes {
                return Err(refuse("cut record already exists with different bytes"));
            }
        }
        Err(error) => return Err(io_error(error.error)),
    }
    sync_dir(parent)
}

#[cfg(all(test, target_os = "linux"))]
#[allow(clippy::unwrap_used, reason = "offline cut fixtures")]
mod tests;

fn rename(from: &Path, to: &Path, exchange: bool) -> CliResult<()> {
    let (from_dir, from_leaf) = parent_leaf(from)?;
    let (to_dir, to_leaf) = parent_leaf(to)?;
    let flags = if exchange {
        rustix::fs::RenameFlags::EXCHANGE
    } else {
        rustix::fs::RenameFlags::NOREPLACE
    };
    rustix::fs::renameat_with(
        File::open(from_dir).map_err(io_error)?,
        from_leaf,
        File::open(to_dir).map_err(io_error)?,
        to_leaf,
        flags,
    )
    .map_err(|error| {
        if exchange
            && matches!(
                error,
                rustix::io::Errno::NOSYS
                    | rustix::io::Errno::INVAL
                    | rustix::io::Errno::OPNOTSUPP
                    | rustix::io::Errno::XDEV
            )
        {
            unsupported_exchange()
        } else {
            io_error(error.into())
        }
    })?;
    sync_dir(from_dir)?;
    sync_dir(to_dir)
}

fn parent_leaf(path: &Path) -> CliResult<(&Path, &OsStr)> {
    path.parent()
        .zip(path.file_name())
        .ok_or_else(|| refuse("invalid cut path"))
}

fn require_platform() -> CliResult<()> {
    if cfg!(any(target_os = "linux", target_os = "macos")) {
        Ok(())
    } else {
        Err(unsupported_exchange())
    }
}

fn unsupported_exchange() -> CliFailure {
    CliFailure::classified(
        crate::CliFailureKind::OfflineCutAtomicExchangeUnavailable,
        "offline_cut_atomic_exchange_unavailable: atomic state-key exchange is unavailable",
    )
}

fn sync_dir(path: &Path) -> CliResult<()> {
    File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(io_error)
}

fn check_image(path: &Path, expected: &str) -> CliResult<()> {
    if image_digest(path, false)? != expected {
        return Err(refuse("state image differs from the cut journal"));
    }
    Ok(())
}

fn image_digest(path: &Path, sync: bool) -> CliResult<String> {
    state_directory(path)?;
    let mut hash = Sha256::new();
    hash_entry(path, &mut hash, sync)?;
    Ok(artifact::hex_digest(&hash.finalize()))
}

fn state_directory(path: &Path) -> CliResult<()> {
    let meta = fs::symlink_metadata(path).map_err(io_error)?;
    if !meta.is_dir()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o022 != 0
    {
        return Err(refuse("unsafe state directory"));
    }
    Ok(())
}

fn hash_entry(path: &Path, hash: &mut Sha256, sync: bool) -> CliResult<()> {
    let meta = fs::symlink_metadata(path).map_err(io_error)?;
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o022 != 0 {
        return Err(refuse("state image contains an unsafe owner or mode"));
    }
    frame(hash, &meta.mode().to_be_bytes());
    if meta.is_dir() {
        let mut entries = fs::read_dir(path)
            .map_err(io_error)?
            .collect::<io::Result<Vec<_>>>()
            .map_err(io_error)?;
        entries.sort_unstable_by_key(fs::DirEntry::file_name);
        for entry in entries {
            frame(hash, entry.file_name().as_encoded_bytes());
            hash_entry(&entry.path(), hash, sync)?;
        }
        frame(hash, &[]);
        if sync {
            sync_dir(path)?;
        }
    } else if meta.is_file() {
        let mut file = artifact::open(path)?;
        let (bytes, digest) = artifact::hash_reader(&mut file, meta.len(), &mut io::sink())?;
        if bytes != meta.len() {
            return Err(refuse("state image changed while sealing"));
        }
        frame(hash, digest.as_bytes());
        if sync {
            file.sync_all().map_err(io_error)?;
        }
    } else {
        return Err(refuse("state image contains a non-file entry"));
    }
    Ok(())
}
