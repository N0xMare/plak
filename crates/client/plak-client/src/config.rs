//! Configured hosts: `~/.config/plak/config.toml`, or `$PLAK_CONFIG`.
//!
//! ```toml
//! default = "local"
//!
//! [hosts.local]
//! url = "http://127.0.0.1:8788"
//! bearer_file = "/home/me/.local/state/plak-local/browser-token"
//! machine = "worker-1"
//! workspace = "/home/me/dev/plak"
//! profile = "main"
//! ```
//!
//! A Cloudflare host names `access_file`, a private file with the Access
//! service token's client ID and secret on two lines, or sets `access_env`
//! to take them from `PLAK_ACCESS_CLIENT_ID` and `PLAK_ACCESS_CLIENT_SECRET`.
//! A self-hosted `workerd` host names `bearer_file`, its browser token.
//! Plain `http` is accepted only for a loopback host.
//!
//! The owner's admin routes (export, import, diagnostics) take the owner's
//! credential from `admin_file`: one line is a self-hosted host's owner
//! token, two lines the owner's Access service token ID and secret.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use url::Url;

use crate::{Error, Result};

/// The configuration file.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The host commands use without `--host`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    /// Hosts by name.
    #[serde(default)]
    pub hosts: BTreeMap<String, HostConfig>,
    /// Optional direct Tailscale/LAN read-only telemetry endpoints by machine name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub machines: BTreeMap<String, DirectMachineConfig>,
}

/// One configured direct read-only telemetry target (`[machines.<name>]`).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectMachineConfig {
    /// Target `ip:port` or `host:port` (Tailscale/loopback, or private LAN with `allow_lan = true`).
    pub addr: String,
    /// Pinned runner telemetry Ed25519 public key (base64url SPKI, 59 chars).
    pub public_key: String,
    /// Private `0600` Ed25519 client telemetry key file authorized on that runner.
    pub client_key_file: PathBuf,
    /// Expected runner stable identity (`runner-id`), bound in the TLS 1.3 ALPN.
    pub runner_id: String,
    /// Permit RFC 1918 / IPv6 ULA private LAN peer IPs in addition to loopback & Tailscale.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_lan: bool,
}

/// One configured host and its defaults for new sessions.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostConfig {
    /// The host's web origin, such as `https://plak.example.com`.
    pub url: String,
    /// A private file holding the self-hosted host's browser token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bearer_file: Option<PathBuf>,
    /// A private file holding the Access service token's ID and secret.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_file: Option<PathBuf>,
    /// Take the Access service token from `PLAK_ACCESS_CLIENT_ID` and
    /// `PLAK_ACCESS_CLIENT_SECRET`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub access_env: bool,
    /// A private file holding the owner's credential for `/admin`: the owner
    /// token, or the owner's Access service token ID and secret on two lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admin_file: Option<PathBuf>,
    /// The default machine (paired runner name) for new sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    /// The default absolute workspace for new sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// The default profile for new sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
}

