//! Closed selections an operator makes about how a session is bound: how the
//! model may compose tools, and which `OpenRouter` wire carries it.

use serde::{Deserialize, Serialize};

/// How the model may compose the product's tools.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "kebab-case")]
pub enum CompositionSelection {
    /// Ordinary directly exposed product tools.
    Direct,
    /// The versioned Plakous-recommended tool presentation for the bound
    /// provider/model, resolved once at attach and pinned for the session.
    #[default]
    #[serde(rename = "plakous-default")]
    FollowCatalog,
    /// JavaScript Code Mode on djs: `exec` and `wait` only.
    CodeModeJs,
    /// Python Code Mode on micro-monty: `exec` and `wait` only.
    CodeModePy,
}

impl CompositionSelection {
    /// Every selection, in settings-menu order.
    pub const ALL: [Self; 4] = [
        Self::Direct,
        Self::FollowCatalog,
        Self::CodeModeJs,
        Self::CodeModePy,
    ];

    /// Stable configuration label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::FollowCatalog => "plakous-default",
            Self::CodeModeJs => "code-mode-js",
            Self::CodeModePy => "code-mode-py",
        }
    }

    /// Parses a canonical label.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|candidate| candidate.as_str() == value)
    }
}

/// `OpenRouter` wire selected by the operator. `Auto` is resolved once by the
/// host; it is not a fallback list.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ProtocolSelection {
    /// Product default, resolved once to Chat.
    #[default]
    Auto,
    /// Chat Completions.
    Chat,
    /// Responses.
    Responses,
    /// Messages.
    Messages,
}

impl ProtocolSelection {
    /// Every selection, in picker order.
    pub const ALL: [Self; 4] = [Self::Auto, Self::Chat, Self::Responses, Self::Messages];

    /// Stable product label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Chat => "chat",
            Self::Responses => "responses",
            Self::Messages => "messages",
        }
    }

    /// Parses a canonical label.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|candidate| candidate.as_str() == value)
    }
}

#[cfg(test)]
mod tests {
    use super::CompositionSelection;

    /// Settings spell only the current tokens; the retired PTC and SDK
    /// tokens are refused by name in either case.
    #[test]
    fn composition_reads_only_current_tokens() -> serde_json::Result<()> {
        for expected in CompositionSelection::ALL {
            let quoted = format!("\"{}\"", expected.as_str());
            let read: CompositionSelection = serde_json::from_str(&quoted)?;
            assert_eq!(read, expected);
            assert_eq!(
                CompositionSelection::parse(expected.as_str()),
                Some(expected)
            );
            assert_eq!(serde_json::to_string(&read)?, quoted);
        }
        for refused in [
            "native-ptc",
            "native_ptc",
            "js-ptc",
            "js_ptc",
            "py-ptc",
            "py_ptc",
            "py-sdk",
            "py_sdk",
            "follow-catalog",
            "code_mode_js",
        ] {
            let read = serde_json::from_str::<CompositionSelection>(&format!("\"{refused}\""));
            let error = read.err().map_or_default(|error| error.to_string());
            assert!(
                error.contains(&format!("unknown variant `{refused}`")),
                "{refused}: {error}"
            );
            assert_eq!(CompositionSelection::parse(refused), None, "{refused}");
        }
        Ok(())
    }
}
