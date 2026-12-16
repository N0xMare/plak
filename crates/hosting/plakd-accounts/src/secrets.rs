//! The product home's secret files: API keys (environment > file > unset)
//! and the named secret shelves, all private to the current user.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::home::{self, SecretHome, SecretShelf};
use crate::private_read;
use crate::{AccountAdmissionError, AccountRef, ServiceKey, Vertical};

/// Byte bound on one API key.
pub const MAX_API_KEY_BYTES: usize = 16 * 1024;

/// Whether a failed key write could already have changed the credential.
#[derive(Debug)]
pub enum ApiKeyWriteError {
    Refused(String),
    OutcomeUnknown(String),
}

impl From<String> for ApiKeyWriteError {
    fn from(message: String) -> Self {
        Self::Refused(message)
    }
}

impl std::fmt::Display for ApiKeyWriteError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(message) | Self::OutcomeUnknown(message) => formatter.write_str(message),
        }
    }
}
impl std::error::Error for ApiKeyWriteError {}

/// API-key account ids (not OAuth subscription accounts), including the
/// service keys ([`ServiceKey`]). `openai-compat` has one optional key: the
/// bearer the credential gateway sends to its configured endpoint.
#[must_use]
pub fn is_api_key_account(account: &str) -> bool {
    ServiceKey::parse(account).is_some()
        || is_mcp_key_account(account)
        || account
            .parse::<AccountRef>()
            .is_ok_and(|account| account.vertical().is_api())
}

/// Whether `account` is an MCP server's bearer account, `mcp-<id>`, which
/// the credential gateway relays to that server's one pinned URL. Its key
/// lives in the file store only; no environment variable overrides it.
#[must_use]
pub fn is_mcp_key_account(account: &str) -> bool {
    account.len() <= 32
        && account.strip_prefix("mcp-").is_some_and(|server| {
            server
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_lowercase)
                && server
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        })
}