impl Config {
    /// `$PLAK_CONFIG`, else `$XDG_CONFIG_HOME/plak/config.toml`, else
    /// `~/.config/plak/config.toml`.
    pub fn path() -> Result<PathBuf> {
        if let Some(path) = std::env::var_os("PLAK_CONFIG") {
            return Ok(PathBuf::from(path));
        }
        let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
            Some(base) => PathBuf::from(base),
            None => PathBuf::from(
                std::env::var_os("HOME").ok_or_else(|| Error::Config("HOME is not set".into()))?,
            )
            .join(".config"),
        };
        Ok(base.join("plak").join("config.toml"))
    }

    /// The file at `path`; a missing file is an empty configuration.
    pub fn load(path: &Path) -> Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(Error::Config(format!("{}: {error}", path.display()))),
        };
        toml::from_str(&text)
            .map_err(|error| Error::Config(format!("{}: {}", path.display(), error.message())))
    }

    /// The file at `path`, to change while no other `plak` program does.
    pub fn edit(path: &Path) -> Result<Edit> {
        let locked = || {
            std::fs::create_dir_all(path.with_file_name(""))?;
            // Not the file itself, which each save replaces.
            let mut lock = File::options();
            let lock = lock.create(true).truncate(false).write(true);
            let lock = lock.open(path.with_extension("lock"))?;
            lock.lock()?;
            Ok(lock)
        };
        let lock = locked().map_err(|error: std::io::Error| failed(path, error))?;
        Ok(Edit {
            config: Self::load(path)?,
            path: path.to_owned(),
            _lock: lock,
        })
    }

    fn free(&self, name: &str) -> Result<()> {
        if self.hosts.contains_key(name) {
            return Err(Error::Config(format!("there is a host named {name}")));
        }
        Ok(())
    }

    /// The host `name`, else the default host, else the only host.
    pub fn host(&self, name: Option<&str>) -> Result<Host> {
        let name = match name.or(self.default.as_deref()) {
            Some(name) => name.to_owned(),
            None if self.hosts.len() == 1 => self.hosts.keys().next().cloned().unwrap_or_default(),
            None if self.hosts.is_empty() => {
                return Err(Error::Config(
                    "no host is configured; try: plak host add NAME URL --bearer-file FILE".into(),
                ));
            }
            None => {
                return Err(Error::Config(
                    "no default host; try: plak host use NAME".into(),
                ));
            }
        };
        let config = self
            .hosts
            .get(&name)
            .ok_or_else(|| Error::Config(format!("no host named {name}; try: plak host ls")))?;
        Host::new(name, config.clone())
    }
}

/// The configuration while it is changed. Dropped, it changes nothing.
pub struct Edit {
    pub config: Config,
    path: PathBuf,
    _lock: File,
}

impl Edit {
    /// Writes the file, readable only by its owner.
    pub fn save(self) -> Result<()> {
        let text =
            toml::to_string(&self.config).map_err(|error| Error::Config(error.to_string()))?;
        let file = private(&self.path.with_file_name(""), ".config-", &text)?;
        let saved = file.persist(&self.path);
        saved.map_err(|error| failed(&self.path, error.error))?;
        Ok(())
    }
}

/// A host that took a token. Nothing of it is written before it is saved.
pub struct NewHost {
    path: PathBuf,
    host: Host,
    token: String,
}

impl NewHost {
    /// Asks the host at `url` whether it takes `token`, to add it as `name` to
    /// the file at `path`.
    pub async fn ask(
        path: PathBuf,
        name: &str,
        url: &str,
        token: &str,
        binary_id: &str,
    ) -> Result<Self> {
        let known = |byte: u8| byte.is_ascii_alphanumeric() || b"._-".contains(&byte);
        if !name.bytes().all(known) || name.trim_start_matches('.').is_empty() {
            return Err(Error::Config(
                "use letters, digits, dots, hyphens or underscores for the name".into(),
            ));
        }
        Config::load(&path)?.free(name)?;
        let token = token.trim().to_owned();
        if token.is_empty() || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(Error::Config("this is not a device token".into()));
        }
        let entry = HostConfig {
            url: url.trim().trim_end_matches('/').to_owned(),
            ..HostConfig::default()
        };
        let mut host = Host::new(name.to_owned(), entry)?;
        host.settled = Some(Headers(vec![bearer(&token)]));
        crate::Connection::open(&host, binary_id).await?;
        Ok(Self { path, host, token })
    }

    /// Adds the host, with its token in a private file of its own, unless its
    /// name was taken meanwhile.
    pub fn save(self) -> Result<()> {
        let Host {
            name, mut config, ..
        } = self.host;
        let mut edit = Config::edit(&self.path)?;
        edit.config.free(&name)?;
        // No other host ever had this file, and it goes unless all is saved.
        let tokens = self.path.with_file_name("tokens");
        let file = private(&tokens, &format!("{name}-"), &self.token)?;
        config.bearer_file = Some(file.path().to_owned());
        edit.config.default.get_or_insert_with(|| name.clone());
        edit.config.hosts.insert(name, config);
        edit.save()?;
        let kept = file.into_temp_path().keep();
        kept.map_err(|error| failed(&error.path, error.error))?;
        Ok(())
    }
}

