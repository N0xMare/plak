//! Shared pure OAuth workflow helpers for subscription dialects.
//!
//! Credential-free parsing and string construction only: token form fields,
//! callback query parsing, granted-scope checks, access-token timing, and
//! HTTP/1.1 request/response framing. Loopback reads and the JWKS cache live
//! in `oauth_orchestrator` (`auth-refresh`); the provider tables and login
//! flows live in `crate::oauth`.

mod callback;
mod drift;
mod error;
mod form;
mod http11_get;
mod http11_response;

pub use callback::{
    CallbackQueryPolicy, OAuthCallbackOutcome, loopback_redirect_authority,
    parse_absolute_redirect_query, parse_loopback_callback_target, parse_oauth_callback_query,
    parse_remote_authorization_input,
};
pub use drift::validate_granted_scope;
pub use error::OAuthWorkflowError;
pub use form::{
    authorization_code_token_form, decode_json_bounded, refresh_token_form, remaining_until,
    unsigned_access_token_exp, unverified_jwt_timing,
};
pub use http11_get::{Http11GetRequest, is_http_token_byte, parse_http11_get_request};
pub use http11_response::{
    LoopbackCallbackOutcome, LoopbackCallbackPage, format_http11_text_response,
};
