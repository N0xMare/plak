//! A host's share of the non-secret Codex and SuperGrok catalog documents
//! its lines read through a credential gateway (spec 02 §4.7, spec 01 §7.5).
//!
//! A line that opens a Codex or SuperGrok route asks the share for the
//! document its login's catalog was last read as, keyed by the gateway
//! account, its account binding and login selection, and the catalog
//! revision. It adopts that document only while the login is Ready with
//! current consent, under the same account and selection, inside the window
//! the document was observed in; the provider checks all of that again
//! under its own due refresh. Anything else reads the catalog live. A live
//! read is published when the account and selection did not change while it
//! ran; the credential generation may. Publication never fails or warns the
//! read.

use std::future::Future;
use std::pin::Pin;

use plakous_model::Timestamp;
use plakous_providers::auth::custody::gateway::GatewayCustodian;
use plakous_providers::auth::custody::{AccountFacts, Consent, CustodySlot, CustodyStatus};
#[cfg(feature = "codex")]
use plakous_providers::routes::codex_oauth::{
    CodexCatalogSnapshot, CodexModelCatalog, CodexModelResolver, NativeCodexAuthError,
};
#[cfg(feature = "grok")]
use plakous_providers::routes::supergrok_oauth::{
    XaiCatalogSnapshot, XaiNativeAuthError, XaiNativeAuthManager, XaiNativeCatalogReceipt,
};

/// The key a host shares one login's catalog under.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct CatalogKey {
    /// The gateway account.
    pub account: String,
    /// The account binding digest the gateway reports, in hex.
    pub account_binding: String,
    /// The login selection digest the gateway reports, in hex.
    pub selection: String,
    /// The catalog revision of the snapshot kind (such as
    /// [`CodexCatalogSnapshot::revision`]).
    pub revision: String,
}

impl CatalogKey {
    /// The key of `account`'s catalog at `revision` as `facts` show it;
    /// `None` unless they are Ready with current consent and name the
    /// account and selection.
    #[must_use]
    pub fn of(account: &str, facts: &AccountFacts, revision: String) -> Option<Self> {
        let consent = facts.profile.as_ref().map(|profile| profile.consent);
        if facts.status != CustodyStatus::Ready || consent != Some(Consent::Current) {
            return None;
        }
        Some(Self {
            account: account.to_owned(),
            account_binding: facts.account_binding?.to_hex(),
            selection: facts.selection_epoch_digest?.to_hex(),
            revision,
        })
    }
}

/// A future of the share, polled on the line's own runtime.
pub type ShareFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// Where a host keeps the catalog snapshots `S` its lines share.
pub trait CatalogShare<S> {
    /// The document kept under `key`, if any.
    fn get<'a>(&'a self, key: &'a CatalogKey) -> ShareFuture<'a, Option<S>>;

    /// Offers `snapshot` under `key`. The caller awaits this future. Enqueue
    /// the write or decline it promptly, without waiting for durable storage;
    /// publication failures do not invalidate the live catalog.
    fn put<'a>(&'a self, key: &'a CatalogKey, snapshot: &'a S) -> ShareFuture<'a, ()>;
}

/// Offers `snapshot`, read live under `key`, to `share` when the gateway's
/// fresh facts show the account and selection held.
async fn publish<S>(
    share: &dyn CatalogShare<S>,
    key: &CatalogKey,
    snapshot: Option<S>,
    custodian: &GatewayCustodian,
    slot: &CustodySlot,
) {
    if let Some(snapshot) = snapshot
        && let Ok(after) = custodian.fresh_facts(slot).await
        && CatalogKey::of(slot.as_str(), &after, key.revision.clone()).as_ref() == Some(key)
    {
        share.put(key, &snapshot).await;
    }
}

/// Reads `resolver`'s catalog for the login at `slot`, whose facts before
/// the read are `before`: adopted from `share` when it keeps a document the
/// resolver admits at `now`, otherwise fetched, and the fetched document is
/// offered to `share` when the gateway's fresh facts show the account and
/// selection held.
///
/// # Errors
/// The live read's refusal. A refused adoption is not an error.
#[cfg(feature = "codex")]
pub async fn read_codex_catalog(
    resolver: &CodexModelResolver,
    custodian: &GatewayCustodian,
    slot: &CustodySlot,
    before: &AccountFacts,
    share: Option<&dyn CatalogShare<CodexCatalogSnapshot>>,
    now: Timestamp,
) -> Result<CodexModelCatalog, NativeCodexAuthError> {
    let shared = share.zip(CatalogKey::of(
        slot.as_str(),
        before,
        CodexCatalogSnapshot::revision(),
    ));
    if let Some((share, key)) = &shared
        && let Some(snapshot) = share.get(key).await
        && snapshot.expires_at > now.seconds()
        && let Ok(catalog) = resolver.adopt_catalog(&snapshot).await
    {
        return Ok(catalog);
    }
    let catalog = resolver.refresh_catalog().await?;
    if let Some((share, key)) = shared {
        publish(share, &key, resolver.catalog_snapshot(), custodian, slot).await;
    }
    Ok(catalog)
}

/// Reads `manager`'s SuperGrok catalog for the login at `slot`, as
/// [`read_codex_catalog`] reads a Codex one: adopted from `share` when the
/// manager admits its document at `now`, otherwise fetched and offered
/// back. The manager then resolves against the admitted catalog.
///
/// # Errors
/// The live read's refusal. A refused adoption is not an error.
#[cfg(feature = "grok")]
pub async fn read_grok_catalog(
    manager: &XaiNativeAuthManager,
    custodian: &GatewayCustodian,
    slot: &CustodySlot,
    before: &AccountFacts,
    share: Option<&dyn CatalogShare<XaiCatalogSnapshot>>,
    now: Timestamp,
) -> Result<XaiNativeCatalogReceipt, XaiNativeAuthError> {
    let shared = share.zip(CatalogKey::of(
        slot.as_str(),
        before,
        XaiCatalogSnapshot::revision(),
    ));
    if let Some((share, key)) = &shared
        && let Some(snapshot) = share.get(key).await
        && snapshot.expires_at > now.seconds()
        && let Ok(receipt) = manager.adopt_catalog(&snapshot).await
    {
        return Ok(receipt);
    }
    let receipt = manager.refresh_catalog().await?;
    if let Some((share, key)) = shared {
        publish(share, &key, manager.catalog_snapshot(), custodian, slot).await;
    }
    Ok(receipt)
}