#[must_use]
pub fn env_var_for_account(account: &str) -> Option<&'static str> {
    if let Some(service) = ServiceKey::parse(account) {
        return Some(service.env_var());
    }
    let account: AccountRef = account.parse().ok()?;
    if account.is_named() {
        return None;
    }
    match account.vertical() {
        Vertical::OpenAi => Some("OPENAI_API_KEY"),
        Vertical::XaiApi => Some("XAI_API_KEY"),
        Vertical::Anthropic => Some("ANTHROPIC_API_KEY"),
        Vertical::OpenRouter => Some("OPENROUTER_API_KEY"),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeySource {
    Env,
    File,
    Missing,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KeyStatus {
    pub account: String,
    pub source: KeySource,
    pub fingerprint: Option<String>,
    /// Set when a process environment variable is the winning source.
    pub env_var: Option<&'static str>,
    /// File-store fingerprint when an environment variable shadows it.
    pub shadowed_file_fingerprint: Option<String>,
}

/// Missing-key diagnostic names the provider, `plakd key set`, and its environment variable.
#[must_use]
pub fn missing_api_key_message(account: &str) -> String {
    // The Amp token is held only by the credential gateway.
    let (name, key_account, command) = match account {
        "openai" => ("OpenAI", "openai", "plakd"),
        "xai-api" => ("xAI", "xai-api", "plakd"),
        "anthropic" => ("Anthropic", "anthropic", "plakd"),
        "openrouter" => ("OpenRouter", "openrouter", "plakd"),
        "amp" => ("Amp", "amp", "plak-gateway"),
        other => (other, other, "plakd"),
    };
    let fix = format!("{name} API key is not set; run `{command} key set {key_account}`");
    match env_var_for_account(account) {
        Some(env) => format!("{fix} or set {env} in the gateway service's environment"),
        None => fix,
    }
}

/// Resolve API key: environment wins over file store.
pub fn resolve_api_key(paths: &dyn SecretHome, account: &str) -> Result<Option<String>, String> {
    if !is_api_key_account(account) {
        return Err(format!(
            "account `{account}` is not an API-key account; use plakd login for OAuth accounts"
        ));
    }
    if let Some((shelf, name)) = named_shelf(account)? {
        return Ok(
            read_shelf_secret(paths, shelf, &name)?.map(|secret| secret.expose_secret().to_owned())
        );
    }
    if let Some(name) = env_var_for_account(account)
        && std::env::var_os(name).is_some()
    {
        let value = std::env::var(name)
            .map_err(|_| format!("{name} is not valid Unicode; refusing credential fallback"))?;
        if value.is_empty() || value.len() > MAX_API_KEY_BYTES {
            return Err(format!(
                "{name} is empty or too large; refusing credential fallback"
            ));
        }
        return Ok(Some(value));
    }
    let path = home::api_key_file(
        paths.home(),
        if account == "xai-api" { "xai" } else { account },
    );
    let Some(buf) = read_api_key_file(paths, &path)? else {
        return Ok(None);
    };
    let value = buf.trim().to_owned();
    if value.is_empty() {
        return Ok(None);
    }
    Ok(Some(value))
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "the key is consumed and zeroized when the write returns"
)]
pub fn set_api_key(
    paths: &dyn SecretHome,
    account: &str,
    key: zeroize::Zeroizing<String>,
) -> Result<(), ApiKeyWriteError> {
    if !is_api_key_account(account) {
        return Err(format!(
            "account `{account}` is not an API-key account; use plakd login for OAuth accounts"
        )
        .into());
    }
    refuse_env_override(account)?;
    if key.len() > MAX_API_KEY_BYTES {
        return Err("API key is empty or too large".to_owned().into());
    }
    let key = key.trim();
    if key.is_empty() || key.len() > MAX_API_KEY_BYTES || key.chars().any(char::is_control) {
        return Err("API key is empty or too large".to_owned().into());
    }
    if let Some((shelf, name)) = named_shelf(account)? {
        return store_shelf_secret(paths, shelf, &name, key, true).map(|_| ());
    }
    paths.ensure_layout()?;
    let path = home::api_key_file(
        paths.home(),
        if account == "xai-api" { "xai" } else { account },
    );
    write_private_file(&path, key.as_bytes())?;
    Ok(())
}

pub fn clear_api_key(paths: &dyn SecretHome, account: &str) -> Result<bool, ApiKeyWriteError> {
    if !is_api_key_account(account) {
        return Err(format!("account `{account}` is not an API-key account").into());
    }
    refuse_env_override(account)?;
    if let Some((shelf, name)) = named_shelf(account)? {
        return remove_shelf_secret(paths, shelf, &name).map_err(Into::into);
    }
    let path = home::api_key_file(
        paths.home(),
        if account == "xai-api" { "xai" } else { account },
    );
    if !path.is_file() {
        return Ok(false);
    }
    fs::remove_file(&path).map_err(|_| "could not remove API key file".to_owned())?;
    Ok(true)
}

pub fn key_status(paths: &dyn SecretHome, account: &str) -> Result<KeyStatus, String> {
    if !is_api_key_account(account) {
        return Err(format!("account `{account}` is not an API-key account"));
    }
    if let Some(name) = env_var_for_account(account)
        && std::env::var_os(name).is_some()
    {
        let value = std::env::var(name)
            .map_err(|_| format!("{name} is not valid Unicode; refusing credential fallback"))?;
        if value.is_empty() || value.len() > MAX_API_KEY_BYTES {
            return Err(format!(
                "{name} is empty or too large; refusing credential fallback"
            ));
        }
        return Ok(KeyStatus {
            account: account.to_owned(),
            source: KeySource::Env,
            fingerprint: Some(fingerprint(&value)),
            env_var: Some(name),
            shadowed_file_fingerprint: file_fingerprint_if_present(paths, account),
        });
    }
    match resolve_api_key(paths, account)? {
        Some(value) => Ok(KeyStatus {
            account: account.to_owned(),
            source: KeySource::File,
            fingerprint: Some(fingerprint(&value)),
            env_var: None,
            shadowed_file_fingerprint: None,
        }),
        None => Ok(KeyStatus {
            account: account.to_owned(),
            source: KeySource::Missing,
            fingerprint: None,
            env_var: None,
            shadowed_file_fingerprint: None,
        }),
    }
}

/// The shelf and name of a named route account's key; `None` for a default
/// account or a service key, whose key is the home's key file.
fn named_shelf(account: &str) -> Result<Option<(SecretShelf, String)>, String> {
    if ServiceKey::parse(account).is_some() || is_mcp_key_account(account) {
        return Ok(None);
    }
    let selected: AccountRef = account
        .parse()
        .map_err(|error: AccountAdmissionError| error.to_string())?;
    Ok(selected.name().map(|name| {
        (
            SecretShelf::Api(selected.vertical()),
            name.as_str().to_owned(),
        )
    }))
}

#[must_use]
pub fn overriding_env_var(account: &str) -> Option<&'static str> {
    env_var_for_account(account).filter(|name| std::env::var_os(name).is_some())
}

