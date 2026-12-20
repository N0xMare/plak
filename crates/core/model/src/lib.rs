//! Provider-neutral inference and canonical tool-schema contracts for Plakous.
//!
//! The crate owns the validated semantic model shared by protocol adapters,
//! the object-safe model boundary and structural model events.

#![deny(
    missing_docs,
    rustdoc::broken_intra_doc_links,
    rustdoc::private_intra_doc_links
)]
#![forbid(unsafe_code)]

// Declare the JSON fields once. Keep unchecked input local to Deserialize so
// callers cannot bypass the constructor or the recorded identity check.
macro_rules! validated_struct {
    (
        $(#[doc = $doc:expr])*
        $(#[allow($($lint:tt)*)])?
        #[derive($($derive:path),*)]
        $(#[serde($($rule:tt)*)])?
        pub struct $name:ident { $($(#[$attr:meta])* $vis:vis $field:ident: $ty:ty,)* }
        |$input:ident| $validate:block
    ) => {
        $(#[doc = $doc])*
        $(#[allow($($lint)*)])?
        #[derive($($derive),*)]
        pub struct $name { $($(#[$attr])* $vis $field: $ty,)* }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                #[derive(serde::Deserialize)]
                $(#[serde($($rule)*)])?
                struct Fields { $($(#[$attr])* $field: $ty,)* }
                let Fields { $($field,)* } = Fields::deserialize(deserializer)?;
                let $input = Self { $($field,)* };
                $validate
            }
        }
    };
}

mod configuration;
mod content;
mod context;
mod descriptor;
mod diagnostic;
mod digest;
mod event;
mod history;
mod hosted_retrieval;
mod identity;
mod model;
mod portable_schema_v2;
#[cfg(all(unix, feature = "private-fs"))]
#[doc(hidden)]
pub mod private_fs;
mod prompts;
#[doc(hidden)]
pub mod redaction;
mod request;
mod runtime;
#[cfg(target_arch = "wasm32")]
#[doc(hidden)]
pub use runtime::local as local_runtime;
mod semantic_json;
mod subscription_usage;

pub use configuration::*;
pub use content::*;
pub use context::*;
pub use descriptor::*;
pub use diagnostic::*;
pub use digest::*;
pub use event::*;
pub use history::*;
pub use hosted_retrieval::*;
pub use identity::*;
pub use model::*;
pub use portable_schema_v2::*;
pub use request::*;
pub use runtime::*;
pub use semantic_json::*;
pub use subscription_usage::*;

/// Provider-neutral classified request accounting.
#[doc(hidden)]
pub mod subscription_limit;

/// Poll-local authority acquisition for a turn's undispatched model round.
#[doc(hidden)]
pub mod authority_acquisition;
