//! Child-turn executor, usage accounting and child transcripts.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use futures::StreamExt;
use parking_lot::{Mutex, RwLock};
use serde_json::{json, Value};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::agent::loop_::{run_agent_loop_typed, AgentLoopOptions};
use crate::agent::types::AgentEvent;
use crate::cost::tracker::CostTracker;
use crate::failure::TurnFailure;
use crate::hooks::runner::HooksRunner;
use crate::permissions::checker::{read_only_tool_filter, PermissionChecker};
use crate::provider::overrides::validate_overrides;
use crate::provider::types::Provider;
use crate::session::artifacts::ArtifactStore;
use crate::session::jsonl::{append_context_marker, append_message};
use crate::tools::registry::ToolRegistry;
use crate::tools::subagent_event::{SubagentInvocation, SubagentLifecycleEvent, SubagentUsage};
use crate::tools::types::{ExecOptions, HeddleTool, ToolConcurrency};
use crate::types::{Message, SystemMessage, UserMessage};

use crate::tools::delegation::{
    ChildHandoff, ChildRequest, ChildStatus, ChildTurnExecutor, SubagentTool,
};
#[derive(Clone)]
pub struct SubagentOptions {
    pub permission_checker: Option<Arc<Mutex<PermissionChecker>>>,
    pub cost_tracker: Option<Arc<Mutex<CostTracker>>>,
    pub hooks_runner: Option<Arc<HooksRunner>>,
    pub max_iterations: Option<u32>,
    pub max_depth: u32,
    pub request_overrides: Option<Value>,
    pub plan_mode: bool,
    /// Directory where child transcripts for this parent session are stored.
    pub transcript_dir: Option<PathBuf>,
    /// Durable identifier of the parent session, used to correlate child logs.
    pub parent_session_id: Option<String>,
}

impl Default for SubagentOptions {
    fn default() -> Self {
        Self {
            permission_checker: None,
            cost_tracker: None,
            hooks_runner: None,
            max_iterations: None,
            max_depth: 1,
            request_overrides: None,
            plan_mode: false,
            transcript_dir: None,
            parent_session_id: None,
        }
    }
}

struct AgentChildExecutor {
    provider: Arc<RwLock<Arc<dyn Provider>>>,
    registry: ToolRegistry,
    options: SubagentOptions,
}

pub fn create_subagent_tool(
    provider: Arc<dyn Provider>,
    registry: ToolRegistry,
    options: SubagentOptions,
) -> Arc<dyn HeddleTool> {
    create_subagent_tool_with_provider(Arc::new(RwLock::new(provider)), registry, options)
}

pub(crate) fn create_subagent_tool_with_provider(
    provider: Arc<RwLock<Arc<dyn Provider>>>,
    registry: ToolRegistry,
    options: SubagentOptions,
) -> Arc<dyn HeddleTool> {
    SubagentTool::with_executor(Arc::new(AgentChildExecutor {
        provider,
        registry,
        options,
    }))
}

#[async_trait]
impl ChildTurnExecutor for AgentChildExecutor {
    fn all_read_only(&self, names: &[String]) -> bool {
        names.iter().all(|name| {
            self.registry
                .get(name)
                .is_some_and(|tool| tool.concurrency_class() == ToolConcurrency::ReadOnly)
        })
    }

