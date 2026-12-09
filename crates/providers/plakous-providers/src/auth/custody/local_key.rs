//! Local custody of API keys: the key an application holds for one slot,
//! lowered into its provider's credential header.

use std::sync::Arc;

use super::{
    AccountFacts, CredentialCustodian, CredentialField, CredentialFields, CustodyError,
    CustodyFuture, CustodySlot, CustodyStatus, ExpectedFence, IdentityDigest, KeyFacts, KeySource,
    RefreshRequest,
};
use crate::auth::CredentialGeneration;
use crate::auth::api_key::{
    ApiKey, CredentialProviderTag, ExposeApiKey as _, KEY_BINDING_IDENTITY, provider_key_binding,
};

const KEY_ACCOUNT_DOMAIN: &[u8] = b"plak.custody.key-account.v1";
const KEY_AUTHORITY_DOMAIN: &[u8] = b"plak.custody.key-authority.v1";
const KEYLESS_ACCOUNT_DOMAIN: &[u8] = b"plakous.custody.keyless-account.v1";

/// How an API key is lowered into its credential header value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeyHeaderForm {
    /// `Bearer <key>`.
    Bearer,
    /// The key itself.
    Raw,
}

impl KeyHeaderForm {
    /// The header value for `key`.
    #[must_use]
    pub fn field(self, key: &ApiKey) -> CredentialField {
        let text = key.expose_secret().as_bytes();
        match self {
            Self::Bearer => CredentialField::bearer(text),
            Self::Raw => CredentialField::exact(text.to_vec()),
        }
    }
}

/// Which header one kind's key fills, and how.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct KeyInjection {
    /// The provider whose generation fingerprint the key mints.
    pub provider: CredentialProviderTag,
    /// The lowercase header name.
    pub header: &'static str,
    /// The value form.
    pub form: KeyHeaderForm,
}

/// One locally held key and where it came from.
#[derive(Debug)]
pub struct LocalKey {
    /// The key.
    pub key: ApiKey,
    /// Its source.
    pub source: KeySource,
    /// The environment variable that won, when one did.
    pub env_var: Option<String>,
}

/// The application's key lookup for one slot.
pub trait LocalKeyStore: Send + Sync {
    /// The slot's current key, or `None` when none is configured.
    ///
    /// # Errors
    /// [`CustodyError::Store`] when the key cannot be read safely.
    fn key(&self, slot: &CustodySlot) -> Result<Option<LocalKey>, CustodyError>;
}

/// Local custody of API keys over an application's [`LocalKeyStore`].
///
/// A key's account binding is a digest of its slot; its generation is the
/// leading eight bytes of its generation fingerprint, so replacing the key
/// moves the fence without changing the account. A key whose route binds a
/// digest of its bytes ([`provider_key_binding`]) reports that digest as
/// wire identity under [`KEY_BINDING_IDENTITY`].
#[derive(Clone)]
pub struct LocalKeyCustodian {
    store: Arc<dyn LocalKeyStore>,
    injection: fn(&str) -> Option<KeyInjection>,
    key_binding_scope: Option<IdentityDigest>,
    key_optional: bool,
}

impl LocalKeyCustodian {
    /// Custody over `store`, with `injection` naming each kind's header rule;
    /// a kind without one is unknown.
    #[must_use]
    pub fn new(store: Arc<dyn LocalKeyStore>, injection: fn(&str) -> Option<KeyInjection>) -> Self {
        Self {
            store,
            injection,
            key_binding_scope: None,
            key_optional: false,
        }
    }

    /// Makes the key optional: a slot without one is ready and answers no
    /// credential field, for an operator-configured endpoint that takes no
    /// credential. Storing or removing a key moves the account fence, so a
    /// request prepared on one side of that change is never sent on the
    /// other.
    #[must_use]
    pub const fn with_optional_key(mut self) -> Self {
        self.key_optional = true;
        self
    }

    /// Binds the account fence to an operator-selected route and to the exact
    /// key, so a changed source or key cannot reprepare an old request.
    #[must_use]
    pub const fn with_key_binding_scope(mut self, scope: IdentityDigest) -> Self {
        self.key_binding_scope = Some(scope);
        self
    }

