//! The runner home on a runner machine (spec 02 §2.1): `$PLAK_HOME/runner/`
//! with its `runner.toml`, its stable runner id, the owner floors, the
//! private socket directory and the detached daemon's log.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::path::{Component, Path, PathBuf};

use rustix::fs::{self, Mode, OFlags};
use serde::Deserialize;

use plakous::runner::protocol::VersionTriple;
use plakous_model::private_fs;

use crate::Failure;

/// How long a runner with nothing to keep stays up after its last host.
const DEFAULT_IDLE_EXIT_SECONDS: u64 = 300;
/// Maximum byte length of a named edge in `[edges.<name>]`.
pub const MAX_EDGE_NAME_LEN: usize = 64;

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
    /// The host identities paired with this runner (`plak-runner allow`).
    #[serde(default)]
    pub hosts: Vec<String>,
    /// How long the daemon stays up with nothing to keep, in seconds.
    pub idle_exit_seconds: Option<u64>,
    pub(crate) edge: Option<crate::edge::UplinkConfig>,
    #[serde(default)]
    pub(crate) edges: BTreeMap<String, crate::edge::UplinkConfig>,
    /// Optional direct read-only telemetry listener (`[telemetry]`).
    #[serde(default)]
    pub telemetry: Option<crate::telemetry::TelemetryConfig>,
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
            .join(crate::daemon::protocol_key(&self.version))
    }

    /// Pins the protocol before opening any mutable state: builds of one
    /// protocol share it, and a shortened filesystem-key collision fails
    /// closed rather than sharing owner floors.
    pub fn prepare_build(&self) -> crate::Result<File> {
        let path = self.build_directory();
        let directory = private_directory(&path, &self.root)
            .map_err(|error| Failure::new(format!("{}: {error}", path.display())))?;
        prepare_build(&directory, &self.version)?;
        Ok(directory)
    }
}