    async fn run(&self, request: ChildRequest, options: ExecOptions) -> ChildHandoff {
        if options.delegation_depth >= self.options.max_depth {
            return ChildHandoff::failed(format!(
                "Delegation depth limit ({}) reached",
                self.options.max_depth
            ));
        }
        if request
            .max_cost_usd
            .is_some_and(|cost| !cost.is_finite() || cost <= 0.0)
        {
            return ChildHandoff::failed("max_cost_usd must be positive and finite");
        }
        let deadline = match request.timeout_secs {
            Some(seconds) if seconds > 0 => {
                match Instant::now().checked_add(Duration::from_secs(seconds)) {
                    Some(deadline) => Some(deadline),
                    None => return ChildHandoff::failed("timeout_secs exceeds the clock range"),
                }
            }
            Some(_) => return ChildHandoff::failed("timeout_secs must be positive"),
            None => None,
        };
        let plan_mode =
            self.options.plan_mode || options.plan_mode || request.plan_mode == Some(true);
        let mut overrides = options
            .request_overrides
            .or_else(|| self.options.request_overrides.clone());
        if let Some(effort) = request.reasoning_effort {
            let requested = validate_overrides(&json!({"reasoning": {"effort": effort}}));
            let Some(effort) = requested.pointer("/reasoning/effort") else {
                return ChildHandoff::failed("Invalid reasoning_effort");
            };
            let mut values = overrides
                .take()
                .and_then(|value| value.as_object().cloned())
                .unwrap_or_default();
            let mut reasoning = values
                .remove("reasoning")
                .and_then(|value| value.as_object().cloned())
                .unwrap_or_default();
            reasoning.insert("effort".into(), effort.clone());
            values.insert("reasoning".into(), Value::Object(reasoning));
            overrides = Some(Value::Object(values));
        }
        if let Some(values) = overrides.as_mut().and_then(Value::as_object_mut) {
            // The child inventory governs tool advertisements and execution.
            values.remove("tools");
            values.remove("tool_choice");
        }

        let mut registry = match request.tools {
            Some(names) => self.registry.subset(&names),
            None => self.registry.clone(),
        };
        if let Some(phase_tools) = options.phase_tools {
            registry = registry.subset(&phase_tools);
        }
        if request.read_only {
            let names = registry
                .all()
                .into_iter()
                .filter(|tool| tool.concurrency_class() == ToolConcurrency::ReadOnly)
                .map(|tool| tool.name().to_owned())
                .collect::<Vec<_>>();
            registry = registry.subset(&names);
        }
        if plan_mode {
            let names = read_only_tool_filter(&registry.definitions())
                .into_iter()
                .map(|tool| tool.function.name)
                .collect::<Vec<_>>();
            registry = registry.subset(&names);
        }

        let mut messages = vec![
            Message::System(SystemMessage {
                content: "You are a subagent. Complete the given task using available tools. Be concise and focused.".to_string(),
            }),
            Message::User(UserMessage {
                content: request.prompt.clone(),
            }),
        ];
        let mut lifecycle = ChildLifecycle::start(registry.names(), options.subagent_events);
        lifecycle.transcript =
            match self.create_transcript(&lifecycle.child.id, &request.prompt, &messages) {
                Ok(path) => path,
                Err(error) => {
                    lifecycle.finish(ChildStatus::Failed);
                    return ChildHandoff::failed(format!(
                        "Could not create child transcript: {error}"
                    ));
                }
            };
        let signal = options
            .signal
            .as_ref()
            .map_or_else(CancellationToken::new, CancellationToken::child_token);
        let loop_opts = AgentLoopOptions {
            max_iterations: self.options.max_iterations,
            permission_checker: options
                .permission_checker
                .or_else(|| self.options.permission_checker.clone()),
            interactive_permission_floor: options.interactive_permission_floor,
            hooks_runner: self.options.hooks_runner.clone(),
            request_overrides: overrides,
            plan_mode,
            signal: Some(signal.clone()),
            delegation_depth: options.delegation_depth + 1,
            tool_artifacts: lifecycle
                .transcript
                .as_deref()
                .map(ArtifactStore::for_transcript),
            ..AgentLoopOptions::default()
        };

        let provider = self.provider.read().clone();
        let mut stream = run_agent_loop_typed(provider, registry, &mut messages, loop_opts);
        let mut current_cost = None;
        let mut summary = None;
        let mut status = ChildStatus::Completed;
        let mut error = loop {
            let event = tokio::select! {
                biased;
                _ = signal.cancelled() => break None,
                _ = async {
                    match deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    break Some("Child timed out".into());
                }
                event = stream.next() => event,
            };
            let Some(event) = event else { break None };
            let event = match event {
                Ok(event) => event,
                Err(failure) => {
                    if matches!(failure, TurnFailure::IterationLimit(_)) {
                        status = ChildStatus::MaxIterations;
                    }
                    AgentEvent::from(failure)
                }
            };
            let terminal_error = match &event {
                AgentEvent::Usage { usage, .. } => {
                    current_cost = usage.cost.filter(|cost| cost.is_finite() && *cost >= 0.0);
                    if let Some(cost) = current_cost {
                        lifecycle.usage.cost_usd =
                            Some(lifecycle.usage.cost_usd.unwrap_or_default() + cost);
                    }
                    lifecycle.usage.input_tokens += usage.prompt_tokens;
                    lifecycle.usage.output_tokens += usage.completion_tokens;
                    if let Some(tracker) = &self.options.cost_tracker {
                        tracker.lock().add_subagent_usage(usage);
                    }
                    None
                }
                AgentEvent::AssistantMessage { message, .. } => {
                    let has_tools = message
                        .tool_calls
                        .as_ref()
                        .is_some_and(|calls| !calls.is_empty());
                    if !has_tools {
                        summary = message.content.clone();
                    }
                    let reported_cost = current_cost.take();
                    request.max_cost_usd.and_then(|limit| {
                        let total = lifecycle.usage.cost_usd.unwrap_or_default();
                        if reported_cost.is_none() {
                            Some("Provider did not report a cost for the child budget".into())
                        } else if total > limit || (total == limit && has_tools) {
                            Some(format!("Child cost budget reached (${limit})"))
                        } else {
                            None
                        }
                    })
                }
                AgentEvent::ToolStart { .. } => {
                    lifecycle.usage.tool_calls += 1;
                    None
                }
                AgentEvent::Error { message } | AgentEvent::ProviderError { message, .. } => {
                    Some(message.clone())
                }
                AgentEvent::LoopDetected { count } => {
                    Some(format!("Repeated tool-call batch ({count} times)"))
                }
                _ => None,
            };
            if let Some(path) = &lifecycle.transcript {
                if let Err(error) = self.record_event(path, &event) {
                    break Some(format!("Could not record child event: {error}"));
                }
            }
            if terminal_error.is_some() {
                break terminal_error;
            }
        };
        drop(stream);

        if signal.is_cancelled() {
            status = ChildStatus::Cancelled;
            error = Some("Child was cancelled".into());
        } else if matches!(status, ChildStatus::Completed) {
            if error.is_none() && summary.is_none() {
                error = Some("Subagent produced no response".into());
            }
            if error.is_some() {
                status = ChildStatus::Failed;
            }
        }
        if error.is_some() {
            signal.cancel();
            summary = None;
        }

        let mut handoff = ChildHandoff {
            status,
            summary,
            evidence_paths: lifecycle.transcript.iter().cloned().collect(),
            error,
            usage_summary: lifecycle.usage.clone(),
        };
        if let Some(path) = &lifecycle.transcript {
            if let Err(error) = append_context_marker(
                path,
                &json!({
                    "type": "subagent_complete",
                    "timestamp": Utc::now().to_rfc3339(),
                    "outcome": handoff.status,
                    "handoff": handoff,
                    "messages": messages,
                }),
            ) {
                let detail = format!("Could not record child outcome: {error}");
                handoff.error = Some(match handoff.error.take() {
                    Some(previous) => format!("{previous}; {detail}"),
                    None => detail,
                });
                handoff.summary = None;
                if matches!(handoff.status, ChildStatus::Completed) {
                    handoff.status = ChildStatus::Failed;
                }
            }
        }
        lifecycle.finish(handoff.status);
        handoff
    }
}

