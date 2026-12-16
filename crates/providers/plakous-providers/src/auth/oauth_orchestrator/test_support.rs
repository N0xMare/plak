use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::{Mutex, PoisonError};

use super::{CredentialRefreshEvent, CredentialRefreshObserver, CredentialRefreshPhase};
use crate::auth::{
    AccountBinding, CredentialFence, CredentialGeneration, CredentialRecord, CredentialSlotId,
    CredentialStatus, PrivateCredentialStore, SecretBytes, SubscriptionIntegrationProfileId,
};
use crate::test_http::{TestResult, read_request};

#[derive(Default)]
pub(super) struct RecordingObserver {
    pub(super) events: Mutex<Vec<CredentialRefreshEvent>>,
}

impl RecordingObserver {
    pub(super) fn phases(&self) -> Vec<CredentialRefreshPhase> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|event| event.phase)
            .collect()
    }
}

impl CredentialRefreshObserver for RecordingObserver {
    fn observe(&self, event: CredentialRefreshEvent) {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
    }
}

pub(super) fn fixture_store()
-> TestResult<(tempfile::TempDir, PrivateCredentialStore, CredentialFence)> {
    let directory = tempfile::tempdir()?;
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))?;
    let path = directory.path().join("credential.json");
    let profile = SubscriptionIntegrationProfileId::new("profile")?;
    let account = AccountBinding::new("opaque-account")?;
    let slot = CredentialSlotId::new("primary")?;
    let store = PrivateCredentialStore::open_slot(&path, profile.clone(), slot)?;
    let record = CredentialRecord::new(
        profile,
        account,
        CredentialGeneration::new(1)?,
        CredentialStatus::Ready,
        SecretBytes::new(b"payload".to_vec()),
    )?;
    store.initialize_selected(&record)?;
    let fence = store.load()?.ok_or("missing record")?;
    Ok((directory, store, fence))
}

pub(super) fn spawn_loopback_response(
    listener: tokio::net::TcpListener,
    acceptor: tokio_rustls::TlsAcceptor,
    response: &'static [u8],
) -> tokio::task::JoinHandle<TestResult> {
    tokio::spawn(async move {
        use tokio::io::AsyncWriteExt as _;
        let (stream, _) = listener.accept().await?;
        let mut stream = acceptor.accept(stream).await?;
        read_request(&mut stream).await?;
        stream.write_all(response).await?;
        stream.shutdown().await?;
        Ok(())
    })
}
