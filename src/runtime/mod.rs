//! Runtime facade shared by frontends and protocol adapters.
//!
//! This layer owns session turn lifecycle and emits semantic runtime events.
//! UI and IPC adapters decide how those events are rendered or serialized.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use futures::StreamExt;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::agent::loop_::{
    run_agent_loop_streaming_typed, AgentLoopOptions, PermissionResolver, PermissionResponse,
};
use crate::agent::types::AgentEvent;
use crate::cost::tracker::{PromptCacheUsage, UsageTotals};
use crate::failure::{normalize_error, normalized_provider_error, NormalizedError, TurnFailure};
use crate::provider::observation::{safe_label, ProviderCall, ProviderCallStatus};
use crate::session::artifacts::ArtifactStore;
use crate::session::jsonl::{
    append_context_marker, append_message, append_provider_usage_marker, CONTEXT_RESET_MARKER_TYPE,
};
use crate::session::setup::{create_session, fresh_system_message, SessionContext, SessionOptions};
use crate::session::turn::TurnJournal;
use crate::tools::mutation::FileMutation;
use crate::tools::subagent_event::{SubagentInvocation, SubagentUsage};
use crate::types::{AssistantMessage, Message, ToolCall, Usage};

#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    pub session: SessionOptions,
}

#[derive(Debug, Clone)]
pub struct RuntimeStatus {
    pub session_id: String,
    pub router: String,
    pub model: String,
    pub last_routed_model: Option<String>,
    pub last_upstream_provider: Option<String>,
    pub upstream_provider_history: Vec<String>,
    pub messages_count: u64,
    pub active: bool,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub cost_usd: Option<f64>,
    pub parent_usage: UsageTotals,
    pub subagent_usage: UsageTotals,
    pub prompt_cache: PromptCacheUsage,
    pub prompt_prefix_changes: u64,
    pub provider_calls: ProviderCallStatus,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct RuntimeUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub cost_micros: Option<u64>,
    pub cost_currency: Option<String>,
    pub cached_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub generation_id: Option<String>,
    pub router: String,
    pub model: Option<String>,
    pub time_to_first_chunk_ms: Option<u64>,
    pub time_to_first_output_ms: Option<u64>,
    pub total_duration_ms: u64,
}

impl From<Usage> for RuntimeUsage {
    fn from(value: Usage) -> Self {
        let cached_tokens = value.cached_tokens();
        let cache_write_tokens = value.cache_write_tokens();
        let completion_tokens_details = value.completion_tokens_details;
        Self {
            prompt_tokens: value.prompt_tokens,
            completion_tokens: value.completion_tokens,
            total_tokens: value.total_tokens,
            cost_micros: value.cost.map(cost_usd_to_micros),
            cost_currency: value.cost.map(|_| "USD".to_string()),
            cached_tokens,
            cache_write_tokens,
            reasoning_tokens: completion_tokens_details
                .as_ref()
                .and_then(|d| d.reasoning_tokens),
            generation_id: None,
            router: String::new(),
            model: None,
            time_to_first_chunk_ms: None,
            time_to_first_output_ms: None,
            total_duration_ms: 0,
        }
    }
}

fn cost_usd_to_micros(cost: f64) -> u64 {
    if !cost.is_finite() || cost <= 0.0 {
        return 0;
    }
    (cost * 1_000_000.0).round() as u64
}

#[derive(Debug, Clone)]
pub struct RuntimeToolCall {
    pub id: Option<String>,
    pub name: String,
    pub args: Value,
    pub arguments_valid: bool,
}

#[derive(Debug, Clone)]
pub struct RuntimePermissionDenied {
    pub name: String,
    pub call_id: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Default)]
pub struct RuntimeFailureEvidence {
    pub loop_count: Option<u32>,
    pub loop_threshold: Option<u32>,
    pub permission_denied: Option<RuntimePermissionDenied>,
    pub malformed_tool_call: Option<RuntimeToolCall>,
}

