//! Pure comparison of a granted scope against a compiled subscription contract.

use crate::auth::CompatibilityDrift;

/// Checks only the scopes the caller actually requires, not its full request.
/// An omitted scope means the requested scope under RFC 6749 §5.1.
///
/// # Errors
///
/// Rejects a grant missing a required scope; ordering and extra grants are irrelevant.
pub fn validate_granted_scope(
    scope: Option<&str>,
    required: &str,
) -> Result<(), CompatibilityDrift> {
    let Some(scope) = scope else {
        return Ok(());
    };
    if required.split_ascii_whitespace().any(|required| {
        !scope
            .split_ascii_whitespace()
            .any(|served| served == required)
    }) {
        return Err(CompatibilityDrift::GrantedScope);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn granted_scope_requires_only_needed_scopes_and_accepts_supersets() {
        for scope in ["openid", ""] {
            assert_eq!(
                validate_granted_scope(Some(scope), "openid profile"),
                Err(CompatibilityDrift::GrantedScope)
            );
        }
        for scope in [
            "profile openid",
            "openid profile extra",
            "openid profile profile",
        ] {
            assert_eq!(
                validate_granted_scope(Some(scope), "openid profile"),
                Ok(())
            );
        }
        assert_eq!(validate_granted_scope(None, "openid profile"), Ok(()));
    }
}
