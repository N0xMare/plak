//! The runner home on a runner machine (spec 02 §2.1): `$PLAK_HOME/runner/`
//! with its `runner.toml`, its stable runner id, the owner floors, the
//! private socket directory and the detached daemon's log.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use plakous::runner::protocol::VersionTriple;

use crate::Failure;

/// How long a runner with nothing to keep stays up after its last host.
const DEFAULT_IDLE_EXIT_SECONDS: u64 = 300;

/// `runner.toml`: what this machine's runner may serve and how.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunnerToml {
    /// The workspace roots hosts may name. Consent, not containment: a
    /// workspace outside every root is refused.
    #[serde(default)]
    pub roots: Vec<PathBuf>,
    /// Where copies carried from another runner are kept, one mirror per
    /// tree; unset, this runner takes none.
    pub copies: Option<PathBuf>,
    /// The `PATH` the runner's processes start with; unset, a login shell
    /// is asked once when the daemon starts.
    pub path: Option<String>,
    /// The `HOME` the runner's processes start with; unset, the user's.
    pub home: Option<String>,
    /// The host identities paired with this runner (`plakd runner allow`).
    #[serde(default)]
    pub hosts: Vec<String>,
    /// How long the daemon stays up with nothing to keep, in seconds.
    pub idle_exit_seconds: Option<u64>,
    pub(crate) edge: Option<crate::edge::UplinkConfig>,
}

impl RunnerToml {
    pub fn idle_exit(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.idle_exit_seconds.unwrap_or(DEFAULT_IDLE_EXIT_SECONDS))
    }
}

/// The runner home of one product home, for one build.
#[derive(Clone, Debug)]
pub struct RunnerHome {
    root: PathBuf,
    version: VersionTriple,
}

impl RunnerHome {
    /// The runner home under the product home `home`, as the build
    /// `version` keys its state.
    pub fn of(home: &Path, version: &VersionTriple) -> Self {
        Self {
            root: home.join("runner"),
            version: version.clone(),
        }
    }

    /// The build this runner home is keyed by.
    pub fn version(&self) -> &VersionTriple {
        &self.version
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn config_path(&self) -> PathBuf {
        self.root.join("runner.toml")
    }

    pub fn run_directory(&self) -> PathBuf {
        self.build_directory().join("run")
    }

    pub fn floors_path(&self) -> PathBuf {
        self.build_directory().join("owners.json")
    }

    pub fn log_path(&self) -> PathBuf {
        self.build_directory().join("serve.log")
    }

    pub fn build_directory(&self) -> PathBuf {
        self.root
            .join("builds")
            .join(plakous::runner::daemon::protocol_key(&self.version))
    }

    /// Pins the protocol before opening any mutable state: builds of one
    /// protocol share it, and a shortened filesystem-key collision fails
    /// closed rather than sharing owner floors.
    pub fn prepare_build(&self) -> crate::Result<()> {
        prepare_build(&self.build_directory(), &self.version)
    }
}

fn prepare_build(directory: &Path, version: &VersionTriple) -> crate::Result<()> {
    use std::os::unix::fs::OpenOptionsExt as _;
    private_directory(directory)?;
    let path = directory.join("version.json");
    let identity_lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(directory.join("version.lock"))
        .map_err(|error| Failure::new(error.to_string()))?;
    identity_lock
        .lock()
        .map_err(|error| Failure::new(error.to_string()))?;
    match std::fs::read(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let bytes =
                serde_json::to_vec(version).map_err(|error| Failure::new(error.to_string()))?;
            write_private(&path, &bytes)?;
        }
        Ok(bytes) => {
            let recorded = serde_json::from_slice::<VersionTriple>(&bytes).ok();
            if recorded.map(|recorded| recorded.protocol) != Some(version.protocol) {
                return Err(Failure::new(
                    "runner build directory belongs to another protocol or has incomplete identity; inspect and drain that build before repairing its state",
                ));
            }
        }
        Err(error) => {
            return Err(Failure::new(format!(
                "runner build identity could not be recorded: {error}"
            )));
        }
    }
    Ok(())
}

impl RunnerHome {
    /// `runner.toml`, or the empty configuration when there is none.
    pub fn config(&self) -> crate::Result<RunnerToml> {
        let path = self.config_path();
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(RunnerToml::default());
            }
            Err(error) => {
                return Err(Failure::new(format!(
                    "{} could not be read: {error}",
                    path.display()
                )));
            }
        };
        parse_config(&text)
    }
}

