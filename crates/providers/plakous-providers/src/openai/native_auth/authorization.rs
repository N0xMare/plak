//! The one-use inference authorization that retains a Ready lease.

use super::{
    AuthError, CODEX_ORIGINATOR, CredentialFence, CredentialGenerationFingerprint, Digest,
    HeaderMap, HeaderName, HeaderValue, NativeCodexPreflightRequest, OpenAiTarget,
    ReadyCredentialLease, ResponsesPhysicalRequestBinding, StoredCredential, fmt,
    sensitive_header_value, user_agent,
};
use crate::auth::custody::CredentialField;

/// What an authorization holds its credential headers from.
pub(super) enum AuthorizationMaterial {
    /// The exact Ready lease and the record it read, under local custody.
    Local {
        lease: ReadyCredentialLease,
        credential: StoredCredential,
    },
    /// A custodian's fields for the expected fence and the login selection
    /// its facts named; the custodian checks the fence again at injection.
    Custodied {
        authorization: HeaderValue,
        account: HeaderValue,
    },
}

/// Private one-use inference authorization retaining the exact Ready lease.
pub(in crate::openai) struct NativeCodexAuthorization {
    pub(super) material: AuthorizationMaterial,
    pub(super) expected_fence: CredentialFence,
    pub(super) expected_selection_epoch: Digest,
    pub(super) preflight: NativeCodexPreflightRequest,
    pub(super) headers_consumed: bool,
}

impl NativeCodexAuthorization {
    pub(in crate::openai) fn credential_generation(&self) -> CredentialGenerationFingerprint {
        // The login selection is stable across refreshes; the generation
        // keeps one fingerprint per stored credential generation.
        let mut binding = self.expected_selection_epoch.bytes().to_vec();
        binding.extend_from_slice(&self.expected_fence.generation().get().to_be_bytes());
        match CredentialGenerationFingerprint::mint_exact(
            crate::auth::api_key::CredentialProviderTag::OpenAiPlatform,
            &binding,
        ) {
            Ok(fingerprint) => fingerprint,
            Err(_) => unreachable!("a digest is a valid credential-generation binding"),
        }
    }

    pub(in crate::openai) fn revalidate(
        &self,
        target: &OpenAiTarget,
        physical: &ResponsesPhysicalRequestBinding,
    ) -> Result<(), AuthError> {
        self.preflight.target().validate_route(target.route())?;
        if physical != self.preflight.physical()
            || target.native_codex_credential_selection()
                != Some((&self.expected_fence, self.expected_selection_epoch))
        {
            return Err(AuthError::BindingMismatch);
        }
        if let AuthorizationMaterial::Local { lease, credential } = &self.material
            && (lease.fence() != self.expected_fence
                || self.expected_fence.account_binding().as_str() != credential.account_id)
        {
            return Err(AuthError::BindingMismatch);
        }
        Ok(())
    }

    pub(in crate::openai) fn authorize_headers(
        &mut self,
        target: &OpenAiTarget,
        physical: &ResponsesPhysicalRequestBinding,
        headers: &mut HeaderMap,
    ) -> Result<(), AuthError> {
        if self.headers_consumed {
            return Err(AuthError::AuthorizationAlreadyResolved);
        }
        self.revalidate(target, physical)?;
        let (authorization, account) = match &self.material {
            AuthorizationMaterial::Local { credential, .. } => {
                let bearer = CredentialField::bearer(credential.access_token.as_bytes());
                let authorization = sensitive_header_value(bearer.into_header_bytes())
                    .map_err(|_| AuthError::SourceFailure)?;
                let account = CredentialField::exact(credential.account_id.as_bytes().to_vec());
                let account = sensitive_header_value(account.into_header_bytes())
                    .map_err(|_| AuthError::BindingMismatch)?;
                (authorization, account)
            }
            AuthorizationMaterial::Custodied {
                authorization,
                account,
            } => (authorization.clone(), account.clone()),
        };
        headers.insert(HeaderName::from_static("authorization"), authorization);
        headers.insert(HeaderName::from_static("chatgpt-account-id"), account);
        headers.insert(
            HeaderName::from_static("originator"),
            HeaderValue::from_static(CODEX_ORIGINATOR),
        );
        headers.insert(
            HeaderName::from_static("user-agent"),
            HeaderValue::from_static(user_agent()),
        );
        self.headers_consumed = true;
        Ok(())
    }
}

impl fmt::Debug for NativeCodexAuthorization {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("NativeCodexAuthorization(<redacted lease-bound grant>)")
    }
}
