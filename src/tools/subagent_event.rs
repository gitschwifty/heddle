//! Safe child invocation data shared by tool execution and frontend events.

#[derive(Debug, Clone)]
pub struct SubagentInvocation {
    pub id: String,
    pub tools: Vec<String>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct SubagentUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: Option<f64>,
    pub tool_calls: u64,
}

#[derive(Debug, Clone)]
pub enum SubagentLifecycleEvent {
    Started {
        child: SubagentInvocation,
    },
    Completed {
        child: SubagentInvocation,
        elapsed_ms: u64,
        usage: SubagentUsage,
    },
    Failed {
        child: SubagentInvocation,
        elapsed_ms: u64,
        usage: SubagentUsage,
    },
    Cancelled {
        child: SubagentInvocation,
        elapsed_ms: u64,
        usage: SubagentUsage,
    },
}