fn refuse_env_override(account: &str) -> Result<(), String> {
    if let Some(name) = overriding_env_var(account) {
        return Err(format!(
            "{name} is set in the process environment and still wins over the file store; unset {name} (Plak never loads .env); no file change"
        ));
    }
    Ok(())
}

fn read_api_key_file(paths: &dyn SecretHome, path: &Path) -> Result<Option<String>, String> {
    let Some(directory) = private_read::directory(paths.home(), &home::secrets_dir(paths.home()))?
    else {
        return Ok(None);
    };
    let name = path.file_name().ok_or("API key file has no name")?;
    private_read::read(&directory, name)
        .map(|value| value.map(|value| value.expose_secret().to_owned()))
}

fn file_fingerprint_if_present(paths: &dyn SecretHome, account: &str) -> Option<String> {
    let path = home::api_key_file(
        paths.home(),
        if account == "xai-api" { "xai" } else { account },
    );
    let buf = read_api_key_file(paths, &path).ok()??;
    let value = buf.trim();
    if value.is_empty() {
        return None;
    }
    Some(fingerprint(value))
}

fn fingerprint(secret: &str) -> String {
    use std::fmt::Write as _;

    use sha2::{Digest as _, Sha256};
    let digest = Sha256::digest(secret.as_bytes());
    let hex = digest.iter().take(4).fold(String::new(), |mut acc, b| {
        let _ = write!(acc, "{b:02x}");
        acc
    });
    format!("sha256:{hex}")
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), ApiKeyWriteError> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err("refusing to write API key through a symlink"
            .to_owned()
            .into());
    }
    let staging =
        random_staging_path(path).map_err(|_| "could not write API key file".to_owned())?;
    if write_new_private_file(&staging, bytes).is_err() {
        let _ = fs::remove_file(&staging);
        return Err("could not write API key file".to_owned().into());
    }
    if fs::rename(&staging, path).is_err() {
        let _ = fs::remove_file(&staging);
        return Err("could not write API key file".to_owned().into());
    }
    if let Some(parent) = path.parent() {
        #[cfg(unix)]
        {
            use rustix::fs::{Mode, OFlags, open};
            open(
                parent,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map(fs::File::from)
            .map_err(std::io::Error::from)
            .and_then(|dir| dir.sync_all())
            .map_err(|_| {
                ApiKeyWriteError::OutcomeUnknown("could not sync the secrets directory".into())
            })?;
        }
        #[cfg(not(unix))]
        {
            fs::File::open(parent)
                .and_then(|dir| dir.sync_all())
                .map_err(|_| {
                    ApiKeyWriteError::OutcomeUnknown("could not sync the secrets directory".into())
                })?;
        }
    }
    Ok(())
}

