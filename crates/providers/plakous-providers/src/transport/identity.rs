//! The embedding product's client identity on provider requests.
//!
//! A process speaks to providers as one product. The embedder names it once
//! at startup; an embedder that names none speaks as the library.

use std::fmt;
use std::sync::OnceLock;

const LIBRARY_PRODUCT: &str = "plakous";
const MAX_TOKEN_BYTES: usize = 64;

/// The product and version a process sends as its `User-Agent` on the
/// requests this crate builds under its own name: subscription login,
/// refresh, usage, catalog and inference traffic.
///
/// It never replaces a value a provider's reviewed profile pins, such as an
/// OAuth originator or a provider client's own user agent.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClientIdentity {
    user_agent: String,
}

impl ClientIdentity {
    /// Names a client `product/version`.
    ///
    /// # Errors
    /// Rejects a product or version that is empty, longer than 64 bytes, or
    /// holds anything but ASCII letters, digits, `.`, `-`, `_` and `+`.
    pub fn new(product: &str, version: &str) -> Result<Self, ClientIdentityError> {
        if !is_token(product) || !is_token(version) {
            return Err(ClientIdentityError::Invalid);
        }
        Ok(Self {
            user_agent: format!("{product}/{version}"),
        })
    }

    /// Names a client `product/<this library's version>`, for a product
    /// released in step with the library.
    ///
    /// # Errors
    /// Rejects a product that is not a short ASCII token, as [`Self::new`]
    /// does.
    pub fn at_library_version(product: &str) -> Result<Self, ClientIdentityError> {
        Self::new(product, env!("CARGO_PKG_VERSION"))
    }

    /// The `User-Agent` value: `product/version`.
    #[must_use]
    pub fn user_agent(&self) -> &str {
        &self.user_agent
    }

    fn library() -> Self {
        Self {
            user_agent: format!("{LIBRARY_PRODUCT}/{}", env!("CARGO_PKG_VERSION")),
        }
    }
}

fn is_token(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= MAX_TOKEN_BYTES
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b'+'))
}

/// Why a client identity was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClientIdentityError {
    /// The product or version is not a short ASCII token.
    Invalid,
    /// Another identity is already in effect for this process.
    AlreadyInEffect,
}

impl fmt::Display for ClientIdentityError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Invalid => "client identity product and version must be short ASCII tokens",
            Self::AlreadyInEffect => "another client identity is already in effect",
        })
    }
}

impl std::error::Error for ClientIdentityError {}

static IN_EFFECT: OnceLock<ClientIdentity> = OnceLock::new();

/// Names the embedding product for every provider request this process
/// builds. Call it once at startup, before the first provider request.
/// Naming the identity already in effect again succeeds.
///
/// # Errors
/// Refuses when a different identity is already in effect, including the
/// library's own once a request has been built under it: an identity never
/// changes within a process.
pub fn install_client_identity(identity: ClientIdentity) -> Result<(), ClientIdentityError> {
    install_into(&IN_EFFECT, identity)
}

/// The identity in effect: the installed one, else the library's own
/// (`plakous/<version>`), which the first read fixes for the process.
#[must_use]
pub fn client_identity() -> &'static ClientIdentity {
    IN_EFFECT.get_or_init(ClientIdentity::library)
}

fn install_into(
    cell: &OnceLock<ClientIdentity>,
    identity: ClientIdentity,
) -> Result<(), ClientIdentityError> {
    match cell.set(identity) {
        Ok(()) => Ok(()),
        Err(offered) if cell.get() == Some(&offered) => Ok(()),
        Err(_) => Err(ClientIdentityError::AlreadyInEffect),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests {
    use super::*;

    #[test]
    fn an_identity_is_one_product_token_and_one_version_token() {
        let plak = ClientIdentity::new("plak", "0.0.5").unwrap();
        assert_eq!(plak.user_agent(), "plak/0.0.5");
        assert_eq!(
            ClientIdentity::at_library_version("plak")
                .unwrap()
                .user_agent(),
            concat!("plak/", env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(
            ClientIdentity::new("Acme_Agent", "1.2.3-rc.1+build5")
                .unwrap()
                .user_agent(),
            "Acme_Agent/1.2.3-rc.1+build5"
        );
        assert_eq!(
            ClientIdentity::library().user_agent(),
            concat!("plakous/", env!("CARGO_PKG_VERSION"))
        );
        let long = "a".repeat(65);
        for (product, version) in [
            ("", "1"),
            ("acme", ""),
            ("acme agent", "1"),
            ("acme/1", "1"),
            ("acme", "1\r\nx-injected: 1"),
            ("acmé", "1"),
            (long.as_str(), "1"),
        ] {
            assert_eq!(
                ClientIdentity::new(product, version),
                Err(ClientIdentityError::Invalid),
                "{product:?} {version:?}"
            );
        }
    }

    #[test]
    fn the_first_identity_holds_for_the_process() {
        let acme = ClientIdentity::new("acme", "1.0").unwrap();
        let other = ClientIdentity::new("other", "1.0").unwrap();

        let named = OnceLock::new();
        assert_eq!(install_into(&named, acme.clone()), Ok(()));
        assert_eq!(install_into(&named, acme.clone()), Ok(()));
        assert_eq!(
            install_into(&named, other),
            Err(ClientIdentityError::AlreadyInEffect)
        );
        assert_eq!(named.get(), Some(&acme));

        // A request built before any install fixed the library's identity.
        let read_first = OnceLock::new();
        let library = read_first.get_or_init(ClientIdentity::library).clone();
        assert_eq!(
            install_into(&read_first, acme),
            Err(ClientIdentityError::AlreadyInEffect)
        );
        assert_eq!(install_into(&read_first, library), Ok(()));
    }
}
