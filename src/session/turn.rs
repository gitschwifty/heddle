//! Commit the authoritative model history in append order, including repaired
//! tool results after a suspended stream has been dropped.

use std::path::{Path, PathBuf};

use anyhow::Result;

use super::jsonl::{
    append_context_marker, append_message, append_provider_call, append_provider_turn,
    append_routed_model_marker,
};
use crate::provider::observation::{safe_label, ProviderCall, ProviderCallStatus, ProviderTurn};
use crate::types::{Message, UserMessage};

pub(crate) struct TurnJournal {
    path: PathBuf,
    committed: usize,
    model: Option<String>,
    provider: Option<(&'static str, Option<String>)>,
    provider_turn: ProviderTurn,
    latest_call: Option<ProviderCall>,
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
            provider: None,
            provider_turn: ProviderTurn::default(),
            latest_call: None,
        })
    }

    pub fn observe_provider(&mut self, router: &'static str, model: &str) {
        self.provider = Some((router, safe_label(Some(model), true)));
        self.provider_turn.turn_id = uuid::Uuid::new_v4().to_string();
    }

    pub fn provider(&self) -> Option<(&'static str, Option<String>)> {
        self.provider.clone()
    }

    pub fn record_provider_call(&mut self, call: &mut ProviderCall) -> Result<()> {
        call.turn_id.clone_from(&self.provider_turn.turn_id);
        call.call_index = self.provider_turn.call_count + 1;
        append_provider_call(&self.path, call)?;
        self.provider_turn.call_count = call.call_index;
        self.provider_turn.provider_total_ms += call.total_duration_ms;
        self.latest_call = Some(call.clone());
        Ok(())
    }

    pub fn add_tool_phase(&mut self, elapsed_ms: u64) {
        self.provider_turn.tool_phase_ms += elapsed_ms;
    }

    pub fn record_provider_diagnostic(&self, call: &ProviderCall, detail: &str) -> Result<()> {
        let path = self.path.with_extension("provider-errors.jsonl");
        append_context_marker(
            &path,
            &serde_json::json!({
                "turn_id": call.turn_id,
                "call_index": call.call_index,
                "interruption": call.interruption,
                "http_status": call.http_status,
                "generation_id": call.generation_id,
                "diagnostic": crate::secret_io::redact(detail.to_owned()),
            }),
        )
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

    pub fn finish(mut self, messages: &mut Vec<Message>) -> Result<ProviderCallStatus> {
        if let Err(error) = self.flush(messages) {
            messages.truncate(self.committed);
            super::history::recover_interrupted_tools(messages);
            return Err(error);
        }
        let turn = if self.provider_turn.call_count > 0 {
            append_provider_turn(&self.path, &self.provider_turn)?;
            Some(self.provider_turn)
        } else {
            None
        };
        Ok(ProviderCallStatus {
            latest: self.latest_call,
            turn,
        })
    }
}