fn prepare_build(directory: &File, version: &VersionTriple) -> crate::Result<()> {
    let identity_lock = File::from(
        fs::openat(
            directory,
            "version.lock",
            OFlags::WRONLY | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|error| Failure::new(error.to_string()))?,
    );
    identity_lock
        .lock()
        .map_err(|error| Failure::new(error.to_string()))?;
    match read_at(directory, Path::new("version.json")) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let bytes =
                serde_json::to_vec(version).map_err(|error| Failure::new(error.to_string()))?;
            write_private(directory, Path::new("version.json"), &bytes)
                .map_err(|error| Failure::new(error.to_string()))?;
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
        let text = match private_fs::open_directory(&self.root)
            .and_then(|directory| read_text_at(&directory, "runner.toml"))
        {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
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

/// A `runner.toml` that does not parse, located by line and column. The
/// parser's own message is left out: it can quote the line, and the file
/// can hold an edge key.
fn invalid_config(text: &str, span: Option<std::ops::Range<usize>>) -> Failure {
    let Some(start) = span.map(|span| span.start.min(text.len())) else {
        return Failure::new("runner.toml is invalid");
    };
    let before = &text.as_bytes()[..start];
    let line_start = before
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |newline| newline + 1);
    let line = before.split(|byte| *byte == b'\n').count();
    let column = text
        .get(line_start..start)
        .map_or(start - line_start, |prefix| prefix.chars().count())
        + 1;
    Failure::new(format!(
        "runner.toml is invalid at line {line}, column {column}"
    ))
}

pub(crate) fn parse_config(text: &str) -> crate::Result<RunnerToml> {
    let config: RunnerToml =
        toml::from_str(text).map_err(|error| invalid_config(text, error.span()))?;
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
    if config.edge.is_some() && !config.edges.is_empty() {
        return Err(Failure::new(
            "runner.toml cannot configure both [edge] and [edges]",
        ));
    }
    if let Some(edge) = &config.edge {
        edge.validate()
            .map_err(|_| Failure::new("runner.toml: invalid edge configuration"))?;
    }
    let mut seen_urls = BTreeSet::new();
    let mut seen_host_keys = BTreeSet::new();
    for (name, edge) in &config.edges {
        validate_edge_name(name)?;
        edge.validate().map_err(|_| {
            Failure::new(format!(
                "runner.toml: invalid edge configuration for [edges.{name}]"
            ))
        })?;
        if !seen_urls.insert(edge.url()) {
            return Err(Failure::new(
                "runner.toml: duplicate edge relay url across [edges]",
            ));
        }
        for key in edge.host_key_values() {
            if !seen_host_keys.insert(key) {
                return Err(Failure::new(
                    "runner.toml: duplicate edge host_key across [edges]",
                ));
            }
        }
    }
    if let Some(telemetry) = &config.telemetry {
        telemetry.validate()?;
        if config
            .edge
            .as_ref()
            .is_some_and(|edge| edge.key_file() == telemetry.key_file)
            || config
                .edges
                .values()
                .any(|edge| edge.key_file() == telemetry.key_file)
        {
            return Err(Failure::new(
                "runner.toml: [telemetry].key_file must differ from every [edge] key_file",
            ));
        }
    }
    Ok(config)
}

pub(crate) fn validate_config_text(text: &str) -> crate::Result<()> {
    parse_config(text).map(|_| ())
}

/// Validates a named edge key for `[edges.<name>]`: non-empty bounded safe
/// ASCII `[a-z0-9][a-z0-9_-]*` so lock and state names cannot traverse paths.
pub fn validate_edge_name(name: &str) -> crate::Result<()> {
    let bytes = name.as_bytes();
    if !(1..=MAX_EDGE_NAME_LEN).contains(&bytes.len())
        || !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        || !bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
    {
        return Err(Failure::new(
            "invalid edge name: expected 1..=64 ASCII [a-z0-9][a-z0-9_-]*",
        ));
    }
    Ok(())
}

impl RunnerHome {
    /// This runner's stable identity, created on first use.
    pub fn runner_id(&self) -> crate::Result<String> {
        read_or_create_id(&self.root, "runner-id", "r-")
    }

    /// Adds `host_id` to the allowlist in `runner.toml`, keeping the rest of
    /// the file as written. Returns whether it was new.
    #[cfg(test)]
    pub(crate) fn allow(&self, host_id: &str, edge_key: Option<&str>) -> crate::Result<bool> {
        self.allow_edge(host_id, edge_key, None)
    }

    /// Adds `host_id` to the allowlist and optionally pins `edge_key` on
    /// `[edge]` or `[edges.<edge_name>]`. Returns whether it was new.
    pub(crate) fn allow_edge(
        &self,
        host_id: &str,
        edge_key: Option<&str>,
        edge_name: Option<&str>,
    ) -> crate::Result<bool> {
        self.update_consent(host_id, edge_key, edge_name, |_| Ok(false), |_| Ok(()))
            .map(|(added, ())| added)
    }

    pub(crate) fn existing_runner_id(&self) -> crate::Result<Option<String>> {
        match private_fs::open_directory(&self.root) {
            Ok(dir) => read_id(&dir, "runner-id"),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Failure::new(e.to_string())),
        }
    }

    pub(crate) fn update_consent<T>(
        &self,
        host_id: &str,
        edge_key: Option<&str>,
        edge_name: Option<&str>,
        edit: impl FnOnce(&mut toml_edit::DocumentMut) -> crate::Result<bool>,
        prepare: impl FnOnce(&File) -> crate::Result<T>,
    ) -> crate::Result<(bool, T)> {
        validate_host_id(host_id)?;
        if let Some(name) = edge_name {
            validate_edge_name(name)?;
        }
        if let Some(key) = edge_key {
            crate::edge::public_key(key)
                .map_err(|_| Failure::new("invalid runner edge public key"))?;
        }
        let directory = private_directory(&self.root, &self.root).map_err(|error| {
            Failure::new(format!("runner consent could not be opened: {error}"))
        })?;
        directory.lock().map_err(|error| {
            Failure::new(format!("runner consent could not be locked: {error}"))
        })?;
        let path = self.config_path();
        let text = match read_text_at(&directory, "runner.toml") {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            Err(error) => {
                return Err(Failure::new(format!(
                    "{} could not be read: {error}",
                    path.display()
                )));
            }
        };
        let mut document: toml_edit::DocumentMut = text
            .parse()
            .map_err(|error: toml_edit::TomlError| invalid_config(&text, error.span()))?;
        let edited = edit(&mut document)?;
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
            let edge = target_edge_table_mut(&mut document, host_id, edge_name)?;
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
        let updated = document.to_string();
        if changed || edited {
            parse_config(&updated)?;
        }
        let result = prepare(&directory)?;
        if changed || edited {
            write_private(&directory, Path::new("runner.toml"), updated.as_bytes()).map_err(
                |error| Failure::new(format!("{} could not be written: {error}", path.display())),
            )?;
        }
        Ok((changed, result))
    }
}