fn random_staging_path(path: &Path) -> Result<PathBuf, String> {
    #[cfg(unix)]
    plakous::auth::private_temps::sweep_hex_siblings(path);
    let mut entropy = [0_u8; 16];
    getrandom::fill(&mut entropy).map_err(|error| error.to_string())?;
    let mut suffix = String::with_capacity(entropy.len() * 2);
    for byte in entropy {
        use std::fmt::Write as _;
        let _ = write!(suffix, "{byte:02x}");
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("secret");
    Ok(path.with_file_name(format!(".{name}.{suffix}.tmp")))
}

pub use crate::private_read::{MAX_NAMED_SECRET_BYTES, NamedSecret, validate_secret_name};

/// Stores `value` as `<home>/secrets/named/<name>.secret`, mode 0600, by an
/// exclusive temporary file renamed over any previous value.
pub fn set_named_secret(paths: &dyn SecretHome, name: &str, value: &str) -> Result<(), String> {
    set_shelf_secret(paths, SecretShelf::Named, name, value)
}

/// Stores `value` on `shelf`, as [`set_named_secret`] does on its own.
pub fn set_shelf_secret(
    paths: &dyn SecretHome,
    shelf: SecretShelf,
    name: &str,
    value: &str,
) -> Result<(), String> {
    store_shelf_secret(paths, shelf, name, value, true)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// Stores one secret on `shelf` only when it has none of that name: `true`
/// when this call created it, `false` when one was already there (another
/// process created it first). Never replaces a secret.
///
/// # Errors
///
/// As [`set_shelf_secret`].
pub fn create_shelf_secret(
    paths: &dyn SecretHome,
    shelf: SecretShelf,
    name: &str,
    value: &str,
) -> Result<bool, String> {
    store_shelf_secret(paths, shelf, name, value, false).map_err(|error| error.to_string())
}

/// Writes a private staging file, then renames it over `name` (`replace`)
/// or links it in only when `name` is absent; `false` when it was present.
fn store_shelf_secret(
    paths: &dyn SecretHome,
    shelf: SecretShelf,
    name: &str,
    value: &str,
    replace: bool,
) -> Result<bool, ApiKeyWriteError> {
    validate_secret_name(name)?;
    let value = value.trim();
    if value.is_empty() || value.len() > MAX_NAMED_SECRET_BYTES {
        return Err(
            format!("secret value is empty or larger than {MAX_NAMED_SECRET_BYTES} bytes").into(),
        );
    }
    if value.chars().any(char::is_control) {
        return Err("secret value has a control character".to_owned().into());
    }
    home::ensure_secret_shelf_dir(paths, shelf)?;
    let path = home::secret_shelf_file(paths.home(), shelf, name);
    if let Ok(meta) = fs::symlink_metadata(&path)
        && meta.file_type().is_symlink()
    {
        return Err("refusing to write secret through a symlink"
            .to_owned()
            .into());
    }
    let staging =
        random_staging_path(&path).map_err(|_| "could not store the secret".to_owned())?;
    let written = write_new_private_file(&staging, value.as_bytes()).and_then(|()| {
        if replace {
            return fs::rename(&staging, &path)
                .map(|()| true)
                .map_err(|_| "could not store the secret".to_owned());
        }
        // The rename fails when the name exists, so a concurrent creator's
        // secret is never replaced.
        match rustix::fs::renameat_with(
            rustix::fs::CWD,
            &staging,
            rustix::fs::CWD,
            &path,
            rustix::fs::RenameFlags::NOREPLACE,
        ) {
            Ok(()) => Ok(true),
            Err(rustix::io::Errno::EXIST) => {
                let _ = fs::remove_file(&staging);
                Ok(false)
            }
            Err(_) => Err("could not store the secret".to_owned()),
        }
    });
    if written.is_err() {
        let _ = fs::remove_file(&staging);
    }
    let created = written?;
    fs::File::open(home::secret_shelf_dir(paths.home(), shelf))
        .and_then(|dir| dir.sync_all())
        .map_err(|_| {
            ApiKeyWriteError::OutcomeUnknown("could not sync the secrets directory".into())
        })?;
    Ok(created)
}

/// Removes one named secret. `false` when there was none.
pub fn remove_named_secret(paths: &dyn SecretHome, name: &str) -> Result<bool, String> {
    remove_shelf_secret(paths, SecretShelf::Named, name)
}

/// Removes one secret from `shelf`. `false` when there was none.
pub fn remove_shelf_secret(
    paths: &dyn SecretHome,
    shelf: SecretShelf,
    name: &str,
) -> Result<bool, String> {
    validate_secret_name(name)?;
    if !home::verify_secret_shelf_dir(paths.home(), shelf)? {
        return Ok(false);
    }
    match fs::remove_file(home::secret_shelf_file(paths.home(), shelf, name)) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err("could not remove the secret".to_owned()),
    }
}

/// The stored secret names, sorted. Never a value.
pub fn list_named_secrets(paths: &dyn SecretHome) -> Result<Vec<String>, String> {
    list_shelf_secrets(paths, SecretShelf::Named)
}

/// The names stored on `shelf`, sorted. Never a value.
pub fn list_shelf_secrets(
    paths: &dyn SecretHome,
    shelf: SecretShelf,
) -> Result<Vec<String>, String> {
    list_shelf_secrets_bounded(paths, shelf, usize::MAX).map(|(names, _, _)| names)
}

/// Counts raw directory entries, including invalid names, against the bound.
pub fn list_shelf_secrets_bounded(
    paths: &dyn SecretHome,
    shelf: SecretShelf,
    maximum: usize,
) -> Result<(Vec<String>, usize, bool), String> {
    if !home::verify_secret_shelf_dir(paths.home(), shelf)? {
        return Ok((Vec::new(), 0, false));
    }
    let entries = fs::read_dir(home::secret_shelf_dir(paths.home(), shelf))
        .map_err(|_| "could not read the secrets directory".to_owned())?;
    let mut names = Vec::new();
    let mut count = 0;
    let mut truncated = false;
    for (index, entry) in entries.enumerate() {
        if index >= maximum {
            truncated = true;
            break;
        }
        let entry = entry.map_err(|_| "could not read the secrets directory".to_owned())?;
        count += 1;
        let file_name = entry.file_name();
        let Some(name) = file_name
            .to_str()
            .and_then(|file| file.strip_suffix(".secret"))
        else {
            continue;
        };
        if validate_secret_name(name).is_ok() {
            names.push(name.to_owned());
        }
    }
    names.sort();
    Ok((names, count, truncated))
}

/// One named secret, or `None` when it is not stored. The directory chain and
/// the file must be private to the current user: a file other users could
/// read is refused, never used.
pub fn read_named_secret(
    paths: &dyn SecretHome,
    name: &str,
) -> Result<Option<NamedSecret>, String> {
    read_shelf_secret(paths, SecretShelf::Named, name)
}

/// One secret from `shelf`, under [`read_named_secret`]'s rules.
pub fn read_shelf_secret(
    paths: &dyn SecretHome,
    shelf: SecretShelf,
    name: &str,
) -> Result<Option<NamedSecret>, String> {
    validate_secret_name(name)?;
    if matches!(shelf, SecretShelf::Api(vertical) if !vertical.is_api()) {
        return Err("subscription accounts do not have API key shelves".into());
    }
    let Some(directory) =
        private_read::directory(paths.home(), &home::secret_shelf_dir(paths.home(), shelf))?
    else {
        return Ok(None);
    };
    private_read::read(&directory, std::ffi::OsStr::new(&format!("{name}.secret")))
}

/// Exclusively creates `path` 0600 (`O_CREAT | O_EXCL | O_NOFOLLOW`) and writes and syncs `bytes`.
fn write_new_private_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    #[cfg(unix)]
    let mut file = {
        use rustix::fs::{Mode, OFlags, open};
        open(
            path,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )
        .map(fs::File::from)
        .map_err(|_| "could not store the secret".to_owned())?
    };
    #[cfg(not(unix))]
    let mut file = {
        use std::fs::OpenOptions;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|_| "could not store the secret".to_owned())?
    };
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|_| "could not store the secret".to_owned())
}

#[cfg(test)]
mod tests;
