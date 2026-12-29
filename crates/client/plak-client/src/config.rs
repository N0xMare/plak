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
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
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

    /// Writes the file at `path`, readable only by its owner.
    pub fn save(&self, path: &Path) -> Result<()> {
        let text = toml::to_string(self).map_err(|error| Error::Config(error.to_string()))?;
        write_private(path, &text)
    }

    /// Adds the host at `url` to the file at `path`, once it took `token`. The
    /// token goes into a private file beside it, and nothing stays when the
    /// host cannot be used.
    pub async fn add(
        path: &Path,
        name: &str,
        url: &str,
        token: &str,
        binary_id: &str,
    ) -> Result<()> {
        let known = |byte: u8| byte.is_ascii_alphanumeric() || b"._-".contains(&byte);
        if !name.bytes().all(known) || name.trim_start_matches('.').is_empty() {
            return Err(Error::Config(
                "use letters, digits, dots, hyphens or underscores for the name".into(),
            ));
        }
        if Self::load(path)?.hosts.contains_key(name) {
            return Err(Error::Config(format!("there is a host named {name}")));
        }
        let token = token.trim();
        if token.is_empty() || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(Error::Config("this is not a device token".into()));
        }
        let file = path.with_file_name("tokens").join(name);
        let entry = HostConfig {
            url: url.trim().trim_end_matches('/').to_owned(),
            bearer_file: Some(file.clone()),
            ..HostConfig::default()
        };
        let host = Host::new(name.to_owned(), entry.clone())?;
        write_private(&file, token)?;
        let saved = match crate::Connection::open(&host, binary_id).await {
            // Read again: the user can change the file meanwhile.
            Ok(_) => Self::load(path).and_then(|mut config| {
                config.hosts.insert(name.to_owned(), entry);
                config.default.get_or_insert_with(|| name.to_owned());
                config.save(path)
            }),
            Err(error) => Err(error),
        };
        if saved.is_err() {
            let _ = std::fs::remove_file(&file);
        }
        saved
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

/// A resolved host: its endpoint, credentials and defaults.
#[derive(Clone, Debug)]
pub struct Host {
    /// The configured name.
    pub name: String,
    /// The configuration it came from.
    pub config: HostConfig,
    pub(crate) url: Url,
}

impl Host {
    /// Checks the URL; credentials are read when a connection opens.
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
        Ok(Self { name, config, url })
    }

    /// The web origin every request names in `Origin`.
    pub fn origin(&self) -> String {
        self.url.origin().ascii_serialization()
    }

    /// The request headers that authenticate this client.
    pub(crate) fn credentials(&self) -> Result<Vec<(&'static str, String)>> {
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
            return Ok(vec![("authorization", format!("Bearer {}", token.trim()))]);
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
            [token] => Ok(vec![("authorization", format!("Bearer {}", token.trim()))]),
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

/// Writes `text` to a file that only its owner can read, whole or not at all.
fn write_private(path: &Path, text: &str) -> Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let failed = |error: std::io::Error| Error::Config(format!("{}: {error}", path.display()));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(failed)?;
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    // One that was left there could be readable by others.
    let _ = std::fs::remove_file(&temporary);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .map_err(failed)?;
    file.write_all(text.as_bytes()).map_err(failed)?;
    std::fs::rename(&temporary, path).map_err(failed)
}

/// A credential file, refused when others may read it.
fn read_private(path: &Path) -> Result<String> {
    use std::os::unix::fs::MetadataExt as _;
    let failed = |detail: String| Error::Config(format!("{}: {detail}", path.display()));
    let metadata = std::fs::metadata(path).map_err(|error| failed(error.to_string()))?;
    if metadata.mode() & 0o077 != 0 {
        return Err(failed(
            "must be readable only by its owner (chmod 600)".into(),
        ));
    }
    std::fs::read_to_string(path).map_err(|error| failed(error.to_string()))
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
            Config::add(&path, name, &url, " tok-en\n", "me")
                .await
                .unwrap();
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
            let added = Config::add(&path, name, url, token, "me").await;
            let error = added.expect_err(name).to_string();
            assert!(!error.contains("cr3t"), "{error}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), config);
            let left = std::fs::read_dir(dir.path().join("tokens"));
            assert_eq!(left.map_or(0, Iterator::count), 0, "{name:?}");
        }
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
