use super::*;
use crate::auth::AccountBinding;
use std::{
    fs,
    os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink},
    sync::Barrier,
    thread,
};
use tempfile::TempDir;
pub(super) struct Fixture {
    directory: TempDir,
    pub(super) path: PathBuf,
    profile: SubscriptionIntegrationProfileId,
    pub(super) slot: CredentialSlotId,
    account: AccountBinding,
}

impl Fixture {
    pub(super) fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))?;
        Ok(Self {
            path: directory.path().join("credentials.json"),
            directory,
            profile: SubscriptionIntegrationProfileId::new("profile")?,
            slot: CredentialSlotId::new("primary")?,
            account: AccountBinding::new("opaque-account")?,
        })
    }

    pub(super) fn store(&self) -> Result<PrivateCredentialStore, PrivateStoreError> {
        PrivateCredentialStore::open_slot(&self.path, self.profile.clone(), self.slot.clone())
    }

    fn record(
        &self,
        generation: u64,
        status: CredentialStatus,
        payload: &[u8],
    ) -> Result<CredentialRecord, Box<dyn std::error::Error>> {
        Ok(CredentialRecord::new(
            self.profile.clone(),
            self.account.clone(),
            CredentialGeneration::new(generation)?,
            status,
            SecretBytes::new(payload.to_vec()),
        )?)
    }
}
#[test]
fn rejects_unsafe_permissions_symlinks_and_hardlinks() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    fs::set_permissions(fixture.directory.path(), fs::Permissions::from_mode(0o755))?;
    assert!(matches!(
        fixture.store(),
        Err(PrivateStoreError::UnsafePermissions)
    ));
    fs::set_permissions(fixture.directory.path(), fs::Permissions::from_mode(0o700))?;

    let outside = fixture.directory.path().join("outside");
    fs::write(&outside, b"{}")?;
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o600))?;
    symlink(&outside, &fixture.path)?;
    assert!(matches!(
        fixture.store()?.load(),
        Err(PrivateStoreError::UnsafeRecord)
    ));
    fs::remove_file(&fixture.path)?;

    let store = fixture.store()?;
    store.initialize_selected(&fixture.record(1, CredentialStatus::Ready, b"payload")?)?;
    let alias = fixture.directory.path().join("hardlink");
    fs::hard_link(&fixture.path, &alias)?;
    assert!(matches!(store.load(), Err(PrivateStoreError::UnsafeRecord)));
    fs::remove_file(alias)?;

    fs::set_permissions(&fixture.path, fs::Permissions::from_mode(0o644))?;
    assert!(matches!(
        store.load(),
        Err(PrivateStoreError::UnsafePermissions)
    ));
    Ok(())
}

#[test]
fn rejects_symlink_in_private_directory_path() -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
    let actual = root.path().join("actual");
    fs::create_dir(&actual)?;
    fs::set_permissions(&actual, fs::Permissions::from_mode(0o700))?;
    let alias = root.path().join("alias");
    symlink(&actual, &alias)?;
    let result = PrivateCredentialStore::open_slot(
        alias.join("credentials.json"),
        SubscriptionIntegrationProfileId::new("profile")?,
        CredentialSlotId::new("primary")?,
    );
    assert!(matches!(result, Err(PrivateStoreError::UnsafeDirectory)));
    Ok(())
}

#[test]
fn replacement_is_always_a_complete_document() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    let store = fixture.store()?;
    store.initialize_selected(&fixture.record(1, CredentialStatus::Ready, b"first")?)?;
    let before_inode = fs::metadata(&fixture.path)?.ino();
    store.replace(
        CredentialGeneration::new(1)?,
        &fixture.record(2, CredentialStatus::Ready, b"second")?,
    )?;
    let after_inode = fs::metadata(&fixture.path)?.ino();
    assert_ne!(before_inode, after_inode);
    assert_eq!(fs::metadata(&fixture.path)?.mode() & 0o7777, 0o600);
    let loaded = store.load()?.ok_or("missing replacement")?;
    assert_eq!(
        store.acquire_ready(&loaded)?.payload().expose_secret(),
        b"second"
    );
    let leftovers = fs::read_dir(fixture.directory.path())?
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp."))
        .count();
    assert_eq!(leftovers, 0);
    Ok(())
}