fn target_edge_table_mut<'a>(
    document: &'a mut toml_edit::DocumentMut,
    host_id: &str,
    edge_name: Option<&str>,
) -> crate::Result<&'a mut dyn toml_edit::TableLike> {
    if let Some(name) = edge_name {
        let edge = document
            .get_mut("edges")
            .and_then(toml_edit::Item::as_table_like_mut)
            .and_then(|edges| edges.get_mut(name))
            .and_then(toml_edit::Item::as_table_like_mut)
            .ok_or_else(|| {
                Failure::new(format!(
                    "configure [edges.{name}] in runner.toml before granting edge consent"
                ))
            })?;
        let url_home = edge
            .get("url")
            .and_then(toml_edit::Item::as_str)
            .and_then(crate::edge::relay_home);
        if url_home.as_deref() != Some(host_id) {
            return Err(Failure::new(format!(
                "[edges.{name}] relay url does not target host {host_id}"
            )));
        }
        return Ok(edge);
    }
    if document.get("edge").is_some() {
        return document
            .get_mut("edge")
            .and_then(toml_edit::Item::as_table_like_mut)
            .ok_or_else(|| {
                Failure::new("configure [edge] in runner.toml before granting edge consent")
            });
    }
    if let Some(edges) = document
        .get("edges")
        .and_then(toml_edit::Item::as_table_like)
    {
        let matches: Vec<String> = edges
            .iter()
            .filter_map(|(name, item)| {
                let url = item.as_table_like()?.get("url")?.as_str()?;
                (crate::edge::relay_home(url).as_deref() == Some(host_id)).then(|| name.to_owned())
            })
            .collect();
        return match matches.as_slice() {
            [only] => document
                .get_mut("edges")
                .and_then(toml_edit::Item::as_table_like_mut)
                .and_then(|table| table.get_mut(only))
                .and_then(toml_edit::Item::as_table_like_mut)
                .ok_or_else(|| {
                    Failure::new(format!(
                        "configure [edges.{only}] in runner.toml before granting edge consent"
                    ))
                }),
            [] => Err(Failure::new(
                "configure [edge] or [edges.<name>] in runner.toml before granting edge consent",
            )),
            _ => Err(Failure::new(
                "multiple [edges] entries match this host id; pass --name <edge>",
            )),
        };
    }
    Err(Failure::new(
        "configure [edge] in runner.toml before granting edge consent",
    ))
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
    let directory =
        private_fs::open_directory(home).map_err(|error| Failure::new(error.to_string()))?;
    let host_id = read_id(&directory, "host-id")?.ok_or_else(|| {
        Failure::new("host upgrade requires the source home's existing host identity")
    })?;
    validate_host_id(&host_id)?;
    Ok(host_id)
}

