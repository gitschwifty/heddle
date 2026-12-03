//! Agent event types yielded by the streaming + non-streaming loops.

use crate::provider::observation::ProviderCall;
use crate::provider::types::ProviderTelemetry;
use crate::tools::mutation::FileMutation;
use crate::tools::subagent_event::{SubagentInvocation, SubagentLifecycleEvent, SubagentUsage};
use crate::types::{AssistantMessage, ToolCall, Usage};

/// Monotonic timing for one provider call. The call may be one iteration of a
/// tool-use loop, so this is intentionally separate from whole-turn latency.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ProviderCallTiming {
    pub time_to_first_chunk_ms: Option<u64>,
    pub time_to_first_output_ms: Option<u64>,
    pub total_duration_ms: u64,
}

#[derive(Debug, Clone)]
pub enum AgentEvent {
    SubagentStarted {
        child: SubagentInvocation,
    },
    SubagentCompleted {
        child: SubagentInvocation,
        elapsed_ms: u64,
        usage: SubagentUsage,
    },
    SubagentFailed {
        child: SubagentInvocation,
        elapsed_ms: u64,
        usage: SubagentUsage,
    },
    SubagentCancelled {
        child: SubagentInvocation,
        elapsed_ms: u64,
        usage: SubagentUsage,
    },
    AssistantMessage {
        message: AssistantMessage,
        finish_reason: Option<String>,
    },
    ContentDelta {
        text: String,
    },
    ToolStart {
        name: String,
        call: ToolCall,
    },
    /// The number of calls in the current concurrent wave. `None` closes it.
    ToolWaveChanged {
        total: Option<usize>,
    },
    ToolEnd {
        name: String,
        result: String,
        call: ToolCall,
    },
    FileMutated {
        call_id: String,
        change: FileMutation,
    },
    Usage {
        usage: Usage,
        generation_id: Option<String>,
        timing: ProviderCallTiming,
    },
    ProviderCallObserved {
        call: Box<ProviderCall>,
    },
    RoutedModel {
        model: String,
    },
    /// An upstream provider observed in the response. Absence deliberately
    /// remains unknown; callers must not infer this from the routed model.
    UpstreamProvider {
        provider: String,
    },
    LoopDetected {
        count: u32,
    },
    Error {
        message: String,
    },
    ProviderError {
        message: String,
        telemetry: ProviderTelemetry,
        debug_detail: Option<String>,
    },
    PermissionRequest {
        name: String,
        call: ToolCall,
        reason: Option<String>,
    },
    PermissionDenied {
        name: String,
        call: ToolCall,
        reason: String,
    },
    PlanComplete {
        plan: String,
    },
    ContextPrune {
        messages_pruned: u64,
        tokens_before: u64,
        tokens_after: u64,
    },
    ContextCompact,
    ContextHandoff,
}

impl From<crate::failure::TurnFailure> for AgentEvent {
    fn from(failure: crate::failure::TurnFailure) -> Self {
        match failure {
            crate::failure::TurnFailure::Upstream(failure) => Self::ProviderError {
                message: failure.message,
                telemetry: failure.telemetry,
                debug_detail: failure.debug_detail,
            },
            failure => Self::Error {
                message: failure.to_string(),
            },
        }
    }
}

impl From<SubagentLifecycleEvent> for AgentEvent {
    fn from(event: SubagentLifecycleEvent) -> Self {
        match event {
            SubagentLifecycleEvent::Started { child } => Self::SubagentStarted { child },
            SubagentLifecycleEvent::Completed {
                child,
                elapsed_ms,
                usage,
            } => Self::SubagentCompleted {
                child,
                elapsed_ms,
                usage,
            },
            SubagentLifecycleEvent::Failed {
                child,
                elapsed_ms,
                usage,
            } => Self::SubagentFailed {
                child,
                elapsed_ms,
                usage,
            },
            SubagentLifecycleEvent::Cancelled {
                child,
                elapsed_ms,
                usage,
            } => Self::SubagentCancelled {
                child,
                elapsed_ms,
                usage,
            },
        }
    }
}

impl AgentEvent {
    pub(crate) fn is_subagent_lifecycle(&self) -> bool {
        matches!(
            self,
            Self::SubagentStarted { .. }
                | Self::SubagentCompleted { .. }
                | Self::SubagentFailed { .. }
                | Self::SubagentCancelled { .. }
        )
    }
}
