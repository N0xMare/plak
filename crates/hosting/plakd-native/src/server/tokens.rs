//! Live token edits over a private `0600` Unix socket beside the admin socket.
//!
//! The HTTP admin API has no token verbs. Each connection carries one bounded
//! JSON exchange, and both ends authenticate the kernel peer.

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::UnixStream;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use zeroize::Zeroizing;

use crate::alarms::now_unix_ms;
use crate::auth::{AuthRole, TokenAuth};
use crate::supervisor::ActorBus;

use super::admin::{bind_unix_admin_socket, remove_unix_admin_socket};

const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_MESSAGE_BYTES: u64 = 4096;

type Reply = Result<String, String>;

/// The listening token socket. Dropping it stops serving and removes its file.
pub(crate) struct TokenSocket {
    path: PathBuf,
    identity: (u64, u64),
    task: JoinHandle<()>,
}

impl TokenSocket {
    /// Binds `path` and serves edits to `auth`. Caller MUST hold
    /// [`crate::holder::HostLock`].
    pub(crate) fn serve(path: PathBuf, auth: Arc<TokenAuth>, bus: ActorBus) -> io::Result<Self> {
        let listener = bind_unix_admin_socket(&path)?;
        let identity = identity(&path)?;
        let task = tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        let _ = handle(&auth, &bus, stream).await;
                    }
                    // A transient accept error must not end token edits.
                    Err(_) => tokio::time::sleep(Duration::from_secs(1)).await,
                }
            }
        });
        Ok(Self {
            path,
            identity,
            task,
        })
    }

    /// Waits until no edit can still be running, then removes the socket file.
    pub(crate) async fn stop(mut self) {
        self.task.abort();
        let _ = (&mut self.task).await;
    }
}

impl Drop for TokenSocket {
    fn drop(&mut self) {
        self.task.abort();
        // Leave a socket that someone else has since put at this path.
        if identity(&self.path).is_ok_and(|current| current == self.identity) {
            remove_unix_admin_socket(&self.path);
        }
    }
}

fn identity(path: &Path) -> io::Result<(u64, u64)> {
    let meta = fs::symlink_metadata(path)?;
    Ok((meta.dev(), meta.ino()))
}

async fn read(stream: &mut UnixStream) -> io::Result<Zeroizing<Vec<u8>>> {
    let mut data = Zeroizing::new(Vec::with_capacity(4097));
    stream
        .take(MAX_MESSAGE_BYTES + 1)
        .read_to_end(&mut data)
        .await?;
    if data.len() as u64 > MAX_MESSAGE_BYTES {
        return Err(io::Error::other("oversized token command"));
    }
    Ok(data)
}

/// Asks the running host to add a token, returning its bearer, or to revoke
/// `name` when `add` is `None`, returning an empty string.
pub async fn request_edit(
    socket: &Path,
    name: &str,
    add: Option<(&str, AuthRole)>,
) -> io::Result<Zeroizing<String>> {
    timeout(EXCHANGE_TIMEOUT, async {
        let mut stream = UnixStream::connect(socket).await?;
        TokenAuth::verify_unix_stream_admin_peer(&stream, "", 0).map_err(io::Error::other)?;
        stream.write_all(&serde_json::to_vec(&(name, add))?).await?;
        stream.shutdown().await?;
        let reply: Reply = serde_json::from_slice(&read(&mut stream).await?)?;
        reply.map(Zeroizing::new).map_err(io::Error::other)
    })
    .await?
}

async fn handle(auth: &TokenAuth, bus: &ActorBus, mut stream: UnixStream) -> io::Result<()> {
    TokenAuth::verify_unix_stream_admin_peer(&stream, "", 0).map_err(io::Error::other)?;
    let data = timeout(EXCHANGE_TIMEOUT, read(&mut stream)).await??;
    let (name, add): (String, Option<(String, AuthRole)>) = serde_json::from_slice(&data)?;
    let result = if let Some((principal, role)) = add {
        let now = u64::try_from(now_unix_ms() / 1000).unwrap_or(0);
        auth.add_token(&name, &principal, role, now)
    } else {
        // Wire sessions are tagged by principal, not device. Other valid
        // devices can reconnect, but none may retain the revoked session.
        let token = auth.list_tokens().into_iter().find(|t| t.name == name);
        let revoked = auth.revoke_token(&name);
        if let (Ok(()), Some(token)) = (&revoked, token) {
            bus.home_close_principal_sockets(&token.principal).await;
        }
        revoked.map(|()| Zeroizing::new(String::new()))
    };
    let reply = result
        .as_ref()
        .map(|s| s.as_str())
        .map_err(ToString::to_string);
    let bytes = Zeroizing::new(serde_json::to_vec(&reply)?);
    timeout(EXCHANGE_TIMEOUT, stream.write_all(&bytes)).await?
}
