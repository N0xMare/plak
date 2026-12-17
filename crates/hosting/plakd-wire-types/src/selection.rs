//! Closed selections an operator makes about how a session is bound: how the
//! model may compose tools, and which `OpenRouter` wire carries it.

use serde::{Deserialize, Serialize};

/// How the model may compose the product's tools.
///
/// Settings written before the two Code Mode runtimes still load: the retired
/// `native-ptc` and `js-ptc` tokens read as [`Self::CodeModeJs`], `py-ptc` and
/// `py-sdk` as [`Self::CodeModePy`], in either kebab or snake case. Writes use
/// the current token only.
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
    #[serde(
        alias = "native-ptc",
        alias = "native_ptc",
        alias = "js-ptc",
        alias = "js_ptc"
    )]
    CodeModeJs,
    /// Python Code Mode on micro-monty: `exec` and `wait` only.
    #[serde(alias = "py-ptc", alias = "py_ptc", alias = "py-sdk", alias = "py_sdk")]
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

    /// Parses a label: a current one, or a retired one it replaced.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|candidate| candidate.as_str() == value)
            .or_else(|| Self::legacy(value))
    }

    /// The selection a retired label now reads as.
    #[must_use]
    pub fn legacy(value: &str) -> Option<Self> {
        match value {
            "native-ptc" | "native_ptc" | "js-ptc" | "js_ptc" => Some(Self::CodeModeJs),
            "py-ptc" | "py_ptc" | "py-sdk" | "py_sdk" => Some(Self::CodeModePy),
            _ => None,
        }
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

    /// Prod settings templates spell the retired tokens; they load as the
    /// runtime that replaced them and write back as the current token.
    #[test]
    fn retired_composition_tokens_load_as_their_code_mode_runtime() {
        for (token, expected) in [
            ("native_ptc", CompositionSelection::CodeModeJs),
            ("native-ptc", CompositionSelection::CodeModeJs),
            ("js_ptc", CompositionSelection::CodeModeJs),
            ("js-ptc", CompositionSelection::CodeModeJs),
            ("py_ptc", CompositionSelection::CodeModePy),
            ("py-ptc", CompositionSelection::CodeModePy),
            ("py-sdk", CompositionSelection::CodeModePy),
            ("code-mode-js", CompositionSelection::CodeModeJs),
            ("code-mode-py", CompositionSelection::CodeModePy),
            ("direct", CompositionSelection::Direct),
            ("plakous-default", CompositionSelection::FollowCatalog),
        ] {
            let quoted = format!("\"{token}\"");
            let read: CompositionSelection =
                serde_json::from_str(&quoted).unwrap_or_else(|error| panic!("{token}: {error}"));
            assert_eq!(read, expected, "{token}");
            assert_eq!(
                CompositionSelection::parse(token),
                Some(expected),
                "{token}"
            );
            assert_eq!(
                serde_json::to_string(&read).ok(),
                Some(format!("\"{}\"", expected.as_str()))
            );
        }
        for refused in ["\"follow-catalog\"", "\"code_mode_js\"", "\"ptc\""] {
            assert!(serde_json::from_str::<CompositionSelection>(refused).is_err());
        }
    }
}