impl AgentChildExecutor {
    fn create_transcript(
        &self,
        id: &str,
        prompt: &str,
        messages: &[Message],
    ) -> anyhow::Result<Option<PathBuf>> {
        let Some(root) = self.options.transcript_dir.as_ref() else {
            return Ok(None);
        };
        let path = root.join(format!("{id}.jsonl"));
        append_context_marker(
            &path,
            &json!({
                "type": "subagent_transcript",
                "id": id,
                "parent_session_id": self.options.parent_session_id,
                "created": Utc::now().to_rfc3339(),
                "prompt": prompt,
            }),
        )?;
        for message in messages {
            append_message(&path, message)?;
        }
        Ok(Some(path))
    }

    fn record_event(&self, path: &std::path::Path, event: &AgentEvent) -> anyhow::Result<()> {
        let value = match event {
            AgentEvent::AssistantMessage {
                message,
                finish_reason,
            } => {
                append_message(path, &Message::Assistant(message.clone()))?;
                json!({ "type": "subagent_event", "event": "assistant_message", "finish_reason": finish_reason })
            }
            AgentEvent::ToolStart { name, call } => {
                json!({ "type": "subagent_event", "event": "tool_start", "name": name, "call": call })
            }
            AgentEvent::ToolEnd { name, result, call } => {
                json!({ "type": "subagent_event", "event": "tool_end", "name": name, "call": call, "result": result })
            }
            AgentEvent::Usage {
                usage,
                generation_id,
                timing,
            } => {
                json!({ "type": "subagent_event", "event": "usage", "usage": usage, "generation_id": generation_id, "timing": timing })
            }
            AgentEvent::RoutedModel { model } => {
                json!({ "type": "subagent_event", "event": "routed_model", "model": model })
            }
            AgentEvent::UpstreamProvider { provider } => {
                json!({ "type": "subagent_event", "event": "upstream_provider", "provider": provider })
            }
            AgentEvent::LoopDetected { count } => {
                json!({ "type": "subagent_event", "event": "loop_detected", "count": count })
            }
            AgentEvent::Error { message } => {
                json!({ "type": "subagent_event", "event": "error", "message": message })
            }
            AgentEvent::ProviderError {
                message, telemetry, ..
            } => {
                json!({ "type": "subagent_event", "event": "provider_error", "message": message, "telemetry": telemetry })
            }
            AgentEvent::PermissionRequest { name, call, reason } => {
                json!({ "type": "subagent_event", "event": "permission_request", "name": name, "call": call, "reason": reason })
            }
            AgentEvent::PermissionDenied { name, call, reason } => {
                json!({ "type": "subagent_event", "event": "permission_denied", "name": name, "call": call, "reason": reason })
            }
            AgentEvent::ContentDelta { text } => {
                json!({ "type": "subagent_event", "event": "content_delta", "text": text })
            }
            AgentEvent::PlanComplete { plan } => {
                json!({ "type": "subagent_event", "event": "plan_complete", "plan": plan })
            }
            AgentEvent::ContextPrune {
                messages_pruned,
                tokens_before,
                tokens_after,
            } => {
                json!({ "type": "subagent_event", "event": "context_prune", "messages_pruned": messages_pruned, "tokens_before": tokens_before, "tokens_after": tokens_after })
            }
            AgentEvent::ContextCompact => {
                json!({ "type": "subagent_event", "event": "context_compact" })
            }
            AgentEvent::ContextHandoff => {
                json!({ "type": "subagent_event", "event": "context_handoff" })
            }
            AgentEvent::FileMutated { .. }
            | AgentEvent::ProviderCallObserved { .. }
            | AgentEvent::ToolWaveChanged { .. }
            | AgentEvent::SubagentStarted { .. }
            | AgentEvent::SubagentCompleted { .. }
            | AgentEvent::SubagentFailed { .. }
            | AgentEvent::SubagentCancelled { .. } => return Ok(()),
        };
        let mut value = value;
        if let Value::Object(fields) = &mut value {
            fields.insert("timestamp".into(), Value::String(Utc::now().to_rfc3339()));
        }
        append_context_marker(path, &value)
    }
}