/// A host identity as `plak-runner allow` takes it: a lowercase uuid.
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
    let parent =
        private_directory(directory, directory).map_err(|error| Failure::new(error.to_string()))?;
    if let Some(id) = read_id(&parent, name)? {
        return Ok(id);
    }
    let id = format!("{prefix}{}", uuid::Uuid::new_v4().hyphenated());
    // Written whole and synced under a name no other first use shares, then
    // linked into place, which fails when a concurrent first use won: a crash
    // leaves no partial id, and every racer returns the id the file holds.
    let linked = stage_and_link(&parent, name, format!("{id}\n").as_bytes());
    let created = |error: io::Error| {
        Failure::new(format!("{} could not be created: {error}", path.display()))
    };
    match linked {
        Ok(()) => {
            parent.sync_all().map_err(created)?;
            Ok(id)
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => read_id(&parent, name)?
            .ok_or_else(|| Failure::new(format!("{} vanished", path.display()))),
        Err(error) => Err(created(error)),
    }
}

fn read_id(directory: &File, name: &str) -> crate::Result<Option<String>> {
    match read_text_at(directory, name) {
        Ok(text) => {
            let id = text.trim().to_owned();
            if id.is_empty() {
                return Err(Failure::new(format!("{name} is empty")));
            }
            Ok(Some(id))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Failure::new(format!("{name} could not be read: {error}"))),
    }
}

fn stage_and_link(directory: &File, name: &str, bytes: &[u8]) -> io::Result<()> {
    let staged = format!(".{name}.{}", uuid::Uuid::new_v4().simple());
    let mut file = File::from(fs::openat(
        directory,
        &staged,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    let result = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::linkat(directory, &staged, directory, name, fs::AtFlags::empty())?;
        Ok(())
    })();
    let _ = fs::unlinkat(directory, &staged, fs::AtFlags::empty());
    result
}

/// Opens `path`, creating missing directories with mode 0700. Each directory
/// at or below `private_root` must be a real directory of this user's and is
/// closed to everyone else; shared ancestors above it are left unchanged.
pub(crate) fn private_directory(path: &Path, private_root: &Path) -> io::Result<File> {
    use std::os::unix::fs::MetadataExt as _;
    let mut directory =
        private_fs::open_directory(Path::new(if path.is_absolute() { "/" } else { "." }))?;
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component);
        let name = match component {
            Component::RootDir | Component::CurDir => continue,
            Component::Normal(name) => name,
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        };
        // Links above the private root are the system's or the user's, such
        // as macOS's /var; at and below it they are refused.
        let private = current.starts_with(private_root);
        let flags = OFlags::RDONLY
            | OFlags::DIRECTORY
            | OFlags::CLOEXEC
            | if private {
                OFlags::NOFOLLOW
            } else {
                OFlags::empty()
            };
        let open = || fs::openat(&directory, name, flags, Mode::empty());
        directory = match open() {
            Err(rustix::io::Errno::NOENT) => {
                match fs::mkdirat(&directory, name, Mode::RWXU) {
                    Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                    Err(error) => return Err(error.into()),
                }
                open()?
            }
            result => result?,
        }
        .into();
        if private {
            let metadata = directory.metadata()?;
            if metadata.uid() != rustix::process::geteuid().as_raw() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("{} belongs to another user", current.display()),
                ));
            }
            if metadata.mode() & 0o7777 != 0o700 {
                fs::fchmod(&directory, Mode::RWXU)?;
            }
        }
    }
    Ok(directory)
}

pub(crate) fn open_private_append(directory: &File, name: &Path) -> io::Result<File> {
    let mode = Mode::RUSR | Mode::WUSR;
    let file = fs::openat(
        directory,
        name,
        OFlags::WRONLY
            | OFlags::CREATE
            | OFlags::APPEND
            | OFlags::NOFOLLOW
            | OFlags::NONBLOCK
            | OFlags::CLOEXEC,
        mode,
    )?;
    let file = File::from(file);
    check_private_file(&file, name)?;
    fs::fchmod(&file, mode)?;
    Ok(file)
}

