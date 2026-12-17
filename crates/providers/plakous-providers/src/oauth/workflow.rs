//! Credential-free OAuth parsing and string construction shared by the three
//! provider tables: token form fields, granted-scope checks, access-token
//! timing, and (for the native logins) callback query parsing and HTTP/1.1
//! loopback request/response framing.

#[cfg(all(feature = "auth-refresh", not(target_arch = "wasm32")))]
mod callback;
mod drift;
mod error;
mod form;
#[cfg(all(feature = "auth-refresh", not(target_arch = "wasm32")))]
mod http11_get;
#[cfg(all(feature = "auth-refresh", not(target_arch = "wasm32")))]
mod http11_response;

#[cfg(all(feature = "auth-refresh", not(target_arch = "wasm32")))]
pub use callback::{
    CallbackQueryPolicy, OAuthCallbackOutcome, parse_loopback_callback_target,
    parse_remote_authorization_input,
};
pub use drift::validate_granted_scope;
pub use error::OAuthWorkflowError;
pub use form::{authorization_code_token_form, refresh_token_form, unsigned_access_token_exp};
#[cfg(all(feature = "auth-refresh", not(target_arch = "wasm32")))]
pub use http11_get::parse_http11_get_request;
#[cfg(all(feature = "auth-refresh", not(target_arch = "wasm32")))]
pub use http11_response::{LoopbackCallbackOutcome, LoopbackCallbackPage};