/// What authenticates a client, which no log may show.
#[derive(Clone)]
struct Headers(Vec<(&'static str, String)>);

impl fmt::Debug for Headers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Headers")
    }
}

/// A resolved host: its endpoint, credentials and defaults.
#[derive(Clone, Debug)]
pub struct Host {
    /// The configured name.
    pub name: String,
    /// The configuration it came from.
    pub config: HostConfig,
    pub(crate) url: Url,
    settled: Option<Headers>,
}

impl Host {
    /// Checks the URL. Credentials are read for each connection and request,
    /// unless the host is [`Host::settled`].
    pub fn new(name: String, config: HostConfig) -> Result<Self> {
        let url = Url::parse(&config.url)
            .map_err(|error| Error::Config(format!("host {name}: url {}: {error}", config.url)))?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(Error::Config(format!(
                "host {name}: url must be an origin such as https://plak.example.com"
            )));
        }
        let loopback = match url.host() {
            Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
            Some(url::Host::Ipv4(address)) => address.is_loopback(),
            Some(url::Host::Ipv6(address)) => address.is_loopback(),
            None => false,
        };
        if url.scheme() == "http" && !loopback {
            return Err(Error::Config(format!(
                "host {name}: plain http sends the credential in the clear; use https"
            )));
        }
        let sources = [
            config.bearer_file.is_some(),
            config.access_file.is_some(),
            config.access_env,
        ];
        if sources.iter().filter(|set| **set).count() > 1 {
            return Err(Error::Config(format!(
                "host {name}: give one of bearer_file, access_file and access_env"
            )));
        }
        Ok(Self {
            name,
            config,
            url,
            settled: None,
        })
    }

    /// The host with its credentials as they are now, for all that goes there.
    pub fn settled(mut self) -> Result<Self> {
        self.settled = Some(Headers(self.credentials()?));
        Ok(self)
    }

    /// The web origin every request names in `Origin`.
    pub fn origin(&self) -> String {
        self.url.origin().ascii_serialization()
    }

    /// The request headers that authenticate this client.
    pub(crate) fn credentials(&self) -> Result<Vec<(&'static str, String)>> {
        if let Some(Headers(headers)) = &self.settled {
            return Ok(headers.clone());
        }
        if let Some(path) = &self.config.access_file {
            let text = read_private(path)?;
            let mut lines = text.lines();
            let (Some(id), Some(secret)) = (lines.next(), lines.next()) else {
                return Err(Error::Config(format!(
                    "{}: expected the client ID and secret on two lines",
                    path.display()
                )));
            };
            return Ok(access(id, secret));
        }
        if let Some(path) = &self.config.bearer_file {
            let token = read_private(path)?;
            return Ok(vec![bearer(&token)]);
        }
        if !self.config.access_env {
            return Ok(Vec::new());
        }
        match (
            std::env::var("PLAK_ACCESS_CLIENT_ID"),
            std::env::var("PLAK_ACCESS_CLIENT_SECRET"),
        ) {
            (Ok(id), Ok(secret)) => Ok(access(&id, &secret)),
            _ => Err(Error::Config(format!(
                "host {}: set PLAK_ACCESS_CLIENT_ID and PLAK_ACCESS_CLIENT_SECRET",
                self.name
            ))),
        }
    }
}

impl Host {
    /// The request headers that authenticate the owner on `/admin`.
    pub(crate) fn admin_credentials(&self) -> Result<Vec<(&'static str, String)>> {
        let Some(path) = &self.config.admin_file else {
            return Err(Error::Config(format!(
                "host {}: edit the existing host entry in place to set admin_file to the owner credentials file",
                self.name
            )));
        };
        let text = read_private(path)?;
        let lines: Vec<&str> = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .collect();
        match lines.as_slice() {
            [token] => Ok(vec![bearer(token)]),
            [id, secret] => Ok(access(id, secret)),
            _ => Err(Error::Config(format!(
                "{}: expected the owner token, or the client ID and secret on two lines",
                path.display()
            ))),
        }
    }
}