fn parse_config(text: &str) -> crate::Result<RunnerToml> {
    let config: RunnerToml =
        toml::from_str(text).map_err(|_| Failure::new("runner.toml is invalid"))?;
    for root in &config.roots {
        if !root.is_absolute() {
            return Err(Failure::new(format!(
                "runner.toml: root {} is not an absolute path",
                root.display()
            )));
        }
    }
    for host in &config.hosts {
        validate_host_id(host)?;
    }
    if let Some(edge) = &config.edge {
        edge.validate()
            .map_err(|_| Failure::new("runner.toml: invalid edge configuration"))?;
    }
    Ok(config)
}

impl RunnerHome {
    /// This runner's stable identity, created on first use.
    pub fn runner_id(&self) -> crate::Result<String> {
        read_or_create_id(&self.root, "runner-id", "r-")
    }

    /// Adds `host_id` to the allowlist in `runner.toml`, keeping the rest of
    /// the file as written. Returns whether it was new.
    pub(crate) fn allow(&self, host_id: &str, edge_key: Option<&str>) -> crate::Result<bool> {
        validate_host_id(host_id)?;
        if let Some(key) = edge_key {
            crate::edge::public_key(key)
                .map_err(|_| Failure::new("invalid runner edge public key"))?;
        }
        private_directory(&self.root)?;
        let directory = std::fs::File::open(&self.root).map_err(|error| {
            Failure::new(format!("runner consent could not be opened: {error}"))
        })?;
        directory.lock().map_err(|error| {
            Failure::new(format!("runner consent could not be locked: {error}"))
        })?;
        let path = self.config_path();
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => {
                return Err(Failure::new(format!(
                    "{} could not be read: {error}",
                    path.display()
                )));
            }
        };
        let mut document: toml_edit::DocumentMut = text
            .parse()
            .map_err(|_| Failure::new("runner.toml is invalid"))?;
        let hosts = document
            .entry("hosts")
            .or_insert_with(|| toml_edit::value(toml_edit::Array::new()))
            .as_array_mut()
            .ok_or_else(|| Failure::new(format!("{}: hosts is not an array", path.display())))?;
        let mut changed = !hosts.iter().any(|value| value.as_str() == Some(host_id));
        if changed {
            hosts.push(host_id);
        }
        if let Some(key) = edge_key {
            let edge = document
                .get_mut("edge")
                .and_then(toml_edit::Item::as_table_like_mut)
                .ok_or_else(|| {
                    Failure::new("configure [edge] in runner.toml before granting edge consent")
                })?;
            if edge.get("host_keys").is_none() {
                edge.insert("host_keys", toml_edit::Item::Table(toml_edit::Table::new()));
            }
            let keys = edge
                .get_mut("host_keys")
                .and_then(toml_edit::Item::as_table_like_mut)
                .ok_or_else(|| Failure::new("runner.toml: edge.host_keys must be a table"))?;
            if keys.get(host_id).and_then(toml_edit::Item::as_str) != Some(key) {
                keys.insert(host_id, toml_edit::value(key));
                changed = true;
            }
        }
        if changed {
            let updated = document.to_string();
            parse_config(&updated)?;
            write_private(&path, updated.as_bytes())?;
        }
        Ok(changed)
    }
}

/// This home's home-local runner (spec 02 §2.1), apart from the machine's
/// runner for paired hosts. Native sockets, floors and call journals are
/// isolated by exact triple; only retention can reach a previous build.
#[derive(Clone, Debug)]
pub struct LocalRunnerHome {
    identity: PathBuf,
    root: PathBuf,
    retention: PathBuf,
    version: VersionTriple,
}

impl LocalRunnerHome {
    /// The local runner home under the product home `home`, as the build
    /// `version` keys its state.
    pub fn of(home: &Path, version: &VersionTriple) -> Self {
        let key = plakous::runner::daemon::protocol_key(version);
        let identity = home.join("host/runner");
        Self {
            root: identity.join(&key),
            identity,
            retention: home.join("builds").join(key),
            version: version.clone(),
        }
    }

