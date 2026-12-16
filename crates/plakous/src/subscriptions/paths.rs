//! Fixed, provider-neutral subscription layout identity.

use super::{NativeProvider, NativeSubscriptionError, fmt};
use std::path::{Component, Path, PathBuf};

/// The application directory the library uses when its embedder names none.
const DEFAULT_APPLICATION: &str = "plakous";

/// Fixed application-owned storage derived from one explicit XDG state root:
/// `<state root>/<application>/subscriptions`.
///
/// No environment, home directory, external login store, or provider CLI path
/// is consulted by this type.
#[derive(Clone)]
pub struct SubscriptionPaths {
    pub(super) state_root: PathBuf,
    pub(super) application: String,
    #[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
    pub(super) named: Option<NamedSlot>,
}

#[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
#[derive(Clone)]
pub(super) struct NamedSlot {
    pub(super) provider: NativeProvider,
    pub(super) vertical: &'static str,
    pub(super) name: String,
}

impl SubscriptionPaths {
    /// Binds the library's own layout, `plakous/subscriptions`, to one
    /// explicit absolute XDG state root.
    ///
    /// # Errors
    ///
    /// Rejects relative, empty, parent-traversing, or root-only paths.
    pub fn from_xdg_state_home(
        state_root: impl Into<PathBuf>,
    ) -> Result<Self, NativeSubscriptionError> {
        Self::for_application(state_root, DEFAULT_APPLICATION)
    }

    /// Binds the layout of the embedding application, `<application>/subscriptions`,
    /// to one explicit absolute XDG state root. Two applications on one state
    /// root never share a login.
    ///
    /// # Errors
    ///
    /// Rejects relative, empty, parent-traversing, or root-only paths, and an
    /// application name that is not 1 to 32 bytes of a lowercase ASCII letter
    /// followed by lowercase ASCII letters, digits or hyphens.
    pub fn for_application(
        state_root: impl Into<PathBuf>,
        application: &str,
    ) -> Result<Self, NativeSubscriptionError> {
        let state_root = state_root.into();
        validate_state_root(&state_root)?;
        let bytes = application.as_bytes();
        if bytes.len() > 32
            || !bytes.first().is_some_and(u8::is_ascii_lowercase)
            || !bytes
                .iter()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
        {
            return Err(NativeSubscriptionError::UnsafeStorage);
        }
        Ok(Self {
            state_root,
            application: application.to_owned(),
            #[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
            named: None,
        })
    }

    /// The application's subscription store: `<state root>/<application>/subscriptions`.
    #[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
    pub(super) fn subscriptions_root(&self) -> PathBuf {
        self.state_root
            .join(&self.application)
            .join("subscriptions")
    }

    /// Selects one validated local name within an exact subscription vertical.
    /// This is offline and does not create or inspect the slot.
    ///
    /// # Errors
    /// Rejects an invalid or reserved name and an unknown vertical.
    pub fn for_named_account(
        &self,
        provider: NativeProvider,
        name: &str,
    ) -> Result<Self, NativeSubscriptionError> {
        if name.is_empty()
            || name.len() > 32
            || name == "default"
            || !name.as_bytes()[0].is_ascii_lowercase()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        {
            return Err(NativeSubscriptionError::AuthenticationBinding);
        }
        #[cfg(not(any(feature = "codex", feature = "grok", feature = "claude")))]
        let _ = provider;
        Ok(Self {
            state_root: self.state_root.clone(),
            application: self.application.clone(),
            #[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
            named: Some(NamedSlot {
                provider,
                vertical: match provider {
                    NativeProvider::Codex => "codex",
                    NativeProvider::Xai => "grok",
                    NativeProvider::Claude => "claude",
                },
                name: name.to_owned(),
            }),
        })
    }
}

impl fmt::Debug for SubscriptionPaths {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SubscriptionPaths(<redacted explicit state root>)")
    }
}
pub(super) fn validate_state_root(path: &Path) -> Result<(), NativeSubscriptionError> {
    if !path.is_absolute() || path.parent().is_none() || path == Path::new("/") {
        return Err(NativeSubscriptionError::UnsafeStorage);
    }
    for component in path.components() {
        if matches!(component, Component::CurDir | Component::ParentDir) {
            return Err(NativeSubscriptionError::UnsafeStorage);
        }
    }
    Ok(())
}
