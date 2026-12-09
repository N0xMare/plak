//! Where this machine's product home and application state home are, read
//! from the process environment, and the private layout of the home's
//! secret files. Nothing here is session authority.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

/// The operator's login home: the user skills root (`~/.agents/skills`);
/// never a product-state default.
pub fn user_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

/// The application name Plak's machines give the library, which names its
/// home variable (`PLAK_HOME`), its home (`~/.plak`), its state directory
/// (`plak`) and its client identity after it.
pub const APPLICATION: &str = "plak";

/// The product home: `$PLAK_HOME` when set, else `$HOME/.plak`.
pub fn product_home() -> Result<PathBuf, String> {
    resolve_product_home(
        std::env::var_os("PLAK_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

/// The product home `plak_home` and `home` name, both absolute.
pub fn resolve_product_home(
    plak_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<PathBuf, String> {
    if let Some(explicit) = plak_home.filter(|value| !value.is_empty()) {
        let path = PathBuf::from(explicit);
        if !path.is_absolute() {
            return Err("PLAK_HOME must be an absolute path".to_owned());
        }
        return Ok(path);
    }
    let home = home
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "HOME is unavailable".to_owned())?;
    if !home.is_absolute() {
        return Err("HOME must be an absolute path".to_owned());
    }
    Ok(home.join(".plak"))
}

/// `$XDG_STATE_HOME`, or `$HOME/.local/state`; never relative.
pub fn application_state_home() -> Result<PathBuf, String> {
    resolve_xdg_state_home(
        std::env::var_os("XDG_STATE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

pub(crate) fn resolve_xdg_state_home(
    explicit: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<PathBuf, String> {
    if let Some(explicit) = explicit.filter(|value| !value.is_empty()) {
        let path = PathBuf::from(explicit);
        if path.is_absolute() {
            return Ok(path);
        }
        return Err("XDG_STATE_HOME must be absolute".to_owned());
    }
    let home = home
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "XDG_STATE_HOME is unset and HOME is unavailable".to_owned())?;
    if !home.is_absolute() {
        return Err("HOME must be absolute".to_owned());
    }
    Ok(home.join(".local/state"))
}

/// Establish the state-using startup boundary without following or
/// repairing an injected Plak-home entry. An existing home with anything
/// in it must already be private; only a home created by this call, or an
/// empty directory the user owns (`mkdir h; PLAK_HOME=h plakd …`), has its
/// mode established, because nothing in it can have been exposed yet.
pub fn ensure_private_home(home: &Path) -> Result<(), String> {
    // `symlink_metadata(home)` does not reveal a symlink in an ancestor.
    // Refuse those too: otherwise an absolute PLAK_HOME such as
    // `/safe/link/plakd` could redirect state writes outside the
    // operator-selected namespace before the leaf is inspected.
    for ancestor in home.ancestors().skip(1) {
        let metadata = fs::symlink_metadata(ancestor)
            .map_err(|_| "could not inspect Plak home ancestry".to_owned())?;
        if metadata.file_type().is_symlink() {
            // macOS exposes `/var` and `/tmp` as symlinks into `/private/*`.
            // Reject operator-placed ancestors only.
            let ancestor = ancestor.to_string_lossy();
            if matches!(
                ancestor.as_ref(),
                "/var" | "/tmp" | "/etc" | "/private/var" | "/private/tmp" | "/private/etc"
            ) {
                continue;
            }
            return Err(format!(
                "Plak home ancestor {ancestor} is not a direct directory path; set PLAK_HOME to a path without symlinked parents"
            ));
        }
        if !metadata.file_type().is_dir() {
            return Err(format!(
                "Plak home ancestor {} is not a directory; set PLAK_HOME to a path without symlinked parents",
                ancestor.display()
            ));
        }
    }
    match fs::symlink_metadata(home) {
        Ok(_) => {
            adopt_empty_directory(home);
            require_private_directory(home, "Plak home")
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            create_private_directory(home)
                .or_else(|error| {
                    if error.kind() == std::io::ErrorKind::AlreadyExists {
                        Ok(())
                    } else {
                        Err(error)
                    }
                })
                .map_err(|_| "could not create private Plak home".to_owned())?;
            require_private_directory(home, "Plak home")
        }
        Err(_) => Err("could not inspect Plak home".to_owned()),
    }
}

/// Creates the private home and its private secrets directory: the part of
/// the product layout every secret write needs. It refuses, never repairs,
/// a home or secrets directory that is not private.
pub fn ensure_secret_layout(home: &Path) -> Result<(), String> {
    ensure_private_home(home)?;
    let secrets = secrets_dir(home);
    match fs::symlink_metadata(&secrets) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            create_private_directory(&secrets)
                .or_else(|error| {
                    if error.kind() == std::io::ErrorKind::AlreadyExists {
                        Ok(())
                    } else {
                        Err(error)
                    }
                })
                .map_err(|_| "could not create the private secrets directory".to_owned())?;
        }
        Err(_) => return Err("could not inspect plakd product directories".to_owned()),
    }
    require_private_directory(&secrets, "Plak secrets directory")
}

/// A product home whose secret files [`crate::private_read`] and, with
/// `api-keys`, `crate::secrets` read and write.
pub trait SecretHome {
    /// The product home directory.
    fn home(&self) -> &Path;

    /// Creates the private layout a secret write needs, refusing (never
    /// repairing) a home that is not private. A product home may create the
    /// rest of its layout here too.
    fn ensure_layout(&self) -> Result<(), String>;
}

/// A product home known only by its directory, as the credential gateway
/// holds it: its layout is the private home and its secrets directory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AccountHome(PathBuf);

impl AccountHome {
    /// The home at `path`; nothing is created or checked.
    #[must_use]
    pub const fn new(path: PathBuf) -> Self {
        Self(path)
    }
}

impl SecretHome for AccountHome {
    fn home(&self) -> &Path {
        &self.0
    }

    fn ensure_layout(&self) -> Result<(), String> {
        ensure_secret_layout(&self.0)
    }
}

#[must_use]
pub fn secrets_dir(home: &Path) -> PathBuf {
    home.join("secrets")
}

#[must_use]
pub fn api_key_file(home: &Path, account: &str) -> PathBuf {
    secrets_dir(home).join(format!("{account}.key"))
}

/// The directory of one shelf of named secrets.
#[must_use]
pub fn secret_shelf_dir(home: &Path, kind: SecretShelf) -> PathBuf {
    if let SecretShelf::Api(vertical) = kind {
        return secrets_dir(home).join("api").join(vertical.as_str());
    }
    secrets_dir(home).join(kind.directory())
}

/// One secret's file on `shelf`. The caller has validated `name`.
#[must_use]
pub fn secret_shelf_file(home: &Path, kind: SecretShelf, name: &str) -> PathBuf {
    secret_shelf_dir(home, kind).join(format!("{name}.secret"))
}

/// Creates the shelf's directory 0700 under the private layout, and
/// refuses one that exists but is not private, exactly as the layout
/// refuses the secrets directory itself.
pub fn ensure_secret_shelf_dir(home: &dyn SecretHome, kind: SecretShelf) -> Result<(), String> {
    home.ensure_layout()?;
    let root = home.home();
    if let SecretShelf::Api(vertical) = kind {
        if !vertical.is_api() {
            return Err("subscription accounts do not have API key shelves".into());
        }
        ensure_private_child(&secrets_dir(root).join("api"), "API secrets directory")?;
    }
    ensure_private_child(&secret_shelf_dir(root, kind), kind.label())
}

/// Whether the shelf's directory exists, verified private along with the
/// secrets directory above it. Creates nothing.
pub fn verify_secret_shelf_dir(home: &Path, kind: SecretShelf) -> Result<bool, String> {
    let dir = secret_shelf_dir(home, kind);
    match fs::symlink_metadata(&dir) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err(format!("could not inspect the {}", kind.label())),
    }
    require_private_directory(&secrets_dir(home), "Plak secrets directory")?;
    if let SecretShelf::Api(vertical) = kind {
        if !vertical.is_api() {
            return Err("subscription accounts do not have API key shelves".into());
        }
        require_private_directory(&secrets_dir(home).join("api"), "API secrets directory")?;
    }
    require_private_directory(&dir, &format!("Plak {}", kind.label()))?;
    Ok(true)
}

/// One shelf of named secrets: the host's, which `[mcp_servers.<id>]` names
/// for a server on the host, and the runner's, which a runner reads for a
/// server placed on it. A name on one shelf never resolves from the other.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SecretShelf {
    /// `secrets/api/<vertical>/`: named, file-only API accounts.
    Api(crate::Vertical),
    /// `secrets/named/` (`plakd secret set`).
    Named,
    /// `secrets/runner/` (`plakd runner secret set`).
    Runner,
    /// `secrets/web/`: the web endpoint's cookie key, which it makes itself.
    Web,
}

impl SecretShelf {
    pub(crate) const fn directory(self) -> &'static str {
        match self {
            Self::Api(_) => "api",
            Self::Named => "named",
            Self::Runner => "runner",
            Self::Web => "web",
        }
    }

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Api(_) => "API account secrets directory",
            Self::Named => "named secrets directory",
            Self::Runner => "runner secrets directory",
            Self::Web => "web secrets directory",
        }
    }
}