    fn current(
        &self,
        slot: &CustodySlot,
    ) -> Result<(AccountFacts, Option<LocalKey>), CustodyError> {
        let injection = (self.injection)(slot.kind()).ok_or(CustodyError::UnknownAccount)?;
        let Some(local) = self.store.key(slot)? else {
            let mut facts = AccountFacts::signed_out(slot.clone());
            facts.key = Some(KeyFacts {
                source: KeySource::Missing,
                fingerprint: None,
                env_var: None,
            });
            if self.key_optional {
                let scope = self.key_binding_scope;
                facts.status = CustodyStatus::Ready;
                facts.generation =
                    Some(CredentialGeneration::new(1).map_err(|_| CustodyError::Internal)?);
                facts.account_binding = Some(IdentityDigest::derive(
                    KEYLESS_ACCOUNT_DOMAIN,
                    &[
                        slot.as_str().as_bytes(),
                        scope.as_ref().map_or(&[][..], |scope| scope.as_bytes()),
                    ],
                ));
                facts.credential_authority = Some(IdentityDigest::derive(
                    KEY_AUTHORITY_DOMAIN,
                    &[slot.as_str().as_bytes()],
                ));
            }
            return Ok((facts, None));
        };
        let fingerprint = local
            .key
            .generation_grant(injection.provider, ())
            .fingerprint();
        let leading: [u8; 8] = fingerprint.as_bytes()[..8]
            .try_into()
            .map_err(|_| CustodyError::Internal)?;
        let generation = CredentialGeneration::new(u64::from_be_bytes(leading).max(1))
            .map_err(|_| CustodyError::Internal)?;
        let mut facts = AccountFacts::signed_out(slot.clone());
        facts.status = CustodyStatus::Ready;
        facts.generation = Some(generation);
        facts.account_binding = Some(if let Some(scope) = self.key_binding_scope {
            IdentityDigest::derive(
                b"plak.custody.scoped-key-account.v1",
                &[
                    slot.as_str().as_bytes(),
                    scope.as_bytes(),
                    fingerprint.as_bytes(),
                ],
            )
        } else {
            IdentityDigest::derive(KEY_ACCOUNT_DOMAIN, &[slot.as_str().as_bytes()])
        });
        facts.credential_authority = Some(IdentityDigest::derive(
            KEY_AUTHORITY_DOMAIN,
            &[slot.as_str().as_bytes()],
        ));
        facts.key = Some(KeyFacts {
            source: local.source,
            fingerprint: Some(fingerprint.to_hex()),
            env_var: local.env_var.clone(),
        });
        if let Some(binding) = provider_key_binding(injection.provider, &local.key) {
            facts.wire_identity.insert(
                KEY_BINDING_IDENTITY.to_owned(),
                IdentityDigest::from_bytes(*binding.bytes()).to_hex(),
            );
        }
        Ok((facts, Some(local)))
    }
}

impl std::fmt::Debug for LocalKeyCustodian {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("LocalKeyCustodian(<redacted>)")
    }
}

impl CredentialCustodian for LocalKeyCustodian {
    fn facts<'a>(&'a self, slot: &'a CustodySlot) -> CustodyFuture<'a, AccountFacts> {
        Box::pin(async move { self.current(slot).map(|(facts, _)| facts) })
    }

