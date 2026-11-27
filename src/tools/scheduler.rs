//! Bounded execution for independent, read-only tool calls.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use futures::{stream, StreamExt};
use tokio_util::sync::CancellationToken;

use super::registry::ToolRegistry;
use crate::types::ToolCall;

const READ_ONLY_TOOLS: &[&str] = &["read_file", "glob", "grep", "web_fetch"];

/// A tool is eligible only when the call is known not to mutate shared state.
/// Subagents are eligible when they explicitly declare a read-only tool set.
pub fn is_parallel_safe(call: &ToolCall) -> bool {
    if READ_ONLY_TOOLS.contains(&call.function.name.as_str()) {
        return true;
    }
    if call.function.name != "subagent" {
        return false;
    }
    let Ok(args) = serde_json::from_str::<serde_json::Value>(&call.function.arguments) else {
        return false;
    };
    args.get("tools")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|tools| {
            !tools.is_empty()
                && tools.iter().all(|tool| {
                    tool.as_str()
                        .is_some_and(|name| READ_ONLY_TOOLS.contains(&name))
                })
        })
}

/// Execute eligible calls with a small, explicit cap. Results are returned by
/// call ID, so callers can append tool messages in provider call order even if
/// the underlying work completes out of order.
pub async fn execute_bounded(
    registry: &ToolRegistry,
    calls: &[ToolCall],
    cap: usize,
    signal: Option<CancellationToken>,
    observed_peak: &Arc<AtomicUsize>,
) -> HashMap<String, String> {
    let cap = cap.max(1);
    let registry = registry.clone();
    let observed_peak = observed_peak.clone();
    let eligible_calls: Vec<ToolCall> = calls
        .iter()
        .cloned()
        .filter_map(|call| is_parallel_safe(&call).then_some(call))
        .collect();
    let results = stream::iter(eligible_calls.into_iter().map(|call| {
        let registry = registry.clone();
        let signal = signal.clone();
        let observed_peak = observed_peak.clone();
        async move {
            let active = ACTIVE_GUARD.fetch_add(1, Ordering::SeqCst) + 1;
            observed_peak.fetch_max(active, Ordering::SeqCst);
            let result = registry
                .execute(
                    &call.function.name,
                    &call.function.arguments,
                    super::types::ExecOptions { signal },
                )
                .await;
            ACTIVE_GUARD.fetch_sub(1, Ordering::SeqCst);
            (call.id, result)
        }
    }))
    .buffer_unordered(cap)
    .collect::<Vec<_>>()
    .await;
    results.into_iter().collect()
}

// Each scheduler invocation is awaited to completion, so this counter is only
// used to make peak accounting robust when several scheduler users coexist.
static ACTIVE_GUARD: AtomicUsize = AtomicUsize::new(0);

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    use async_trait::async_trait;
    use serde_json::{json, Value};

    use super::*;
    use crate::tools::types::{ExecOptions, HeddleTool};

    fn call(name: &str, args: &str) -> ToolCall {
        ToolCall {
            id: name.to_string(),
            kind: crate::types::ToolCallKind::Function,
            function: crate::types::FunctionCall {
                name: name.to_string(),
                arguments: args.to_string(),
            },
        }
    }

    #[test]
    fn only_read_only_calls_are_eligible() {
        assert!(is_parallel_safe(&call("read_file", r#"{"path":"x"}"#)));
        assert!(is_parallel_safe(&call(
            "subagent",
            r#"{"prompt":"x","tools":["grep"]}"#
        )));
        assert!(!is_parallel_safe(&call("write_file", r#"{"path":"x"}"#)));
        assert!(!is_parallel_safe(&call("subagent", r#"{"prompt":"x"}"#)));
    }

    struct DelayRead {
        active: Arc<AtomicUsize>,
        peak: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl HeddleTool for DelayRead {
        fn name(&self) -> &str {
            "read_file"
        }
        fn description(&self) -> &str {
            "test read"
        }
        fn parameters(&self) -> Value {
            json!({"type":"object"})
        }

        async fn execute(&self, params: Value, _options: ExecOptions) -> String {
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(active, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(params["delay"].as_u64().unwrap_or(1))).await;
            self.active.fetch_sub(1, Ordering::SeqCst);
            params["result"].as_str().unwrap_or_default().to_string()
        }
    }

    #[tokio::test]
    async fn enforces_cap_and_returns_results_by_call_id() {
        let active = Arc::new(AtomicUsize::new(0));
        let tool_peak = Arc::new(AtomicUsize::new(0));
        let mut registry = ToolRegistry::new();
        registry
            .register(Arc::new(DelayRead {
                active,
                peak: tool_peak.clone(),
            }))
            .unwrap();
        let calls = vec![
            call("read_file", r#"{"delay":30,"result":"first"}"#),
            ToolCall {
                id: "second".into(),
                ..call("read_file", r#"{"delay":1,"result":"second"}"#)
            },
            ToolCall {
                id: "third".into(),
                ..call("read_file", r#"{"delay":1,"result":"third"}"#)
            },
        ];
        let observed = Arc::new(AtomicUsize::new(0));
        let results = execute_bounded(&registry, &calls, 2, None, &observed).await;
        assert!(observed.load(Ordering::SeqCst) <= 2);
        assert!(tool_peak.load(Ordering::SeqCst) <= 2);
        assert_eq!(results["read_file"], "first");
        assert_eq!(results["second"], "second");
        assert_eq!(results["third"], "third");
    }
}
