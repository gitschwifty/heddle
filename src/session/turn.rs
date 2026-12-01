//! Commit the authoritative model history in append order, including repaired
//! tool results after a suspended stream has been dropped.

use std::path::{Path, PathBuf};

use anyhow::Result;

use super::jsonl::{append_message, append_routed_model_marker};
use crate::types::{Message, UserMessage};

pub(crate) struct TurnJournal {
    path: PathBuf,
    committed: usize,
    model: Option<String>,
}

impl TurnJournal {
    pub fn begin(path: &Path, messages: &mut Vec<Message>, content: String) -> Result<Self> {
        let user = Message::User(UserMessage { content });
        append_message(path, &user)?;
        messages.push(user);
        Ok(Self {
            path: path.to_owned(),
            committed: messages.len(),
            model: None,
        })
    }

    pub fn routed(&mut self, model: &str) {
        self.model = Some(model.to_owned());
    }

    pub fn flush(&mut self, messages: &[Message]) -> Result<()> {
        for message in &messages[self.committed..] {
            if matches!(message, Message::Assistant(_)) {
                if let Some(model) = self.model.as_deref() {
                    append_routed_model_marker(&self.path, model)?;
                    self.model = None;
                }
            }
            append_message(&self.path, message)?;
            self.committed += 1;
        }
        Ok(())
    }

    pub fn finish(mut self, messages: &mut Vec<Message>) -> Result<()> {
        if let Err(error) = self.flush(messages) {
            messages.truncate(self.committed);
            super::history::recover_interrupted_tools(messages);
            return Err(error);
        }
        Ok(())
    }
}
