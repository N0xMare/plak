//! The curated provider surfaces, one file per provider: re-exports and
//! constructors over `plakous-providers`. The crate root re-exports each
//! module at its historical path, such as `plakous::openai`.

/// Curated Anthropic integration configuration.
///
/// Includes the API-key `AnthropicLanguageModel` and its explicit credential
/// inputs. Route qualification and admission remain separate from nameability.
#[cfg(feature = "anthropic")]
#[cfg(any(not(target_arch = "wasm32"), feature = "gateway-client"))]
pub mod anthropic;

/// Exact-origin OpenAI API-key execution and the separate Codex subscription integration.
///
/// The colliding upstream names are re-exported only under `OpenAi*` names.
#[cfg(feature = "openai")]
pub mod openai;

/// Direct Chat Completions for an operator-configured endpoint.
#[cfg(feature = "openai-compat")]
#[cfg(any(not(target_arch = "wasm32"), feature = "gateway-client"))]
pub mod openai_compat;

/// Curated OpenRouter Chat connection and Custom model construction.
///
/// The facade deliberately has no wire-family `auto`, static model catalog, or
/// endpoint-pinned constructor. Discovery authenticates one exact literal and
/// every configured model remains [`crate::model::IntegrationClass::Custom`].
///
/// Raw Chat-kernel and HTTP transport types are not part of this surface.
/// Strict endpoint pinning remains unavailable until it can be enforced and
/// terminally proved, and OpenRouter has no release-owned static model catalog.
#[cfg(feature = "openrouter")]
#[cfg(any(not(target_arch = "wasm32"), feature = "gateway-client"))]
pub mod openrouter;

/// Exact-origin xAI API-key execution and the separate SuperGrok subscription integration.
#[cfg(feature = "xai")]
#[cfg(any(not(target_arch = "wasm32"), feature = "gateway-client"))]
pub mod xai;
