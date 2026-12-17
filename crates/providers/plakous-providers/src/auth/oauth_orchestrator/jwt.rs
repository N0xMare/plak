//! The one signed identity decode boundary.

/// Verifies a signed identity using the process's JWT provider.
///
/// Installs the verification-only ring provider before the first decode unless
/// an embedder already called `CryptoProvider::install_default`. An embedder
/// needing another provider must install it before the first Plakous identity
/// verification; later installation and crate-feature defaults do not replace it.
///
/// # Errors
///
/// Returns the JWT signature, algorithm, key or claim validation failure.
#[allow(
    clippy::disallowed_methods,
    reason = "the one JWT decode boundary installs the process provider before verifying"
)]
pub fn decode<T: serde::de::DeserializeOwned>(
    token: &str,
    key: &jsonwebtoken::DecodingKey,
    validation: &jsonwebtoken::Validation,
) -> jsonwebtoken::errors::Result<jsonwebtoken::TokenData<T>> {
    crate::auth::jwt_crypto::install();
    jsonwebtoken::decode(token, key, validation)
}