struct ChildLifecycle {
    child: SubagentInvocation,
    started: Instant,
    usage: SubagentUsage,
    transcript: Option<PathBuf>,
    events: Option<tokio::sync::mpsc::UnboundedSender<SubagentLifecycleEvent>>,
    finished: bool,
}

impl ChildLifecycle {
    fn start(
        tools: Vec<String>,
        events: Option<tokio::sync::mpsc::UnboundedSender<SubagentLifecycleEvent>>,
    ) -> Self {
        let child = SubagentInvocation {
            id: Uuid::new_v4().to_string(),
            tools,
        };
        let lifecycle = Self {
            child,
            started: Instant::now(),
            usage: SubagentUsage::default(),
            transcript: None,
            events,
            finished: false,
        };
        lifecycle.emit(SubagentLifecycleEvent::Started {
            child: lifecycle.child.clone(),
        });
        lifecycle
    }

    fn emit(&self, event: SubagentLifecycleEvent) {
        if let Some(events) = &self.events {
            // The consumer can be gone when a caller abandons its stream.
            let _ = events.send(event);
        }
    }

    fn finish(&mut self, status: ChildStatus) {
        self.finished = true;
        let child = self.child.clone();
        let elapsed_ms = self.started.elapsed().as_millis() as u64;
        let usage = self.usage.clone();
        self.emit(match status {
            ChildStatus::Completed => SubagentLifecycleEvent::Completed {
                child,
                elapsed_ms,
                usage,
            },
            ChildStatus::MaxIterations | ChildStatus::Failed => SubagentLifecycleEvent::Failed {
                child,
                elapsed_ms,
                usage,
            },
            ChildStatus::Cancelled => SubagentLifecycleEvent::Cancelled {
                child,
                elapsed_ms,
                usage,
            },
        });
    }
}

impl Drop for ChildLifecycle {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        if let Some(path) = &self.transcript {
            // Already-recorded child events remain available after stream drop.
            if let Err(error) = append_context_marker(
                path,
                &json!({
                    "type": "subagent_complete",
                    "timestamp": Utc::now().to_rfc3339(),
                    "outcome": ChildStatus::Cancelled,
                    "error": "Child execution stream was interrupted",
                    "usage_summary": self.usage,
                }),
            ) {
                tracing::error!(path = %path.display(), %error, "could not persist child cancellation");
            }
        }
        self.finish(ChildStatus::Cancelled);
    }
}