#[test]
fn readers_and_claims_pin_only_their_path() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    let store = fixture.store()?;
    let peer = fixture.store()?;
    let independent = Fixture::new()?;
    let other = independent.store()?;
    let record = fixture.record(1, CredentialStatus::Ready, b"initial")?;
    let fence = record.fence();
    store.initialize_selected(&record)?;
    other.initialize_selected(&record)?;
    let reader = store.acquire_ready(&fence)?;
    assert!(matches!(
        peer.begin_refresh(&fence),
        Err(PrivateStoreError::StoreBusy)
    ));
    assert_eq!(other.logout(fence.generation())?.get(), 2);
    assert_eq!(other.status()?, Some(CredentialStatus::Revoked));
    assert_eq!(
        other.inspect_payload(|bytes| bytes.expose_secret().len())?,
        Some(0)
    );
    drop(reader);
    let claim = peer.begin_refresh(&fence)?;
    assert_eq!(
        store.offline_lifecycle()?,
        OfflineCredentialLifecycle::Refreshing
    );
    assert_eq!(store.logout_local(), Err(PrivateStoreError::StoreBusy));
    let ready = store.restore_refresh_definitely_not_started(claim)?;
    assert_eq!(ready.generation().get(), 3);
    assert!(matches!(
        peer.acquire_ready(&fence),
        Err(PrivateStoreError::FenceMismatch)
    ));
    assert_eq!(
        peer.acquire_ready(&ready)?.payload().expose_secret(),
        b"initial"
    );
    Ok(())
}

#[test]
fn a_claim_cannot_publish_to_another_path_with_the_same_fence()
-> Result<(), Box<dyn std::error::Error>> {
    let a = Fixture::new()?;
    let b = Fixture::new()?;
    let (first, second) = (a.store()?, b.store()?);
    let record = a.record(1, CredentialStatus::Ready, b"initial")?;
    first.initialize_selected(&record)?;
    second.initialize_selected(&record)?;
    let left = first.begin_refresh(&record.fence())?;
    let right = second.begin_refresh(&record.fence())?;
    assert_eq!(left.fence(), right.fence());
    assert!(matches!(
        first.try_current_ready(),
        Err(PrivateStoreError::StoreBusy)
    ));
    assert_eq!(
        second.complete_refresh(left.start(), a.record(3, CredentialStatus::Ready, b"new")?),
        Err(PrivateStoreError::RefreshClaimMismatch)
    );
    assert!(matches!(
        first.try_current_ready(),
        Err(PrivateStoreError::CredentialQuarantined)
    ));
    second.restore_refresh_definitely_not_started(right)?;
    assert_eq!(
        second.try_current_ready()?.payload().expose_secret(),
        b"initial"
    );
    Ok(())
}

#[test]
fn independent_handles_reject_a_cas_race() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    fixture.store()?.initialize_selected(&fixture.record(
        1,
        CredentialStatus::Ready,
        b"initial",
    )?)?;
    let first = fixture.store()?;
    let second = fixture.store()?;
    let profile = fixture.profile.clone();
    let account = fixture.account.clone();
    let barrier = Arc::new(Barrier::new(3));
    let mut workers = Vec::new();
    for (store, payload) in [(first, b"first".as_slice()), (second, b"second".as_slice())] {
        let barrier = Arc::clone(&barrier);
        let profile = profile.clone();
        let account = account.clone();
        workers.push(thread::spawn(move || {
            barrier.wait();
            let record = CredentialRecord::new(
                profile,
                account,
                CredentialGeneration::new(2).map_err(|_| PrivateStoreError::InvalidRecord)?,
                CredentialStatus::Ready,
                SecretBytes::new(payload.to_vec()),
            )
            .map_err(|_| PrivateStoreError::InvalidRecord)?;
            store.replace(
                CredentialGeneration::new(1).map_err(|_| PrivateStoreError::InvalidRecord)?,
                &record,
            )
        }));
    }
    barrier.wait();
    let results = workers
        .into_iter()
        .map(|worker| worker.join().map_err(|_| "CAS worker panicked"))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|result| **result == Err(PrivateStoreError::StaleWriter))
            .count(),
        1
    );
    assert_eq!(
        fixture
            .store()?
            .load()?
            .ok_or("missing winner")?
            .generation(),
        CredentialGeneration::new(2)?
    );
    Ok(())
}