    /// Creates this build's directory below the product home `home`.
    pub fn prepare_build(&self, home: &Path) -> crate::Result<()> {
        private_below(home, &self.root)?;
        prepare_build(&self.root, &self.version)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Cross-build endpoint discovery is separate from protocol-local native state.
    pub fn retention_directory(&self) -> &Path {
        &self.retention
    }

    /// The native socket for this exact build.
    pub fn socket_path(&self) -> PathBuf {
        self.root.join("run").join("r.sock")
    }

    pub fn floors_path(&self) -> PathBuf {
        self.root.join("owners.json")
    }

    /// Where a request that names no workspace is answered: an empty
    /// directory.
    pub fn empty_directory(&self) -> PathBuf {
        self.root.join("empty")
    }

    /// The home-local runner's stable identity, created on first use.
    pub fn runner_id(&self) -> crate::Result<String> {
        read_or_create_id(&self.identity, "runner-id", "r-")
    }
}

/// This home's stable host identity, created on first use: a runner pairs
/// with it, and every process of the home presents it. Owner leases are per
/// process instance.
pub fn host_id(home: &Path) -> crate::Result<String> {
    let host_id = read_or_create_id(home, "host-id", "")?;
    // It is sent to runners and interpolated into a remote command line.
    validate_host_id(&host_id)?;
    Ok(host_id)
}

/// Read-only upgrade qualification must not mint a missing home identity.
pub fn existing_host_id(home: &Path) -> crate::Result<String> {
    let host_id = read_id(&home.join("host-id"))?.ok_or_else(|| {
        Failure::new("host upgrade requires the source home's existing host identity")
    })?;
    validate_host_id(&host_id)?;
    Ok(host_id)
}

/// A host identity as `plakd runner allow` takes it: a lowercase uuid.
pub fn validate_host_id(host_id: &str) -> crate::Result<()> {
    match uuid::Uuid::parse_str(host_id) {
        Ok(parsed) if parsed.hyphenated().to_string() == host_id => Ok(()),
        _ => Err(Failure::new(format!(
            "host id {host_id:?} is not a lowercase uuid"
        ))),
    }
}

fn read_or_create_id(directory: &Path, name: &str, prefix: &str) -> crate::Result<String> {
    let path = directory.join(name);
    if let Some(id) = read_id(&path)? {
        return Ok(id);
    }
    private_directory(directory)?;
    let id = format!("{prefix}{}", uuid::Uuid::new_v4().hyphenated());
    // Written whole and synced under a name no other first use shares, then
    // linked into place, which fails when a concurrent first use won: a crash
    // leaves no partial id, and every racer returns the id the file holds.
    let staged = directory.join(format!(".{name}.{}", uuid::Uuid::new_v4().simple()));
    let linked = stage_and_link(&staged, &path, format!("{id}\n").as_bytes());
    let _ = std::fs::remove_file(&staged);
    let created = |error: std::io::Error| {
        Failure::new(format!("{} could not be created: {error}", path.display()))
    };
    match linked {
        Ok(()) => {
            std::fs::File::open(directory)
                .and_then(|directory| directory.sync_all())
                .map_err(created)?;
            Ok(id)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            read_id(&path)?.ok_or_else(|| Failure::new(format!("{} vanished", path.display())))
        }
        Err(error) => Err(created(error)),
    }
}

/// The id `path` holds, or `None` when there is no file yet.
fn read_id(path: &Path) -> crate::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let id = text.trim().to_owned();
            if id.is_empty() {
                return Err(Failure::new(format!("{} is empty", path.display())));
            }
            Ok(Some(id))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Failure::new(format!(
            "{} could not be read: {error}",
            path.display()
        ))),
    }
}

/// Creates `staged` (mode 0600, never an existing file), writes and syncs
/// `bytes`, then links it as `path`.
fn stage_and_link(staged: &Path, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(staged)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::hard_link(staged, path)
}

/// Creates `directory` with mode 0700, or closes an existing one of this
/// user's to everyone else.
pub fn private_directory(directory: &Path) -> crate::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    let failed = |error: std::io::Error| {
        Failure::new(format!(
            "{} could not be made private: {error}",
            directory.display()
        ))
    };
    builder.create(directory).map_err(failed)?;
    check_private_directory(directory)
}

/// Creates only descendants of an existing product home, never the home itself.
pub fn private_below(home: &Path, directory: &Path) -> crate::Result<()> {
    check_private_directory(home)?;
    let relative = directory
        .strip_prefix(home)
        .map_err(|error| Failure::new(error.to_string()))?;
    let mut current = home.to_path_buf();
    for part in relative.components() {
        if !matches!(part, std::path::Component::Normal(_)) {
            return Err(Failure::new("a runner directory must be below its home"));
        }
        current.push(part);
        let mut builder = std::fs::DirBuilder::new();
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        match builder.create(&current) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(Failure::new(error.to_string())),
        }
        check_private_directory(&current)?;
    }
    Ok(())
}

fn check_private_directory(directory: &Path) -> crate::Result<()> {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    let failed = |error: std::io::Error| {
        Failure::new(format!(
            "{} could not be made private: {error}",
            directory.display()
        ))
    };
    let metadata = std::fs::symlink_metadata(directory).map_err(failed)?;
    if !metadata.is_dir() {
        return Err(Failure::new(format!(
            "{} is not a directory",
            directory.display()
        )));
    }
    // The owner is who may speak on a socket there: never another user.
    if metadata.uid() != rustix::process::geteuid().as_raw() {
        return Err(Failure::new(format!(
            "{} belongs to another user",
            directory.display()
        )));
    }
    if metadata.mode() & 0o077 != 0 {
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))
            .map_err(failed)?;
    }
    Ok(())
}