    fn refresh<'a>(
        &'a self,
        slot: &'a CustodySlot,
        _request: RefreshRequest,
    ) -> CustodyFuture<'a, AccountFacts> {
        // A key has no grant to renew: every refresh answers current facts.
        Box::pin(async move { self.current(slot).map(|(facts, _)| facts) })
    }

    fn fields<'a>(
        &'a self,
        slot: &'a CustodySlot,
        expected: &'a ExpectedFence,
    ) -> CustodyFuture<'a, CredentialFields> {
        Box::pin(async move {
            let injection = (self.injection)(slot.kind()).ok_or(CustodyError::UnknownAccount)?;
            let (facts, local) = self.current(slot)?;
            facts.check_fence(expected)?;
            let Some(local) = local else {
                // A ready slot without a key is an optional key left unset.
                return Ok(CredentialFields::new());
            };
            let mut fields = CredentialFields::new();
            fields.push(injection.header, injection.form.field(&local.key));
            Ok(fields)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    struct OptionalStore(AtomicBool);

    impl LocalKeyStore for OptionalStore {
        fn key(&self, _: &CustodySlot) -> Result<Option<LocalKey>, CustodyError> {
            if !self.0.load(Ordering::Relaxed) {
                return Ok(None);
            }
            Ok(Some(LocalKey {
                key: ApiKey::new("stored-fixture").map_err(|_| CustodyError::Store)?,
                source: KeySource::File,
                env_var: None,
            }))
        }
    }

    #[tokio::test]
    async fn an_optional_key_is_ready_without_fields_and_fenced_from_a_stored_key()
    -> Result<(), CustodyError> {
        let store = Arc::new(OptionalStore(AtomicBool::new(false)));
        let injection = |_: &str| {
            Some(KeyInjection {
                provider: CredentialProviderTag::OpenAiCompat,
                header: "authorization",
                form: KeyHeaderForm::Bearer,
            })
        };
        let slot = CustodySlot::new("fixture")?;
        // A required key that is missing stays signed out.
        let required = LocalKeyCustodian::new(store.clone(), injection);
        let facts = required.facts(&slot).await?;
        assert_eq!(facts.status, CustodyStatus::SignedOut);
        assert!(facts.expected_fence().is_none());

        let scope = |scope: &[u8]| IdentityDigest::derive(b"fixture", &[scope]);
        let optional = LocalKeyCustodian::new(store.clone(), injection)
            .with_key_binding_scope(scope(b"first"))
            .with_optional_key();
        let facts = optional.facts(&slot).await?;
        assert_eq!(facts.status, CustodyStatus::Ready);
        assert_eq!(
            facts.key.as_ref().map(|key| key.source),
            Some(KeySource::Missing)
        );
        let keyless = facts.expected_fence().ok_or(CustodyError::Internal)?;
        assert!(optional.fields(&slot, &keyless).await?.is_empty());
        // Another operator scope is another account.
        let other = LocalKeyCustodian::new(store.clone(), injection)
            .with_key_binding_scope(scope(b"other"))
            .with_optional_key();
        assert!(matches!(
            other.fields(&slot, &keyless).await,
            Err(CustodyError::AccountChanged)
        ));

        // Storing a key moves the fence: the keyless request is refused and
        // a freshly prepared one carries the bearer.
        store.0.store(true, Ordering::Relaxed);
        assert!(matches!(
            optional.fields(&slot, &keyless).await,
            Err(CustodyError::AccountChanged)
        ));
        let keyed = optional
            .facts(&slot)
            .await?
            .expected_fence()
            .ok_or(CustodyError::Internal)?;
        assert_eq!(
            optional
                .fields(&slot, &keyed)
                .await?
                .names()
                .collect::<Vec<_>>(),
            ["authorization"]
        );
        // Removing it moves the fence back.
        store.0.store(false, Ordering::Relaxed);
        assert!(optional.fields(&slot, &keyed).await.is_err());
        assert!(optional.fields(&slot, &keyless).await?.is_empty());
        Ok(())
    }

    struct TestStore(AtomicBool);

    impl LocalKeyStore for TestStore {
        fn key(&self, _: &CustodySlot) -> Result<Option<LocalKey>, CustodyError> {
            let value = if self.0.load(Ordering::Relaxed) {
                "replacement-fixture"
            } else {
                "original-fixture"
            };
            Ok(Some(LocalKey {
                key: ApiKey::new(value).map_err(|_| CustodyError::Store)?,
                source: KeySource::File,
                env_var: None,
            }))
        }
    }

    #[tokio::test]
    async fn scoped_key_custody_never_reprepares_after_a_key_or_scope_change()
    -> Result<(), CustodyError> {
        let store = Arc::new(TestStore(AtomicBool::new(false)));
        let custodian = |scope| {
            LocalKeyCustodian::new(store.clone(), |_| {
                Some(KeyInjection {
                    provider: CredentialProviderTag::OpenAiPlatform,
                    header: "authorization",
                    form: KeyHeaderForm::Bearer,
                })
            })
            .with_key_binding_scope(IdentityDigest::derive(b"fixture", &[scope]))
        };
        let slot = CustodySlot::new("fixture")?;
        let first = custodian(b"first");
        let fence = first
            .facts(&slot)
            .await?
            .expected_fence()
            .ok_or(CustodyError::Internal)?;
        assert!(first.fields(&slot, &fence).await.is_ok());
        assert!(matches!(
            custodian(b"other").fields(&slot, &fence).await,
            Err(CustodyError::AccountChanged)
        ));
        store.0.store(true, Ordering::Relaxed);
        assert!(matches!(
            first.fields(&slot, &fence).await,
            Err(CustodyError::AccountChanged)
        ));
        Ok(())
    }
}