#[test]
fn a_same_account_login_refuses_another_account_before_writing()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    let slot = CredentialSlotId::new("primary")?;
    let store = PrivateCredentialStore::open_slot(&fixture.path, fixture.profile.clone(), slot)?;
    store.initialize_selected(&fixture.record(1, CredentialStatus::Ready, b"account-a")?)?;
    let before = store.load()?.ok_or("missing selected account")?;
    let other = CredentialRecord::new(
        fixture.profile.clone(),
        AccountBinding::new("another-account")?,
        CredentialGeneration::new(2)?,
        CredentialStatus::Ready,
        SecretBytes::new(b"other".to_vec()),
    )?;
    assert_eq!(
        store.save_login(Some(&before), other, LoginReplacement::SameAccount),
        Err(PrivateStoreError::AccountReplacementRefused)
    );
    assert_eq!(store.load()?, Some(before.clone()), "nothing was written");
    let same = fixture.record(2, CredentialStatus::Ready, b"account-a-again")?;
    let relogged = store.save_login(Some(&before), same, LoginReplacement::SameAccount)?;
    assert_eq!(relogged.account_binding(), &fixture.account);
    let other = CredentialRecord::new(
        fixture.profile.clone(),
        AccountBinding::new("another-account")?,
        CredentialGeneration::new(3)?,
        CredentialStatus::Ready,
        SecretBytes::new(b"other".to_vec()),
    )?;
    let replaced = store.save_login(Some(&relogged), other, LoginReplacement::AnyAccount)?;
    assert_eq!(replaced.account_binding().as_str(), "another-account");
    Ok(())
}

#[test]
fn external_owner_lock_refuses_second_process_with_store_busy()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    let lock_path = fixture.directory.path().join(".credentials.json.lock");
    let lock_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600))?;
    rustix::fs::flock(
        &lock_file,
        rustix::fs::FlockOperation::NonBlockingLockExclusive,
    )?;

    assert_eq!(
        fixture.store().err(),
        Some(PrivateStoreError::StoreBusy),
        "another process holding the sibling owner lock must be refused with StoreBusy"
    );

    drop(lock_file);
    assert!(fixture.store().is_ok());
    Ok(())
}

#[cfg(feature = "auth-refresh")]
#[test]
fn dropped_claim_future_restores_unstarted_ready_record() -> Result<(), Box<dyn std::error::Error>>
{
    use std::future::Future;
    use std::time::Duration;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(2)
        .build()?
        .block_on(async {
            let fixture = Fixture::new()?;
            let store = fixture.store()?;
            let record = fixture.record(1, CredentialStatus::Ready, b"before")?;
            store.initialize_selected(&record)?;

            let fence = record.fence();
            let mut claim_fut = Box::pin(store.try_begin_claim(&fence, false));
            // Poll once so the blocking claim task is spawned, then drop the future
            // before it can hand the claim back to the caller.
            let pending = std::future::poll_fn(|cx| {
                std::task::Poll::Ready(claim_fut.as_mut().poll(cx).is_pending())
            })
            .await;
            drop(claim_fut);
            assert!(pending, "claim write should be in flight on blocking pool");

            let restored = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let fence = store
                        .on_disk(PrivateCredentialStore::load)
                        .await?
                        .ok_or("missing record")?;
                    if fence.status() == CredentialStatus::Ready {
                        return Ok::<_, Box<dyn std::error::Error>>(fence);
                    }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
            .await??;
            assert_eq!(restored.status(), CredentialStatus::Ready);
            assert_eq!(
                store.acquire_ready(&restored)?.payload().expose_secret(),
                b"before"
            );
            Ok(())
        })
}
