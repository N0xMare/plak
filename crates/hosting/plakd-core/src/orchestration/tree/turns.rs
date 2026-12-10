//! A child attempt's turn ceiling: its template's `max_turns`, read from the
//! epoch the node binds under, never from current settings.

use super::ProductAgentTree;

impl ProductAgentTree {
    /// The template's per-attempt turn ceiling (`max_turns`), from the
    /// node's own epoch. `None` for the root, an unknown node, or a
    /// template without a ceiling.
    #[must_use]
    pub fn attempt_turn_ceiling(&self, agent_id: &str) -> Option<u32> {
        let template = self.nodes.get(agent_id)?.template.as_ref()?;
        self.epoch_of(agent_id)?.binding(template)?.max_turns
    }

    /// Whether the node's current attempt has spent that ceiling.
    #[must_use]
    pub fn attempt_turns_spent(&self, agent_id: &str) -> bool {
        let Some(ceiling) = self.attempt_turn_ceiling(agent_id) else {
            return false;
        };
        self.current_attempt(agent_id)
            .is_some_and(|attempt| attempt.usage.turns >= ceiling)
    }
}

#[cfg(test)]
mod tests;
