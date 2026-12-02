//! Delegation tool and its child-turn execution port.

use super::types::{ExecOptions, HeddleTool, ToolConcurrency};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Deserialize)]
pub struct ChildRequest {
    pub prompt: String,
    pub tools: Option<Vec<String>>,
    #[serde(default)]
    pub read_only: bool,
    pub reasoning_effort: Option<String>,
    pub plan_mode: Option<bool>,
    pub max_cost_usd: Option<f64>,
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    structured: bool,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ChildStatus {
    Completed,
    MaxIterations,
    Failed,
    Cancelled,
}

#[derive(Default, Serialize)]
pub(crate) struct ChildUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: Option<f64>,
    pub tool_calls: u64,
}

#[derive(Serialize)]
pub struct ChildHandoff {
    pub(crate) status: ChildStatus,
    pub(crate) summary: Option<String>,
    pub(crate) evidence_paths: Vec<PathBuf>,
    pub(crate) error: Option<String>,
    pub(crate) usage_summary: ChildUsage,
}

impl ChildHandoff {
    pub(crate) fn failed(error: impl Into<String>) -> Self {
        Self {
            status: ChildStatus::Failed,
            summary: None,
            evidence_paths: Vec::new(),
            error: Some(error.into()),
            usage_summary: ChildUsage::default(),
        }
    }
}

#[async_trait]
pub trait ChildTurnExecutor: Send + Sync {
    async fn run(&self, request: ChildRequest, options: ExecOptions) -> ChildHandoff;
    fn all_read_only(&self, names: &[String]) -> bool;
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
        "Spawn a child agent with isolated context. Returns its final response or, with structured=true, a JSON handoff."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "prompt": { "type": "string", "description": "The task for the subagent" },
                "tools": { "type": "array", "items": { "type": "string" }, "description": "Filter to only these tools from the registry" },
                "read_only": { "type": "boolean", "description": "Restrict the child to read-only tools" },
                "reasoning_effort": { "type": "string", "description": "Override inherited reasoning effort" },
                "plan_mode": { "type": "boolean", "description": "Restrict the child to planning; cannot disable the parent plan mode" },
                "max_cost_usd": { "type": "number", "exclusiveMinimum": 0, "description": "Stop at the reported-cost threshold before starting more work" },
                "timeout_secs": { "type": "integer", "minimum": 1, "description": "Maximum child execution time in seconds" },
                "structured": { "type": "boolean", "description": "Return the handoff as JSON instead of prose" }
            },
            "required": ["prompt"]
        })
    }

    fn concurrency_class(&self) -> ToolConcurrency {
        ToolConcurrency::Subagent
    }

    fn can_run_concurrently(&self, params: &Value) -> bool {
        serde_json::from_value::<ChildRequest>(params.clone()).is_ok_and(|request| {
            request.read_only
                || request
                    .tools
                    .as_ref()
                    .is_some_and(|names| self.executor.all_read_only(names))
        })
    }

    async fn execute(&self, params: Value, exec_options: ExecOptions) -> String {
        let request: ChildRequest = match serde_json::from_value(params) {
            Ok(request) => request,
            Err(error) => return format!("Error: invalid subagent arguments: {error}"),
        };
        let structured = request.structured;
        let handoff = self.executor.run(request, exec_options).await;
        if structured {
            return serde_json::to_string(&handoff).unwrap_or_else(|error| {
                format!("Error: could not encode subagent handoff: {error}")
            });
        }
        match (handoff.summary, handoff.error) {
            (_, Some(error)) => format!("Error: Subagent failed — {error}"),
            (Some(summary), None) => summary,
            _ => "Error: Subagent produced no response".into(),
        }
    }
}
