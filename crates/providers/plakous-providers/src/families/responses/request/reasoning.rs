//! Responses-family `reasoning` object wire helpers.

/// Documented Responses-family `reasoning.effort` labels.
///
/// Token budgets are **not** mapped here; dialects fail closed on those before
/// calling this type. Dialects also fail closed when an exact model does not
/// admit a higher level.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReasoningEffortWire {
    /// Low effort.
    Low,
    /// Medium effort.
    Medium,
    /// High effort.
    High,
    /// Extra-high effort (`xhigh`).
    XHigh,
    /// Maximum effort (`max`).
    Max,
    /// Ultra effort (`ultra`).
    Ultra,
    /// Explicitly no reasoning (`none`).
    None,
}

impl ReasoningEffortWire {
    /// Returns the exact wire string for `reasoning.effort`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
            Self::Ultra => "ultra",
            Self::None => "none",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effort_labels_are_stable() {
        assert_eq!(ReasoningEffortWire::Low.as_str(), "low");
        assert_eq!(ReasoningEffortWire::Medium.as_str(), "medium");
        assert_eq!(ReasoningEffortWire::High.as_str(), "high");
        assert_eq!(ReasoningEffortWire::XHigh.as_str(), "xhigh");
        assert_eq!(ReasoningEffortWire::Max.as_str(), "max");
        assert_eq!(ReasoningEffortWire::Ultra.as_str(), "ultra");
        assert_eq!(ReasoningEffortWire::None.as_str(), "none");
    }
}