fn access(id: &str, secret: &str) -> Vec<(&'static str, String)> {
    vec![
        ("cf-access-client-id", id.trim().to_owned()),
        ("cf-access-client-secret", secret.trim().to_owned()),
    ]
}

fn bearer(token: &str) -> (&'static str, String) {
    ("authorization", format!("Bearer {}", token.trim()))
}

fn failed(path: &Path, error: impl fmt::Display) -> Error {
    Error::Config(format!("{}: {error}", path.display()))
}

/// A new file in `folder` with `text`, which only its owner can read. It goes
/// when it is dropped.
fn private(folder: &Path, prefix: &str, text: &str) -> Result<NamedTempFile> {
    use std::io::Write as _;
    let written = || {
        std::fs::create_dir_all(folder)?;
        let mut file = tempfile::Builder::new()
            .prefix(prefix)
            .tempfile_in(folder)?;
        file.write_all(text.as_bytes())?;
        Ok(file)
    };
    written().map_err(|error: std::io::Error| failed(folder, error))
}

/// A credential file, refused when others may read it.
fn read_private(path: &Path) -> Result<String> {
    use std::os::unix::fs::MetadataExt as _;
    let metadata = std::fs::metadata(path).map_err(|error| failed(path, error))?;
    if metadata.mode() & 0o077 != 0 {
        return Err(failed(
            path,
            "must be readable only by its owner (chmod 600)",
        ));
    }
    std::fs::read_to_string(path).map_err(|error| failed(path, error))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    fn host(config: HostConfig) -> Host {
        Host::new("test".into(), config).expect("a valid host")
    }

    fn file(dir: &Path, name: &str, text: &str, mode: u32) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, text).expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).expect("chmod");
        path
    }

    #[test]
    fn credential_files_must_be_private_and_well_formed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let url = "http://127.0.0.1:8788".to_owned();
        let bearer = file(dir.path(), "bearer", "tok-en\n", 0o600);
        let headers = host(HostConfig {
            url: url.clone(),
            bearer_file: Some(bearer),
            ..HostConfig::default()
        })
        .credentials()
        .expect("a private bearer file");
        assert_eq!(headers, [("authorization", "Bearer tok-en".to_owned())]);

        let shared = file(dir.path(), "shared", "tok-en\n", 0o640);
        let refused = host(HostConfig {
            url: url.clone(),
            bearer_file: Some(shared),
            ..HostConfig::default()
        })
        .credentials();
        assert!(matches!(refused, Err(Error::Config(text)) if text.contains("chmod 600")));

        let access = file(dir.path(), "access", "id.access\n secret \n", 0o600);
        let headers = host(HostConfig {
            url: url.clone(),
            access_file: Some(access),
            ..HostConfig::default()
        })
        .credentials()
        .expect("an access file");
        assert_eq!(
            headers,
            [
                ("cf-access-client-id", "id.access".to_owned()),
                ("cf-access-client-secret", "secret".to_owned()),
            ]
        );

        let owner = file(dir.path(), "owner", "owner-token\n", 0o600);
        let both = file(dir.path(), "both", "id.access\nsecret\n", 0o600);
        let three = file(dir.path(), "three", "a\nb\nc\n", 0o600);
        let admin = |admin_file| {
            host(HostConfig {
                url: url.clone(),
                admin_file,
                ..HostConfig::default()
            })
            .admin_credentials()
        };
        assert_eq!(
            admin(Some(owner)).expect("an owner token"),
            [("authorization", "Bearer owner-token".to_owned())]
        );
        assert_eq!(admin(Some(both)).expect("an owner service token").len(), 2);
        assert!(
            matches!(admin(Some(three)), Err(Error::Config(text)) if text.contains("two lines"))
        );
        assert!(matches!(admin(None), Err(Error::Config(text)) if text.contains("admin_file")));

        let half = file(dir.path(), "half", "id.access\n", 0o600);
        let refused = host(HostConfig {
            url,
            access_file: Some(half),
            ..HostConfig::default()
        })
        .credentials();
        assert!(matches!(refused, Err(Error::Config(text)) if text.contains("two lines")));
    }

    /// Adds a host as a client does whose user waits for it.
    async fn add(path: &Path, name: &str, url: &str, token: &str) -> Result<()> {
        let new = NewHost::ask(path.to_owned(), name, url, token, "me").await?;
        new.save()
    }

    /// How many files a folder has.
    fn files(folder: &Path) -> usize {
        std::fs::read_dir(folder).map_or(0, Iterator::count)
    }

    /// The address of a host that takes one connection and tells what
    /// credentials came with it.
    async fn answers() -> (String, tokio::task::JoinHandle<Option<String>>) {
        use futures_util::{SinkExt as _, StreamExt as _};
        use tokio_tungstenite::tungstenite::{Message, handshake::server};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let host = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut sent = None;
            #[allow(clippy::result_large_err, reason = "tungstenite's type")]
            let look = |asked: &server::Request, answer: server::Response| {
                let bearer = asked.headers().get("authorization");
                sent = bearer.map(|bearer| bearer.to_str().unwrap().to_owned());
                Ok(answer)
            };
            let socket = tokio_tungstenite::accept_hdr_async(socket, look).await;
            let mut socket = socket.unwrap();
            socket.next().await;
            let welcome = r#"{"frame":"welcome","proto":14,"binary_id":"host","extension":null,
                "host_generation":1,"state_key":"k","caps":[]}"#;
            socket.send(Message::text(welcome)).await.unwrap();
            sent
        });
        (url, host)
    }

    #[tokio::test]
    async fn a_host_is_added_with_a_private_token_once_it_answers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plak/config.toml");
        for name in ["home", "work"] {
            let (url, host) = answers().await;
            add(&path, name, &url, " tok-en\n").await.unwrap();
            assert_eq!(host.await.unwrap().unwrap(), "Bearer tok-en");
            // What `credentials` refuses when others can read it.
            let saved = Config::load(&path).unwrap().host(Some(name)).unwrap();
            assert_eq!(saved.credentials().unwrap()[0].1, "Bearer tok-en");
            assert_eq!(saved.config.url, url.trim_end_matches('/'));
        }
        let config = Config::load(&path).unwrap();
        assert_eq!(config.default.as_deref(), Some("home"));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("tok-en"));
    }

    #[tokio::test]
    async fn nothing_stays_of_a_host_that_cannot_be_added() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let nobody = "http://127.0.0.1:1";
        let config = "[hosts.home]\nurl = \"https://plak.example\"\n";
        std::fs::write(&path, config).unwrap();
        for (name, url, token) in [
            ("new", nobody, "s3cr3t"),
            ("new", "http://plak.example", "s3cr3t"),
            ("new", nobody, "s3 cr3t"),
            ("new", nobody, ""),
            ("home", nobody, "s3cr3t"),
            ("../new", nobody, "s3cr3t"),
            ("..", nobody, "s3cr3t"),
            ("", nobody, "s3cr3t"),
        ] {
            let added = add(&path, name, url, token).await;
            let error = added.expect_err(name).to_string();
            assert!(!error.contains("cr3t"), "{error}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), config);
            assert_eq!(files(&dir.path().join("tokens")), 0, "{name:?}");
        }
    }

    #[tokio::test]
    async fn a_name_that_was_taken_meanwhile_keeps_its_own_address_and_token() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut asked = Vec::new();
        for token in ["first", "second", "third"] {
            let (url, _) = answers().await;
            let new = NewHost::ask(path.clone(), "home", &url, token, "me").await;
            asked.push((new.unwrap(), url));
        }
        // Nothing is there of a host that the user could still give up.
        assert_eq!(files(dir.path()), 0);
        let (second, url) = asked.remove(1);
        second.save().unwrap();
        for (late, _) in asked {
            let refused = late.save().unwrap_err().to_string();
            assert!(refused.contains("there is a host named home"), "{refused}");
        }
        let home = Config::load(&path).unwrap().host(Some("home")).unwrap();
        assert_eq!(home.config.url, url.trim_end_matches('/'));
        assert_eq!(home.credentials().unwrap()[0].1, "Bearer second");
        assert_eq!(files(&dir.path().join("tokens")), 1);
    }

    #[tokio::test]
    async fn a_host_that_is_not_added_takes_no_other_token_along() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // Its file could be the unfinished one of `home`.
        let (url, _) = answers().await;
        add(&path, "home.tmp", &url, "neighbor").await.unwrap();
        assert!(add(&path, "home", &url, "s3cr3t").await.is_err());
        // One that was removed may still be open in a client.
        let (url, _) = answers().await;
        add(&path, "home", &url, "old").await.unwrap();
        let open = Config::load(&path).unwrap().host(Some("home")).unwrap();
        let mut edit = Config::edit(&path).unwrap();
        edit.config.hosts.remove("home");
        edit.save().unwrap();
        let (url, _) = answers().await;
        add(&path, "home", &url, "new").await.unwrap();
        let config = Config::load(&path).unwrap();
        for (host, token) in [
            (config.host(Some("home.tmp")).unwrap(), "Bearer neighbor"),
            (config.host(Some("home")).unwrap(), "Bearer new"),
            (open, "Bearer old"),
        ] {
            assert_eq!(host.credentials().unwrap()[0].1, token);
        }
    }

    #[test]
    fn no_change_is_lost_when_several_programs_change_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = &dir.path().join("plak/config.toml");
        std::thread::scope(|scope| {
            for writer in 0..8 {
                scope.spawn(move || {
                    for each in 0..20 {
                        let mut edit = Config::edit(path).unwrap();
                        let host = HostConfig::default();
                        edit.config.hosts.insert(format!("{writer}-{each}"), host);
                        edit.save().unwrap();
                    }
                });
            }
        });
        assert_eq!(Config::load(path).unwrap().hosts.len(), 160);
        // It and its lock.
        assert_eq!(files(&dir.path().join("plak")), 2);
    }

    #[test]
    fn a_settled_host_keeps_its_credentials_to_itself() {
        let dir = tempfile::tempdir().unwrap();
        let token = file(dir.path(), "token", "first\n", 0o600);
        let host = host(HostConfig {
            url: "http://127.0.0.1:8788".into(),
            bearer_file: Some(token.clone()),
            ..HostConfig::default()
        });
        let settled = host.clone().settled().unwrap();
        std::fs::write(&token, "second").unwrap();
        assert_eq!(settled.credentials().unwrap()[0].1, "Bearer first");
        assert_eq!(host.credentials().unwrap()[0].1, "Bearer second");
        assert!(!format!("{settled:?}").contains("first"));
    }

    #[test]
    fn a_host_url_is_an_origin_without_cleartext_or_userinfo() {
        let host = |url: &str| {
            Host::new(
                "h".into(),
                HostConfig {
                    url: url.into(),
                    ..HostConfig::default()
                },
            )
        };
        for url in [
            "https://plak.example.com",
            "http://127.0.0.1:8788/",
            "http://localhost:8788",
            "http://[::1]:8788",
        ] {
            assert!(host(url).is_ok(), "{url}");
        }
        for url in [
            "https://plak.example.com/wire",
            "ftp://plak.example.com",
            "https://x.example?a=1",
            "https://user:secret@plak.example.com",
            "http://plak.example.com",
            "http://10.0.0.2:8788",
        ] {
            assert!(host(url).is_err(), "{url}");
        }
    }
}
