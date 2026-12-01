//! Delegation tool and its child-turn execution port.

use super::types::{ExecOptions, HeddleTool};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::Arc;

#[async_trait]
pub trait ChildTurnExecutor: Send + Sync {
    async fn run(&self, prompt: String, tools: Option<Vec<String>>, options: ExecOptions)
        -> String;
}

pub struct SubagentTool {
    executor: Arc<dyn ChildTurnExecutor>,
}

impl SubagentTool {
    pub fn with_executor(executor: Arc<dyn ChildTurnExecutor>) -> Arc<Self> {
        Arc::new(Self { executor })
    }
}

#[async_trait]
impl HeddleTool for SubagentTool {
    fn name(&self) -> &str {
        "subagent"
    }
    fn description(&self) -> &str {
        "Spawn a child agent with isolated context to perform a subtask. Returns the agent's final response."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "prompt": { "type": "string", "description": "The task for the subagent" },
                "tools":  { "type": "array", "items": { "type": "string" }, "description": "Filter to only these tools from the registry" }
            },
            "required": ["prompt"]
        })
    }

    async fn execute(&self, params: Value, exec_options: ExecOptions) -> String {
        let prompt = match params.get("prompt").and_then(Value::as_str) {
            Some(p) => p.to_string(),
            None => return "Error: missing prompt".to_string(),
        };
        let tool_filter: Option<Vec<String>> =
            params.get("tools").and_then(Value::as_array).map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            });

        self.executor.run(prompt, tool_filter, exec_options).await
    }
}
