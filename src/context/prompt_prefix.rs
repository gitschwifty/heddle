//! Detect changes to the session's static provider prompt inputs.

use parking_lot::Mutex;
use sha2::{Digest, Sha256};

use crate::types::{Message, ToolDefinition};

#[derive(Default)]
pub struct PromptPrefixTracker {
    state: Mutex<PrefixState>,
}

#[derive(Default)]
struct PrefixState {
    previous: Option<[u8; 32]>,
    changes: u64,
}

impl PromptPrefixTracker {
    /// Number of prefix transitions since the first request in this process.
    pub fn changes(&self) -> u64 {
        self.state.lock().changes
    }

    pub(crate) fn observe(&self, messages: &[Message], tools: &[ToolDefinition]) {
        let system_count = messages
            .iter()
            .take_while(|message| matches!(message, Message::System(_)))
            .count();
        // Breakpoint placement belongs to the provider. These are the static
        // inputs on our side of that boundary, independent of growing history.
        let digest = match serde_json::to_vec(&(tools, &messages[..system_count])) {
            Ok(prefix) => Sha256::digest(prefix).into(),
            Err(error) => {
                tracing::warn!(%error, "could not fingerprint the static prompt prefix");
                return;
            }
        };
        let mut state = self.state.lock();
        if state
            .previous
            .replace(digest)
            .is_some_and(|old| old != digest)
        {
            state.changes += 1;
            let changes = state.changes;
            drop(state);
            tracing::warn!(changes, "static prompt prefix changed within the session");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{create_read_tool, ToolRegistry};
    use crate::types::{SystemMessage, UserMessage};

    #[test]
    fn detects_leading_system_and_effective_tool_changes_only_once_per_transition() {
        let tracker = PromptPrefixTracker::default();
        let mut registry = ToolRegistry::new();
        registry.register(create_read_tool()).unwrap();
        let mut tools = registry.definitions();
        let mut messages = vec![Message::System(SystemMessage {
            content: "original instructions".into(),
        })];
        tracker.observe(&messages, &tools);
        messages.push(Message::User(UserMessage {
            content: "first turn".into(),
        }));
        messages.push(Message::System(SystemMessage {
            content: "late context".into(),
        }));
        tracker.observe(&messages, &tools);
        assert_eq!(tracker.changes(), 0);

        tools[0].function.description.push_str(" Changed.");
        tracker.observe(&messages, &tools);
        tracker.observe(&messages, &tools);
        assert_eq!(tracker.changes(), 1);

        messages[0] = Message::System(SystemMessage {
            content: "updated instructions".into(),
        });
        tracker.observe(&messages, &tools);
        tracker.observe(&messages, &[]);
        assert_eq!(tracker.changes(), 3);
    }
}
