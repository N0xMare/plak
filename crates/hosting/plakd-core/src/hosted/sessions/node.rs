//! The product record's node identity and the copies it keeps of what the
//! node runs as and where (spec 02 §2.6): the node, the profile of a virtual
//! tree of one, and the display copy of its runner and workspace.
//!
//! Each is encoded and decoded only here, refuses anything this build did not
//! write, and is validated before every store write.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// The agent node a session is: its tree and its agent in that tree. Written
/// once, when the record is created, and never rewritten.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionNode {
    /// The tree the node belongs to.
    pub tree_id: String,
    /// The node's agent id in that tree.
    pub agent_id: String,
}

impl SessionNode {
    /// The root of a new tree named after `session_id`: the node every
    /// session that starts a tree of its own is. A genesis tree names its
    /// root agent after the tree, as the tree store's bootstrap does.
    #[must_use]
    pub fn genesis(session_id: &str) -> Self {
        Self {
            tree_id: session_id.to_owned(),
            agent_id: session_id.to_owned(),
        }
    }

    /// Admits a stored node.
    ///
    /// # Errors
    /// Refuses an id outside `[A-Za-z0-9_-]{1,128}`.
    pub fn parse(tree_id: &str, agent_id: &str) -> Result<Self, String> {
        let node = Self {
            tree_id: tree_id.to_owned(),
            agent_id: agent_id.to_owned(),
        };
        node.validate()?;
        Ok(node)
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        if !is_node_id(&self.tree_id) || !is_node_id(&self.agent_id) {
            return Err("session node is invalid".to_owned());
        }
        Ok(())
    }
}

fn is_node_id(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// A display copy of the runner a session's root runs on and its workspace
/// there, as the binding named them when the record was written. `None` on a
/// record is the host's own local runner at the record's `workspace_root`,
/// which is every session today. Never authority: the binding is.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RunnerDisplay {
    /// The runner's configured name.
    pub name: String,
    /// The runner's stable identity.
    pub runner_id: String,
    /// The workspace root the runner registered.
    pub workspace_root: PathBuf,
    /// The root's working directory, inside `workspace_root`.
    pub workspace_cwd: PathBuf,
}

impl RunnerDisplay {
    /// The stored encoding.
    ///
    /// # Errors
    /// Returns a message for a copy that does not validate.
    pub fn encode(&self) -> Result<String, String> {
        self.validate()?;
        serde_json::to_string(self).map_err(|_| "runner display is not serializable".to_owned())
    }

    /// Decodes [`Self::encode`]'s JSON.
    ///
    /// # Errors
    /// Returns a message for anything this build did not write.
    pub fn decode(text: &str) -> Result<Self, String> {
        let display: Self =
            serde_json::from_str(text).map_err(|_| "runner display is corrupt".to_owned())?;
        display.validate()?;
        Ok(display)
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        let visible = |value: &str, max: usize| {
            (1..=max).contains(&value.len())
                && !value
                    .chars()
                    .any(|character| character.is_whitespace() || character.is_control())
        };
        // Hosted paths name a Unix runner's checkout, not a path on the Wasm host.
        let rooted = if cfg!(target_arch = "wasm32") {
            self.workspace_root.has_root()
        } else {
            self.workspace_root.is_absolute()
        };
        if !visible(&self.name, 64)
            || !visible(&self.runner_id, 128)
            || !rooted
            || !self.workspace_cwd.starts_with(&self.workspace_root)
        {
            return Err("runner display is invalid".to_owned());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
