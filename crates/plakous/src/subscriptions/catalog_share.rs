//! A host's share of the non-secret Codex catalog documents its lines read
//! through a credential gateway (spec 02 §4.7, spec 01 §7.5).
//!
//! A line that opens a Codex route asks the share for the document its
//! login's catalog was last read as, keyed by the gateway account, its
//! account binding and login selection, and the catalog revision. It adopts
//! that document only while the login is Ready with current consent, under
//! the same account and selection, inside the window the document was
//! observed in; the resolver checks all of that again under its own due
//! refresh. Anything else reads the catalog live. A live read is published
//! when the account and selection did not change while it ran; the
//! credential generation may. Publication never fails or warns the read.

use std::future::Future;
use std::pin::Pin;

use plakous_model::Timestamp;
use plakous_providers::auth::custody::gateway::GatewayCustodian;
use plakous_providers::auth::custody::{AccountFacts, Consent, CustodySlot, CustodyStatus};
use plakous_providers::openai::{
    CodexCatalogSnapshot, CodexModelCatalog, CodexModelResolver, NativeCodexAuthError,
};

/// The key a host shares one login's Codex catalog under.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct CodexCatalogKey {
    /// The gateway account.
    pub account: String,
    /// The account binding digest the gateway reports, in hex.
    pub account_binding: String,
    /// The login selection digest the gateway reports, in hex.
    pub selection: String,
    /// The catalog revision ([`CodexCatalogSnapshot::revision`]).
    pub revision: String,
}

impl CodexCatalogKey {
    /// The key of `account` as `facts` show it; `None` unless they are
    /// Ready with current consent and name the account and selection.
    #[must_use]
    pub fn of(account: &str, facts: &AccountFacts) -> Option<Self> {
        let consent = facts.profile.as_ref().map(|profile| profile.consent);
        if facts.status != CustodyStatus::Ready || consent != Some(Consent::Current) {
            return None;
        }
        Some(Self {
            account: account.to_owned(),
            account_binding: facts.account_binding?.to_hex(),
            selection: facts.selection_epoch_digest?.to_hex(),
            revision: CodexCatalogSnapshot::revision(),
        })
    }
}

/// A future of the share, polled on the line's own runtime.
pub type ShareFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// Where a host keeps the Codex catalogs its lines share.
pub trait CodexCatalogShare {
    /// The document kept under `key`, if any.
    fn get<'a>(&'a self, key: &'a CodexCatalogKey)
    -> ShareFuture<'a, Option<CodexCatalogSnapshot>>;

    /// Offers `snapshot` under `key`. The host may decline or fail; the
    /// caller neither waits on nor reports the outcome.
    fn put<'a>(
        &'a self,
        key: &'a CodexCatalogKey,
        snapshot: &'a CodexCatalogSnapshot,
    ) -> ShareFuture<'a, ()>;
}

/// Reads `resolver`'s catalog for the login at `slot`, whose facts before
/// the read are `before`: adopted from `share` when it keeps a document the
/// resolver admits at `now`, otherwise fetched, and the fetched document is
/// offered to `share` when the gateway's fresh facts show the account and
/// selection held.
///
/// # Errors
/// The live read's refusal. A refused adoption is not an error.
pub async fn read_codex_catalog(
    resolver: &CodexModelResolver,
    custodian: &GatewayCustodian,
    slot: &CustodySlot,
    before: &AccountFacts,
    share: Option<&dyn CodexCatalogShare>,
    now: Timestamp,
) -> Result<CodexModelCatalog, NativeCodexAuthError> {
    let shared = share.zip(CodexCatalogKey::of(slot.as_str(), before));
    if let Some((share, key)) = &shared
        && let Some(snapshot) = share.get(key).await
        && snapshot.expires_at > now.seconds()
        && let Ok(catalog) = resolver.adopt_catalog(&snapshot).await
    {
        return Ok(catalog);
    }
    let catalog = resolver.refresh_catalog().await?;
    if let Some((share, key)) = shared
        && let Some(snapshot) = resolver.catalog_snapshot()
        && let Ok(after) = custodian.fresh_facts(slot).await
        && CodexCatalogKey::of(slot.as_str(), &after).as_ref() == Some(&key)
    {
        share.put(&key, &snapshot).await;
    }
    Ok(catalog)
}
