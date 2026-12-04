//! Detect changes to the session's static provider prompt inputs.

use parking_lot::Mutex;
use sha2::{Digest, Sha256};

use crate::{tools::registry::PreparedTools, types::Message};
use std::sync::Arc;

#[derive(Default)]
pub struct PromptPrefixTracker {
    state: Mutex<PrefixState>,
}

#[derive(Default)]
struct PrefixState {
    system: Vec<Message>,
    system_hash: Option<[u8; 32]>,
    tools: Option<Arc<PreparedTools>>,
    changes: u64,
}

impl PromptPrefixTracker {
    /// Number of prefix transitions since the first request in this process.
    pub fn changes(&self) -> u64 {
        self.state.lock().changes
    }

    pub(crate) fn observe(
        &self,
        messages: &[Message],
        tools: &Arc<PreparedTools>,
    ) -> serde_json::Result<()> {
        let system_count = messages
            .iter()
            .take_while(|m| matches!(m, Message::System(_)))
            .count();
        let system = &messages[..system_count];
        let mut state = self.state.lock();
        let tools_changed = match &state.tools {
            Some(previous) if !Arc::ptr_eq(previous, tools) => {
                previous.json()?.get() != tools.json()?.get()
            }
            _ => false,
        };
        // Callers can replace or edit a leading message in place. An owned
        // snapshot detects both without serializing or hashing growing history.
        let mut system_changed = false;
        if state.system_hash.is_none() || state.system.as_slice() != system {
            let mut hash = Sha256::new();
            serde_json::to_writer(&mut hash, system)?;
            let digest = hash.finalize().into();
            system_changed = state
                .system_hash
                .replace(digest)
                .is_some_and(|old| old != digest);
            state.system = system.to_vec();
        }
        state.tools = Some(tools.clone());
        if tools_changed || system_changed {
            state.changes += 1;
            tracing::warn!(
                changes = state.changes,
                "static prompt prefix changed within the session"
            );
        }
        Ok(())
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
        let tools = registry.prepared_definitions();
        let mut messages = vec![Message::System(SystemMessage {
            content: "original instructions".into(),
        })];
        tracker.observe(&messages, &tools).unwrap();
        messages.push(Message::User(UserMessage {
            content: "first turn".into(),
        }));
        messages.push(Message::System(SystemMessage {
            content: "late context".into(),
        }));
        tracker.observe(&messages, &tools).unwrap();
        assert_eq!(tracker.changes(), 0);

        let mut filtered = tools.as_slice().to_vec();
        filtered[0].function.description.push_str(" Changed.");
        let tools = Arc::new(PreparedTools::new(filtered));
        tracker.observe(&messages, &tools).unwrap();
        tracker.observe(&messages, &tools).unwrap();
        let equivalent = Arc::new(PreparedTools::new(tools.as_slice().to_vec()));
        tracker.observe(&messages, &equivalent).unwrap();
        assert_eq!(tracker.changes(), 1);

        messages[0] = Message::System(SystemMessage {
            content: "updated instructions".into(),
        });
        tracker.observe(&messages, &tools).unwrap();
        tracker
            .observe(&messages, &Arc::new(PreparedTools::new(vec![])))
            .unwrap();
        assert_eq!(tracker.changes(), 3);
    }
}

#[cfg(test)]
mod role_tests {
    use super::*;
    use crate::tools::{create_read_tool, create_write_tool, ToolRegistry};
    use crate::types::SystemMessage;

    #[test]
    fn switching_roles_invalidates_the_effective_prefix_and_restores_the_original() {
        let mut registry = ToolRegistry::new();
        registry.register(create_read_tool()).unwrap();
        registry.register(create_write_tool()).unwrap();
        let reader = registry
            .subset(&["read_file".to_owned()])
            .prepared_definitions();
        let editor = registry.prepared_definitions();
        let tracker = PromptPrefixTracker::default();
        let instructions = |role: &str| {
            vec![Message::System(SystemMessage {
                content: role.into(),
            })]
        };
        for (role, tools, transitions) in [
            ("reviewer", &reader, 0),
            ("reviewer", &editor, 1),
            ("editor", &editor, 2),
            ("reviewer", &reader, 3),
            ("reviewer", &reader, 3),
        ] {
            tracker.observe(&instructions(role), tools).unwrap();
            assert_eq!(tracker.changes(), transitions);
        }
    }
}