/// Creates `dir` 0700 when it is missing, then refuses it unless private.
fn ensure_private_child(dir: &Path, label: &str) -> Result<(), String> {
    match fs::symlink_metadata(dir) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            create_private_directory(dir)
                .or_else(|error| {
                    if error.kind() == std::io::ErrorKind::AlreadyExists {
                        Ok(())
                    } else {
                        Err(error)
                    }
                })
                .map_err(|_| format!("could not create the private {label}"))?;
        }
        Err(_) => return Err(format!("could not inspect the {label}")),
    }
    require_private_directory(dir, &format!("Plak {label}"))
}

/// Refuses `path` unless it is a directory the current user owns, mode 0700.
pub fn require_private_directory(path: &Path, label: &str) -> Result<(), String> {
    let metadata = fs::symlink_metadata(path).map_err(|_| format!("could not inspect {label}"))?;
    if !metadata.file_type().is_dir() {
        return Err(format!(
            "{label} {} is not a private directory",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        if metadata.uid() != rustix::process::geteuid().as_raw() {
            return Err(format!(
                "{label} {} is owned by another user; use a PLAK_HOME you own",
                path.display()
            ));
        }
        let mode = metadata.permissions().mode() & 0o777;
        if mode != 0o700 {
            return Err(format!(
                "{label} {} is not private to the current user (mode {mode:o}); run `chmod 700 {}`",
                path.display(),
                path.display()
            ));
        }
    }
    Ok(())
}

/// Makes an empty directory the current user owns private. Anything else is
/// left exactly as it is for `require_private_directory` to judge.
fn adopt_empty_directory(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let Ok(metadata) = fs::symlink_metadata(path) else {
            return;
        };
        let empty = fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none());
        if metadata.file_type().is_dir()
            && metadata.uid() == rustix::process::geteuid().as_raw()
            && metadata.permissions().mode() & 0o777 != 0o700
            && empty
        {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Creates one directory, 0700 on Unix.
pub fn create_private_directory(path: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_xdg_state_home_matrix_rejects_relative_roots_and_handles_empty_values() {
        assert_eq!(
            resolve_xdg_state_home(Some(OsStr::new("/state")), None).unwrap(),
            PathBuf::from("/state")
        );
        assert_eq!(
            resolve_xdg_state_home(None, Some(OsStr::new("/home/user"))).unwrap(),
            PathBuf::from("/home/user/.local/state")
        );
        assert_eq!(
            resolve_xdg_state_home(Some(OsStr::new("")), Some(OsStr::new("/home/user"))).unwrap(),
            PathBuf::from("/home/user/.local/state")
        );
        assert!(resolve_xdg_state_home(Some(OsStr::new("relative-state")), None).is_err());
        assert!(resolve_xdg_state_home(None, Some(OsStr::new("relative-home"))).is_err());
        assert!(
            resolve_xdg_state_home(Some(OsStr::new("")), Some(OsStr::new("relative-home")))
                .is_err()
        );
        assert!(resolve_xdg_state_home(Some(OsStr::new("")), Some(OsStr::new(""))).is_err());
        assert!(resolve_xdg_state_home(None, None).is_err());
    }

    #[test]
    fn product_home_is_an_absolute_plak_home_or_below_home() {
        assert_eq!(
            resolve_product_home(Some(OsStr::new("/srv/plak")), Some(OsStr::new("/home/u")))
                .unwrap(),
            PathBuf::from("/srv/plak")
        );
        assert_eq!(
            resolve_product_home(Some(OsStr::new("")), Some(OsStr::new("/home/u"))).unwrap(),
            PathBuf::from("/home/u/.plak")
        );
        assert!(resolve_product_home(Some(OsStr::new("rel")), None).is_err());
        assert!(resolve_product_home(None, Some(OsStr::new("rel"))).is_err());
        assert!(resolve_product_home(None, None).is_err());
    }
}
