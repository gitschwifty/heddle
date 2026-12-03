//! Repair interrupted tool batches without replaying effects or claiming success.

use crate::types::{AssistantMessage, Message, ToolCall, ToolMessage};

/// Keep only the text already streamed if the request is interrupted or its
/// consumer drops it. Tool fragments become history only after a clean finish.
pub(crate) struct PartialAssistant<'a> {
    messages: &'a mut Vec<Message>,
    pub text: String,
}

impl<'a> PartialAssistant<'a> {
    pub fn new(messages: &'a mut Vec<Message>) -> Self {
        Self {
            messages,
            text: String::new(),
        }
    }
    pub fn commit(&mut self) {
        if !self.text.is_empty() {
            self.messages.push(Message::Assistant(AssistantMessage {
                content: Some(std::mem::take(&mut self.text)),
                tool_calls: None,
            }));
        }
    }

    pub fn messages(&self) -> &[Message] {
        self.messages
    }
}

impl Drop for PartialAssistant<'_> {
    fn drop(&mut self) {
        self.commit();
    }
}

pub(crate) fn interrupted_tool_result(call: &ToolCall) -> ToolMessage {
    ToolMessage {
        tool_call_id: call.id.clone(),
        content: "Error: Tool execution was interrupted; outcome unknown. The tool was not automatically replayed. Verify any side effects before retrying.".into(),
    }
}

/// Supply missing results before the next non-tool message. Existing results
/// and call IDs are preserved; repeated recovery is a no-op.
pub fn recover_interrupted_tools(messages: &mut Vec<Message>) {
    let mut index = 0;
    while index < messages.len() {
        let calls = match &messages[index] {
            Message::Assistant(message) => message.tool_calls.as_deref().unwrap_or_default(),
            _ => {
                index += 1;
                continue;
            }
        };
        let mut end = index + 1;
        while matches!(messages.get(end), Some(Message::Tool(_))) {
            end += 1;
        }
        let missing: Vec<_> = calls
            .iter()
            .filter(|call| {
                !messages[index + 1..end].iter().any(|message| {
                matches!(message, Message::Tool(result) if result.tool_call_id == call.id)
            })
            })
            .map(|call| Message::Tool(interrupted_tool_result(call)))
            .collect();
        let count = missing.len();
        messages.splice(end..end, missing);
        index = end + count;
    }
}

/// Repair even when an event consumer drops a suspended agent stream.
pub(crate) struct HistoryRecovery<'a>(pub &'a mut Vec<Message>);

impl Drop for HistoryRecovery<'_> {
    fn drop(&mut self) {
        recover_interrupted_tools(self.0);
    }
}