/// Writes `bytes` to `path` (mode 0600) through a temporary file in the
/// same directory.
pub fn write_private(path: &Path, bytes: &[u8]) -> crate::Result<()> {
    let write = || -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let mut staged = stage(parent)?;
        staged
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
        staged.write_all(bytes)?;
        staged.as_file().sync_all()?;
        staged.persist(path).map_err(|failure| failure.error)?;
        std::fs::File::open(parent)?.sync_all()
    };
    write()
        .map_err(|error| Failure::new(format!("{} could not be written: {error}", path.display())))
}

/// A private staging file beside `parent`'s published files, after a
/// best-effort sweep of day-old staging files a crash left behind.
fn stage(parent: &Path) -> std::io::Result<tempfile::NamedTempFile> {
    const PREFIX: &str = ".runner-write-";
    const RANDOM_CHARS: usize = 6;
    sweep_stale(parent, |name| {
        name.strip_prefix(PREFIX).is_some_and(|suffix| {
            suffix.len() == RANDOM_CHARS && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
    });
    tempfile::Builder::new()
        .prefix(PREFIX)
        .rand_bytes(RANDOM_CHARS)
        .tempfile_in(parent)
}

/// Removes at most 64 of this user's private regular files in `directory`
/// whose names `matches` and that were last changed over a day ago.
fn sweep_stale(directory: &Path, matches: impl Fn(&str) -> bool) {
    use std::os::unix::fs::MetadataExt as _;
    const MIN_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
    let Some(cutoff) = std::time::SystemTime::now().checked_sub(MIN_AGE) else {
        return;
    };
    let Ok(cutoff) = cutoff.duration_since(std::time::UNIX_EPOCH) else {
        return;
    };
    let cutoff = i64::try_from(cutoff.as_secs()).unwrap_or(i64::MAX);
    let uid = rustix::process::geteuid().as_raw();
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let mut removed = 0;
    for entry in entries.take(4096).map_while(Result::ok) {
        if !entry.file_name().to_str().is_some_and(&matches) {
            continue;
        }
        let Ok(metadata) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if metadata.file_type().is_file()
            && metadata.uid() == uid
            && !rustix::fs::Mode::from_raw_mode((metadata.mode() & 0o7777) as rustix::fs::RawMode)
                .intersects(rustix::fs::Mode::RWXG | rustix::fs::Mode::RWXO)
            && metadata.mtime() < cutoff
            && metadata.ctime() < cutoff
            && std::fs::remove_file(entry.path()).is_ok()
        {
            removed += 1;
            if removed == 64 {
                break;
            }
        }
    }
}

/// Whether `root` lies inside `home` or holds it, after resolving symlinks
/// as far as the paths exist.
pub fn overlaps_home(root: &Path, home: &Path) -> bool {
    let (root, home) = (resolved(root), resolved(home));
    root.starts_with(&home) || home.starts_with(&root)
}

/// Whether a workspace probe may answer about `candidate`: an absolute path
/// without `..` that, resolved as far as it exists, lies under one of
/// `roots` and outside `excluded` (the product home).
pub fn admitted_probe_path(roots: &[PathBuf], excluded: &Path, candidate: &Path) -> bool {
    if !candidate.is_absolute()
        || candidate
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return false;
    }
    let candidate = resolved(candidate);
    !candidate.starts_with(resolved(excluded))
        && roots
            .iter()
            .any(|root| candidate.starts_with(resolved(root)))
}

/// `path` with its longest existing ancestor resolved and the rest kept.
fn resolved(path: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut existing = path;
    loop {
        if let Ok(canonical) = existing.canonicalize() {
            return rest
                .iter()
                .rev()
                .fold(canonical, |path, part| path.join(part));
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_owned());
                existing = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// Whether `candidate` lies under one of `roots` and neither inside nor
/// around `excluded` (the product home), after resolving symlinks.
pub fn admitted_workspace(roots: &[PathBuf], excluded: &Path, candidate: &Path) -> bool {
    let Ok(candidate) = candidate.canonicalize() else {
        return false;
    };
    if let Ok(excluded) = excluded.canonicalize()
        && (candidate.starts_with(&excluded) || excluded.starts_with(&candidate))
    {
        return false;
    }
    roots.iter().any(|root| {
        root.canonicalize()
            .is_ok_and(|root| candidate.starts_with(root))
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "unit tests")]
mod tests;