#[derive(Debug, Clone)]
pub struct RuntimeError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
    pub provider: Option<String>,
    pub details: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnStatus {
    Ok,
    Error,
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct TurnOutcome {
    pub status: TurnStatus,
    pub response: Option<String>,
    pub tool_calls_made: Vec<RuntimeToolCall>,
    pub usage: Option<RuntimeUsage>,
    pub iterations: u32,
    pub error: Option<RuntimeError>,
    pub model_latency_ms: u64,
    pub tool_latency_ms: u64,
    pub total_latency_ms: u64,
    pub failure_evidence: RuntimeFailureEvidence,
}

#[derive(Clone)]
pub struct TurnOptions {
    pub id: String,
    pub cancel: CancellationToken,
    pub permission_resolver: Option<RuntimePermissionResolver>,
}

#[derive(Debug, Clone)]
pub struct RuntimePermissionRequest {
    pub name: String,
    pub call: ToolCall,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimePermissionResponse {
    Allow,
    Always,
    /// Block the tool and include this user correction in its result.
    Deny {
        guidance: Option<String>,
    },
}

pub type RuntimePermissionResolver = Arc<
    dyn Fn(
            RuntimePermissionRequest,
        ) -> Pin<Box<dyn Future<Output = RuntimePermissionResponse> + Send>>
        + Send
        + Sync,
>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnState {
    Queued,
    Running,
    Cancelling,
    Completed,
}

#[derive(Debug, Clone)]
pub enum RuntimeEvent {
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
    TurnStateChanged {
        turn_id: String,
        state: TurnState,
    },
    ContentDelta {
        text: String,
    },
    AssistantMessage {
        message: AssistantMessage,
        finish_reason: Option<String>,
    },
    ToolStarted {
        name: String,
        call: ToolCall,
    },
    ToolWaveChanged {
        total: Option<usize>,
    },
    ToolFinished {
        name: String,
        result: String,
        call: ToolCall,
    },
    FileMutated {
        call_id: String,
        change: FileMutation,
    },
    UsageUpdated {
        usage: RuntimeUsage,
    },
    ProviderCallObserved {
        call: Box<ProviderCall>,
    },
    RoutedModel {
        model: String,
    },
    UpstreamProvider {
        provider: String,
    },
    Error {
        error: RuntimeError,
    },
    PermissionRequested {
        name: String,
        call: ToolCall,
        reason: Option<String>,
    },
    PermissionDenied {
        name: String,
        call: ToolCall,
        reason: String,
    },
    PlanCompleted {
        plan: String,
    },
    ContextPruned {
        messages_pruned: u64,
        tokens_before: u64,
        tokens_after: u64,
    },
    ContextCompacted,
    ContextHandoff,
}

pub struct HeddleRuntime {
    session: SessionContext,
    last_routed_model: Option<String>,
    last_upstream_provider: Option<String>,
    upstream_provider_history: Vec<String>,
}

impl HeddleRuntime {
    pub async fn init(config: RuntimeConfig) -> Result<Self> {
        let session = create_session(config.session).await?;
        Ok(Self::from_session(session))
    }

    pub fn from_session(session: SessionContext) -> Self {
        Self {
            session,
            last_routed_model: None,
            last_upstream_provider: None,
            upstream_provider_history: Vec::new(),
        }
    }

    pub fn into_session(self) -> SessionContext {
        self.session
    }

    pub fn session(&self) -> &SessionContext {
        &self.session
    }

    pub fn session_mut(&mut self) -> &mut SessionContext {
        &mut self.session
    }

    pub(crate) fn switch_model(&mut self, model: &str) -> Result<bool> {
        if self.session.config.model == model {
            return Ok(false);
        }
        self.session.switch_model(model)?;
        self.last_routed_model = None;
        self.last_upstream_provider = None;
        Ok(true)
    }

    pub fn status(&self, active: bool) -> RuntimeStatus {
        let tracker = self.session.cost_tracker.lock();
        let (parent_usage, subagent_usage) = tracker.usage_split();
        RuntimeStatus {
            session_id: self.session.session_id.clone(),
            router: match self.session.config.provider {
                crate::config::loader::ProviderKind::OpenRouter => "openrouter".to_string(),
                crate::config::loader::ProviderKind::Straitly => "straitly".to_string(),
            },
            model: self.session.config.model.clone(),
            last_routed_model: self.last_routed_model.clone(),
            last_upstream_provider: self.last_upstream_provider.clone(),
            upstream_provider_history: self.upstream_provider_history.clone(),
            messages_count: self
                .session
                .messages
                .iter()
                .filter(|message| matches!(message, Message::User(_) | Message::Assistant(_)))
                .count() as u64,
            active,
            total_input_tokens: tracker.total_input_tokens(),
            total_output_tokens: tracker.total_output_tokens(),
            cost_usd: tracker.total_cost(),
            parent_usage,
            subagent_usage,
            prompt_cache: tracker.prompt_cache_usage(),
            prompt_prefix_changes: self.session.prompt_prefix.changes(),
            provider_calls: self.session.provider_call_status.clone(),
        }
    }

    fn router_name(&self) -> &'static str {
        self.session.config.provider.as_str()
    }

    pub fn clear_context(&mut self) -> Result<()> {
        let marker = serde_json::json!({
            "type": CONTEXT_RESET_MARKER_TYPE,
            "timestamp": chrono::Utc::now().to_rfc3339(),
        });
        append_context_marker(&self.session.session_file, &marker)?;
        let system_msg = fresh_system_message(&self.session)?;
        append_message(&self.session.session_file, &system_msg)?;
        self.session.messages = vec![system_msg];
        Ok(())
    }

    pub async fn send<F>(
        &mut self,
        message: String,
        options: TurnOptions,
        mut on_event: F,
    ) -> TurnOutcome
    where
        F: FnMut(RuntimeEvent),
    {
        on_event(RuntimeEvent::TurnStateChanged {
            turn_id: options.id.clone(),
            state: TurnState::Running,
        });

        let start = Instant::now();
        let mut journal = match TurnJournal::begin(
            &self.session.session_file,
            &mut self.session.messages,
            message,
        ) {
            Ok(journal) => journal,
            Err(source) => {
                let error = RuntimeError::from(TurnFailure::Journal(source));
                on_event(RuntimeEvent::Error {
                    error: error.clone(),
                });
                on_event(RuntimeEvent::TurnStateChanged {
                    turn_id: options.id,
                    state: TurnState::Completed,
                });
                return TurnOutcome {
                    status: TurnStatus::Error,
                    response: None,
                    tool_calls_made: vec![],
                    usage: None,
                    iterations: 0,
                    error: Some(error),
                    model_latency_ms: 0,
                    tool_latency_ms: 0,
                    total_latency_ms: start.elapsed().as_millis() as u64,
                    failure_evidence: Default::default(),
                };
            }
        };
        journal.observe_provider(self.router_name(), &self.session.config.model);

        let mut tool_calls_made: Vec<RuntimeToolCall> = Vec::new();
        let mut iterations: u32 = 0;
        let mut response: Option<String> = None;
        let mut total_usage: Option<RuntimeUsage> = None;
        let mut saw_content_delta = false;
        let mut partial_response = String::new();
        let mut interruption = None;
        let mut error: Option<RuntimeError> = None;
        let mut journal_failure = None;
        let mut tool_latency_ms: u64 = 0;
        let mut tool_start: Option<Instant> = None;
        let mut active_tools = 0usize;
        let mut failure_evidence = RuntimeFailureEvidence::default();

        // Interactive frontends share the agent-loop policy gate. Headless turns
        // retain their existing fixed permissions even on the same runtime.
        if options.permission_resolver.is_some() && self.session.permission_checker.is_none() {
            self.session.permission_checker = Some(Arc::new(parking_lot::Mutex::new(
                crate::permissions::PermissionChecker::new(
                    crate::config::loader::ApprovalMode::AutoEdit,
                    self.session.config.permissions_layers.as_deref(),
                    std::env::current_dir().ok(),
                ),
            )));
        }
        if let Some(checker) = &self.session.permission_checker {
            checker.lock().interactive_session_file = options
                .permission_resolver
                .as_ref()
                .map(|_| self.session.session_file.clone());
        }
        let loop_opts = AgentLoopOptions {
            prompt_prefix: Some(self.session.prompt_prefix.clone()),
            max_iterations: self.session.config.max_iterations,
            tool_artifacts: Some(ArtifactStore::for_transcript(&self.session.session_file)),
            parallel_tool_calls: self.session.config.parallel_tool_calls,
            permission_checker: if options.permission_resolver.is_some()
                || self.session.config.approval_mode.is_some()
                || self.session.config.permissions_layers.is_some()
            {
                self.session.permission_checker.clone()
            } else {
                None
            },
            permission_resolver: options
                .permission_resolver
                .clone()
                .map(agent_permission_resolver),
            hooks_runner: self.session.hooks_runner.clone(),
            signal: Some(options.cancel.clone()),
            ..AgentLoopOptions::default()
        };

        let provider = self.session.provider.clone();
        let registry = self.session.registry.clone();
        let router = self.router_name();
        let mut stream = run_agent_loop_streaming_typed(
            provider,
            registry,
            &mut self.session.messages,
            loop_opts,
            Some(&mut journal),
        );

        while let Some(event) = stream.next().await {
            let event = match event {
                Ok(event)
                    if options.cancel.is_cancelled()
                        && !event.is_subagent_lifecycle()
                        && !matches!(
                            &event,
                            AgentEvent::ProviderCallObserved { .. } | AgentEvent::Usage { .. }
                        ) =>
                {
                    continue
                }
                Ok(event) => event,
                Err(TurnFailure::Journal(source)) => {
                    journal_failure = Some(source);
                    break;
                }
                Err(failure) => {
                    let failure = RuntimeError::from(failure);
                    on_event(RuntimeEvent::Error {
                        error: failure.clone(),
                    });
                    error = Some(failure);
                    break;
                }
            };
            if let Some(runtime_event) = map_agent_event(&event) {
                if let RuntimeEvent::Error { error: failure } = &runtime_event {
                    error = Some(failure.clone());
                }
                on_event(runtime_event);
            }

            match event {
                AgentEvent::ContentDelta { text } => {
                    saw_content_delta = true;
                    partial_response.push_str(&text);
                }
                AgentEvent::ProviderCallObserved { call } => interruption = call.interruption,
                AgentEvent::ToolStart { name, call } => {
                    let (args, arguments_valid) =
                        match serde_json::from_str(&call.function.arguments) {
                            Ok(args) => (args, true),
                            Err(_) => (Value::Null, false),
                        };
                    let runtime_call = RuntimeToolCall {
                        id: Some(call.id.clone()),
                        name,
                        args,
                        arguments_valid,
                    };
                    if !runtime_call.arguments_valid {
                        failure_evidence.malformed_tool_call = Some(runtime_call.clone());
                    }
                    tool_calls_made.push(runtime_call);
                    active_tools += 1;
                    tool_start.get_or_insert_with(Instant::now);
                }
                AgentEvent::PermissionDenied { name, call, reason } => {
                    failure_evidence.permission_denied = Some(RuntimePermissionDenied {
                        name,
                        call_id: Some(call.id),
                        reason,
                    });
                }
                AgentEvent::ToolEnd { .. } => {
                    active_tools = active_tools.saturating_sub(1);
                    if active_tools == 0 {
                        if let Some(t) = tool_start.take() {
                            tool_latency_ms += t.elapsed().as_millis() as u64;
                        }
                    }
                }
                AgentEvent::AssistantMessage { message, .. } => {
                    partial_response.clear();
                    iterations += 1;
                    if !saw_content_delta {
                        if let Some(c) = message.content {
                            response = Some(c);
                        }
                    }
                }
                AgentEvent::Usage {
                    usage,
                    generation_id,
                    timing,
                } => {
                    self.session.cost_tracker.lock().add_usage(&usage);
                    let mut runtime_usage: RuntimeUsage = usage.into();
                    runtime_usage.generation_id = safe_label(generation_id.as_deref(), false);
                    runtime_usage.router = router.to_string();
                    let model = self
                        .last_routed_model
                        .clone()
                        .or_else(|| Some(self.session.config.model.clone()));
                    runtime_usage.model = safe_label(model.as_deref(), true);
                    runtime_usage.time_to_first_chunk_ms = timing.time_to_first_chunk_ms;
                    runtime_usage.time_to_first_output_ms = timing.time_to_first_output_ms;
                    runtime_usage.total_duration_ms = timing.total_duration_ms;
                    if let Err(source) =
                        append_provider_usage_marker(&self.session.session_file, &runtime_usage)
                    {
                        journal_failure = Some(source);
                        break;
                    }
                    on_event(RuntimeEvent::UsageUpdated {
                        usage: runtime_usage.clone(),
                    });
                    total_usage = Some(runtime_usage);
                }
                AgentEvent::RoutedModel { model } => {
                    self.last_routed_model = Some(model);
                }
                AgentEvent::UpstreamProvider { provider } => {
                    if self.upstream_provider_history.last() != Some(&provider) {
                        if self.last_upstream_provider.is_some() {
                            crate::debug::debug(
                                "provider",
                                &format!("upstream provider switch: {provider}"),
                            );
                        }
                        self.upstream_provider_history.push(provider.clone());
                    }
                    self.last_upstream_provider = Some(provider);
                }
                AgentEvent::LoopDetected { count } => {
                    failure_evidence.loop_count = Some(count);
                    failure_evidence.loop_threshold = Some(count);
                }
                _ => {}
            }
        }
        drop(stream);
        if let Some(t) = tool_start {
            tool_latency_ms += t.elapsed().as_millis() as u64;
        }

        let finish_error = match journal.finish(&mut self.session.messages) {
            Ok(status) => {
                if status.latest.is_some() {
                    self.session.provider_call_status = status;
                }
                None
            }
            Err(source) => Some(source),
        };
        if let Some(source) = finish_error.or(journal_failure) {
            let failure = RuntimeError::from(TurnFailure::Journal(source));
            on_event(RuntimeEvent::Error {
                error: failure.clone(),
            });
            error = Some(failure);
        } else if options.cancel.is_cancelled() {
            on_event(RuntimeEvent::TurnStateChanged {
                turn_id: options.id.clone(),
                state: TurnState::Cancelling,
            });
            let mut outcome = self.cancelled_outcome(
                start,
                tool_calls_made,
                iterations,
                tool_latency_ms,
                failure_evidence,
            );
            outcome.response = (!partial_response.is_empty()).then_some(partial_response);
            outcome.usage = total_usage;
            if let (Some(error), Some(interruption)) = (&mut outcome.error, interruption) {
                error.details = Some(serde_json::json!({ "interruption": interruption }));
            }
            return outcome;
        }

        if let (Some(error), Some(interruption)) = (&mut error, interruption) {
            error.retryable = false;
            error.details = Some(match error.details.take() {
                Some(Value::Object(mut fields)) => {
                    fields.insert("interruption".into(), serde_json::json!(interruption));
                    Value::Object(fields)
                }
                Some(legacy) => {
                    serde_json::json!({ "error": legacy, "interruption": interruption })
                }
                None => serde_json::json!({ "interruption": interruption }),
            });
        }

        on_event(RuntimeEvent::TurnStateChanged {
            turn_id: options.id,
            state: TurnState::Completed,
        });

        let total_latency_ms = start.elapsed().as_millis() as u64;
        let status = if error.is_some() {
            TurnStatus::Error
        } else {
            TurnStatus::Ok
        };
        let response = if error.is_some() {
            (!partial_response.is_empty()).then_some(partial_response)
        } else {
            response.or_else(|| {
                if saw_content_delta {
                    self.session
                        .messages
                        .last()
                        .and_then(|m| m.content_str().map(String::from))
                } else {
                    None
                }
            })
        };

        TurnOutcome {
            status,
            response,
            tool_calls_made,
            usage: total_usage,
            iterations,
            error,
            model_latency_ms: total_latency_ms.saturating_sub(tool_latency_ms),
            tool_latency_ms,
            total_latency_ms,
            failure_evidence,
        }
    }

    fn cancelled_outcome(
        &self,
        start: Instant,
        tool_calls_made: Vec<RuntimeToolCall>,
        iterations: u32,
        tool_latency_ms: u64,
        failure_evidence: RuntimeFailureEvidence,
    ) -> TurnOutcome {
        let total_latency_ms = start.elapsed().as_millis() as u64;
        TurnOutcome {
            status: TurnStatus::Cancelled,
            response: None,
            tool_calls_made,
            usage: None,
            iterations,
            error: Some(RuntimeError {
                code: "cancelled".into(),
                message: "cancelled".into(),
                retryable: false,
                provider: None,
                details: None,
            }),
            model_latency_ms: total_latency_ms.saturating_sub(tool_latency_ms),
            tool_latency_ms,
            total_latency_ms,
            failure_evidence,
        }
    }
}

fn map_agent_event(event: &AgentEvent) -> Option<RuntimeEvent> {
    match event {
        AgentEvent::SubagentStarted { child } => Some(RuntimeEvent::SubagentStarted {
            child: child.clone(),
        }),
        AgentEvent::SubagentCompleted {
            child,
            elapsed_ms,
            usage,
        } => Some(RuntimeEvent::SubagentCompleted {
            child: child.clone(),
            elapsed_ms: *elapsed_ms,
            usage: usage.clone(),
        }),
        AgentEvent::SubagentFailed {
            child,
            elapsed_ms,
            usage,
        } => Some(RuntimeEvent::SubagentFailed {
            child: child.clone(),
            elapsed_ms: *elapsed_ms,
            usage: usage.clone(),
        }),
        AgentEvent::SubagentCancelled {
            child,
            elapsed_ms,
            usage,
        } => Some(RuntimeEvent::SubagentCancelled {
            child: child.clone(),
            elapsed_ms: *elapsed_ms,
            usage: usage.clone(),
        }),
        AgentEvent::ContentDelta { text } => {
            Some(RuntimeEvent::ContentDelta { text: text.clone() })
        }
        AgentEvent::AssistantMessage {
            message,
            finish_reason,
        } => Some(RuntimeEvent::AssistantMessage {
            message: message.clone(),
            finish_reason: finish_reason.clone(),
        }),
        AgentEvent::ToolStart { name, call } => Some(RuntimeEvent::ToolStarted {
            name: name.clone(),
            call: call.clone(),
        }),
        AgentEvent::ToolWaveChanged { total } => {
            Some(RuntimeEvent::ToolWaveChanged { total: *total })
        }
        AgentEvent::ToolEnd { name, result, call } => Some(RuntimeEvent::ToolFinished {
            name: name.clone(),
            result: result.clone(),
            call: call.clone(),
        }),
        AgentEvent::FileMutated { call_id, change } => Some(RuntimeEvent::FileMutated {
            call_id: call_id.clone(),
            change: change.clone(),
        }),
        AgentEvent::Usage { .. } => None,
        AgentEvent::ProviderCallObserved { call } => {
            Some(RuntimeEvent::ProviderCallObserved { call: call.clone() })
        }
        AgentEvent::RoutedModel { model } => Some(RuntimeEvent::RoutedModel {
            model: model.clone(),
        }),
        AgentEvent::UpstreamProvider { provider } => Some(RuntimeEvent::UpstreamProvider {
            provider: provider.clone(),
        }),
        AgentEvent::LoopDetected { count } => Some(RuntimeEvent::Error {
            error: RuntimeError {
                code: "loop_detected".into(),
                message: format!("Doom loop detected: {count} iterations"),
                retryable: false,
                provider: None,
                details: None,
            },
        }),
        AgentEvent::Error { message } => Some(RuntimeEvent::Error {
            error: normalize_error(message, "provider_error").into(),
        }),
        AgentEvent::ProviderError {
            message, telemetry, ..
        } => Some(RuntimeEvent::Error {
            error: normalized_provider_error(message, telemetry).into(),
        }),
        AgentEvent::PermissionRequest { name, call, reason } => {
            Some(RuntimeEvent::PermissionRequested {
                name: name.clone(),
                call: call.clone(),
                reason: reason.clone(),
            })
        }
        AgentEvent::PermissionDenied { name, call, reason } => {
            Some(RuntimeEvent::PermissionDenied {
                name: name.clone(),
                call: call.clone(),
                reason: reason.clone(),
            })
        }
        AgentEvent::PlanComplete { plan } => {
            Some(RuntimeEvent::PlanCompleted { plan: plan.clone() })
        }
        AgentEvent::ContextPrune {
            messages_pruned,
            tokens_before,
            tokens_after,
        } => Some(RuntimeEvent::ContextPruned {
            messages_pruned: *messages_pruned,
            tokens_before: *tokens_before,
            tokens_after: *tokens_after,
        }),
        AgentEvent::ContextCompact => Some(RuntimeEvent::ContextCompacted),
        AgentEvent::ContextHandoff => Some(RuntimeEvent::ContextHandoff),
    }
}

fn agent_permission_resolver(resolver: RuntimePermissionResolver) -> PermissionResolver {
    Arc::new(move |name, call, reason| {
        let resolver = resolver.clone();
        Box::pin(async move {
            match resolver(RuntimePermissionRequest { name, call, reason }).await {
                RuntimePermissionResponse::Allow => PermissionResponse::Allow,
                RuntimePermissionResponse::Deny { guidance } => {
                    PermissionResponse::Deny { guidance }
                }
                RuntimePermissionResponse::Always => PermissionResponse::Always,
            }
        })
    })
}

impl From<TurnFailure> for RuntimeError {
    fn from(failure: TurnFailure) -> Self {
        failure.normalized().into()
    }
}

impl From<NormalizedError> for RuntimeError {
    fn from(normalized: NormalizedError) -> Self {
        RuntimeError {
            code: normalized.code,
            message: normalized.message,
            retryable: normalized.retryable,
            provider: normalized.provider,
            details: normalized.details,
        }
    }
}

#[cfg(test)]
mod failure_tests {
    use super::*;

    #[test]
    fn provider_text_cannot_impersonate_iteration_limit() {
        let message = "Max iterations (7) from the upstream gateway";
        let error = RuntimeError::from(TurnFailure::Provider(message.into()));
        let limit = RuntimeError::from(TurnFailure::IterationLimit(7));
        assert_eq!(limit.code, "max_iterations");
        assert!(!limit.retryable);
        assert_eq!(error.code, "provider_error");
        assert!(error.retryable);
    }
}