pub(crate) fn check_private_file(file: &File, name: &Path) -> io::Result<()> {
    let stat = fs::fstat(file)?;
    if stat.st_uid != rustix::process::geteuid().as_raw()
        || fs::FileType::from_raw_mode(stat.st_mode) != fs::FileType::RegularFile
        || stat.st_nlink != 1
    {
        return Err(io::Error::other(format!(
            "{} must be an owned single-link regular file",
            name.display()
        )));
    }
    Ok(())
}

fn read_text_at(directory: &File, name: &str) -> io::Result<String> {
    String::from_utf8(read_at(directory, Path::new(name))?)
        .map_err(|_| io::ErrorKind::InvalidData.into())
}

pub(crate) fn read_at(directory: &File, name: &Path) -> io::Result<Vec<u8>> {
    let mut file = File::from(fs::openat(
        directory,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?);
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub(crate) fn write_private(directory: &File, name: &Path, bytes: &[u8]) -> io::Result<()> {
    let temporary = stage_name(directory);
    private_fs::write_at(
        directory,
        name.as_os_str(),
        temporary.as_ref(),
        bytes,
        |_| Ok(()),
    )
    .map_err(io::Error::other)
}

/// A private staging file beside `parent`'s published files, after a
/// best-effort sweep of day-old staging files a crash left behind.
fn stage_name(parent: &File) -> String {
    const PREFIX: &str = ".runner-write-";
    sweep_stale(parent, |name| {
        name.strip_prefix(PREFIX).is_some_and(|suffix| {
            matches!(suffix.len(), 6 | 32)
                && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
    });
    format!("{PREFIX}{}", uuid::Uuid::new_v4().simple())
}

/// Removes at most 64 of this user's private regular files in `directory`
/// whose names `matches` and that were last changed over a day ago.
fn sweep_stale(directory: &File, matches: impl Fn(&str) -> bool) {
    const MIN_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
    let Some(cutoff) = std::time::SystemTime::now().checked_sub(MIN_AGE) else {
        return;
    };
    let Ok(cutoff) = cutoff.duration_since(std::time::UNIX_EPOCH) else {
        return;
    };
    let cutoff = i64::try_from(cutoff.as_secs()).unwrap_or(i64::MAX);
    let uid = rustix::process::geteuid().as_raw();
    let Ok(entries) = fs::Dir::read_from(directory) else {
        return;
    };
    let mut removed = 0;
    for entry in entries.take(4096).map_while(Result::ok) {
        let name = entry.file_name();
        if !name.to_str().is_ok_and(&matches) {
            continue;
        }
        let Ok(metadata) = fs::statat(directory, name, fs::AtFlags::SYMLINK_NOFOLLOW) else {
            continue;
        };
        if fs::FileType::from_raw_mode(metadata.st_mode) == fs::FileType::RegularFile
            && metadata.st_uid == uid
            && !Mode::from_raw_mode(metadata.st_mode).intersects(Mode::RWXG | Mode::RWXO)
            && metadata.st_mtime < cutoff
            && metadata.st_ctime < cutoff
            && fs::unlinkat(directory, name, fs::AtFlags::empty()).is_ok()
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

/// Whether the runner may serve or probe `candidate`: an absolute path
/// without `..` that, resolved as far as it exists, lies under one of
/// `roots` and neither inside nor around any of `protected` (the product
/// home and the product's state home).
pub fn admitted(roots: &[PathBuf], protected: &[PathBuf], candidate: &Path) -> bool {
    if !candidate.is_absolute()
        || candidate
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return false;
    }
    let resolved_candidate = resolved(candidate);
    roots
        .iter()
        .any(|root| resolved_candidate.starts_with(resolved(root)))
        && !protected.iter().any(|home| overlaps_home(candidate, home))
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "unit tests")]
mod tests;
