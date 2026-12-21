//! One resolved tool namespace.
//!
//! A request shows the model one namespace: the provider-visible tools. Pack
//! presentations and orchestration tools all declare themselves here as
//! [`NamespacePresentation`]s: the name and slots (canonical capabilities)
//! they cover. Compiling a surface ([`crate::compile_over`]) rejects duplicate
//! names with a [`NamespaceClash`] naming both providers.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use plakous_model::ToolName;

use crate::{ToolRuntimeError, ToolRuntimeErrorKind};

/// Who declared a presentation; a clash names both.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PresentationProvider {
    /// A tool pack, by its pack id (coding packs and the orchestration pack).
    Pack(&'static str),
}

impl fmt::Display for PresentationProvider {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pack(id) => write!(formatter, "pack `{id}`"),
        }
    }
}

/// One declared presentation: its name and the slots it covers.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NamespacePresentation {
    provider: PresentationProvider,
    name: ToolName,
    slots: BTreeSet<ToolName>,
}

impl NamespacePresentation {
    /// Declares one presentation of `slots` (canonical capabilities) under `name`.
    #[must_use]
    pub fn new(
        provider: PresentationProvider,
        name: ToolName,
        slots: impl IntoIterator<Item = ToolName>,
    ) -> Self {
        Self {
            provider,
            name,
            slots: slots.into_iter().collect(),
        }
    }

    /// Returns the declaring provider.
    #[must_use]
    pub const fn provider(&self) -> PresentationProvider {
        self.provider
    }

    /// Returns the declared name.
    #[must_use]
    pub const fn name(&self) -> &ToolName {
        &self.name
    }
}

/// Why two presentations could not share a namespace.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NamespaceClashReason {
    /// Different capabilities use the same name.
    NoAlternate,
    /// The presentations cover a common slot: one capability presented twice.
    SameSlot,
}

/// Construction failed: one namespace holds two presentations under one name.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NamespaceClash {
    name: ToolName,
    first: PresentationProvider,
    second: PresentationProvider,
    reason: NamespaceClashReason,
}

impl NamespaceClash {
    /// Returns the contested name.
    #[must_use]
    pub const fn name(&self) -> &ToolName {
        &self.name
    }

    /// Returns the provider declared first.
    #[must_use]
    pub const fn first(&self) -> PresentationProvider {
        self.first
    }

    /// Returns the provider declared second.
    #[must_use]
    pub const fn second(&self) -> PresentationProvider {
        self.second
    }

    /// Returns why the clash could not be resolved.
    #[must_use]
    pub const fn reason(&self) -> NamespaceClashReason {
        self.reason
    }
}

impl fmt::Display for NamespaceClash {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let reason = match self.reason {
            NamespaceClashReason::NoAlternate => "they present different capabilities",
            NamespaceClashReason::SameSlot => "they present the same capability twice",
        };
        write!(
            formatter,
            "tool name `{}` is presented by {} and {} in one namespace; {reason}",
            self.name, self.first, self.second
        )
    }
}

impl std::error::Error for NamespaceClash {}

impl From<NamespaceClash> for ToolRuntimeError {
    fn from(clash: NamespaceClash) -> Self {
        Self::new(ToolRuntimeErrorKind::Registration, clash.to_string()).with_namespace_clash(clash)
    }
}

/// Returns the unique presentation names in declaration order.
///
/// # Errors
///
/// Returns the first [`NamespaceClash`] in declaration order.
pub fn resolve_namespace(
    presentations: &[NamespacePresentation],
) -> Result<Vec<ToolName>, NamespaceClash> {
    let mut taken = BTreeMap::new();
    for presentation in presentations {
        if let Some(holder) = taken.insert(&presentation.name, presentation) {
            return Err(NamespaceClash {
                name: presentation.name.clone(),
                first: holder.provider,
                second: presentation.provider,
                reason: if holder.slots.is_disjoint(&presentation.slots) {
                    NamespaceClashReason::NoAlternate
                } else {
                    NamespaceClashReason::SameSlot
                },
            });
        }
    }
    Ok(presentations.iter().map(|p| p.name.clone()).collect())
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "unit tests may assert with expect")]
mod tests;
