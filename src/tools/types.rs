//! Tool trait. Each tool is named, JSON-described, and async-executable.

use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::permissions::checker::PermissionChecker;
use crate::session::artifacts::ArtifactStore;

use super::mutation::FileMutation;
use super::subagent_event::SubagentLifecycleEvent;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolConcurrency {
    ReadOnly,
    Mutating,
    Subagent,
}

#[derive(Clone, Default)]
pub struct ExecOptions {
    pub signal: Option<CancellationToken>,
    pub request_overrides: Option<Value>,
    pub plan_mode: bool,
    pub delegation_depth: u32,
    pub permission_checker: Option<Arc<Mutex<PermissionChecker>>>,
    pub interactive_permission_floor: bool,
    /// Present when the parent phase narrowed the tool inventory.
    pub phase_tools: Option<Vec<String>>,
    pub subagent_events: Option<tokio::sync::mpsc::UnboundedSender<SubagentLifecycleEvent>>,
    pub file_mutations: Option<tokio::sync::mpsc::UnboundedSender<FileMutation>>,
    pub tool_artifacts: Option<ArtifactStore>,
}

#[async_trait]
pub trait HeddleTool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    /// JSON Schema describing tool parameters (passed straight through to the
    /// OpenAI/OpenRouter tools API).
    fn parameters(&self) -> Value;

    fn concurrency_class(&self) -> ToolConcurrency {
        ToolConcurrency::Mutating
    }

    fn can_run_concurrently(&self, _params: &Value) -> bool {
        self.concurrency_class() == ToolConcurrency::ReadOnly
    }

    /// Execute the tool. Return a textual result (success or `Error: ...`).
    ///
    /// The TS port returns errors-as-strings rather than throwing so the agent
    /// loop can feed them back to the LLM; we keep that contract.
    async fn execute(&self, params: Value, options: ExecOptions) -> String;
}
