//! Runtime facade shared by frontends and protocol adapters.
//!
//! This layer owns session turn lifecycle and emits semantic runtime events.
//! UI and IPC adapters decide how those events are rendered or serialized.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use futures::StreamExt;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::agent::loop_::{
    run_agent_loop_streaming, AgentLoopOptions, PermissionResolver, PermissionResponse,
};
use crate::agent::types::AgentEvent;
use crate::ipc::errors::normalize_error;
use crate::session::jsonl::{
    append_context_marker, append_message, append_provider_usage_marker,
    append_routed_model_marker, CONTEXT_RESET_MARKER_TYPE,
};
use crate::session::setup::{create_session, fresh_system_message, SessionContext, SessionOptions};
use crate::types::{AssistantMessage, Message, ToolCall, Usage, UserMessage};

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
    pub parallelism_observed: usize,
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
    Deny,
    /// Block the tool and include this user correction in its result.
    DenyWithGuidance(String),
    Always,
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
    ToolFinished {
        name: String,
        result: String,
        call: ToolCall,
    },
    UsageUpdated {
        usage: RuntimeUsage,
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

    pub fn status(&self, active: bool) -> RuntimeStatus {
        let tracker = self.session.cost_tracker.lock();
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
        }
    }

    fn router_name(&self) -> &'static str {
        match self.session.config.provider {
            crate::config::loader::ProviderKind::OpenRouter => "openrouter",
            crate::config::loader::ProviderKind::Straitly => "straitly",
        }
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
        let persisted_through = self.session.messages.len();
        let user_msg = Message::User(UserMessage { content: message });
        self.session.messages.push(user_msg.clone());
        let _ = append_message(&self.session.session_file, &user_msg);

        let mut tool_calls_made: Vec<RuntimeToolCall> = Vec::new();
        let mut iterations: u32 = 0;
        let mut response: Option<String> = None;
        let mut total_usage: Option<RuntimeUsage> = None;
        let mut saw_content_delta = false;
        let mut error: Option<RuntimeError> = None;
        let mut tool_latency_ms: u64 = 0;
        let mut tool_start: Option<Instant> = None;
        let mut pending_routed_model: Option<String> = None;
        let mut routed_models_by_assistant: Vec<Option<String>> = Vec::new();
        let mut failure_evidence = RuntimeFailureEvidence::default();
        let parallelism_observed = Arc::new(AtomicUsize::new(0));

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
            max_iterations: self.session.config.max_iterations,
            permission_checker: if options.permission_resolver.is_some()
                || self.session.config.approval_mode.is_some()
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
            parallel_tool_calls: self.session.config.parallel_tool_calls,
            parallelism_observed: Some(parallelism_observed.clone()),
            ..AgentLoopOptions::default()
        };

        let provider = self.session.provider.clone();
        let registry = self.session.registry.clone();
        let mut messages = std::mem::take(&mut self.session.messages);
        let mut stream = run_agent_loop_streaming(provider, registry, &mut messages, loop_opts);

        while let Some(event) = stream.next().await {
            if options.cancel.is_cancelled() {
                on_event(RuntimeEvent::TurnStateChanged {
                    turn_id: options.id.clone(),
                    state: TurnState::Cancelling,
                });
                drop(stream);
                self.session.messages = messages;
                return self.cancelled_outcome(
                    start,
                    tool_calls_made,
                    iterations,
                    tool_latency_ms,
                    failure_evidence,
                    parallelism_observed.load(std::sync::atomic::Ordering::SeqCst),
                );
            }

            if let Some(runtime_event) = map_agent_event(&event) {
                on_event(runtime_event);
            }

            match event {
                AgentEvent::ContentDelta { .. } => saw_content_delta = true,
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
                    tool_start = Some(Instant::now());
                }
                AgentEvent::PermissionDenied { name, call, reason } => {
                    failure_evidence.permission_denied = Some(RuntimePermissionDenied {
                        name,
                        call_id: Some(call.id),
                        reason,
                    });
                }
                AgentEvent::ToolEnd { .. } => {
                    if let Some(t) = tool_start.take() {
                        tool_latency_ms += t.elapsed().as_millis() as u64;
                    }
                }
                AgentEvent::AssistantMessage { message, .. } => {
                    iterations += 1;
                    routed_models_by_assistant.push(pending_routed_model.take());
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
                    runtime_usage.generation_id = generation_id;
                    runtime_usage.router = self.router_name().to_string();
                    runtime_usage.model = self
                        .last_routed_model
                        .clone()
                        .or_else(|| Some(self.session.config.model.clone()));
                    runtime_usage.time_to_first_chunk_ms = timing.time_to_first_chunk_ms;
                    runtime_usage.time_to_first_output_ms = timing.time_to_first_output_ms;
                    runtime_usage.total_duration_ms = timing.total_duration_ms;
                    let _ =
                        append_provider_usage_marker(&self.session.session_file, &runtime_usage);
                    on_event(RuntimeEvent::UsageUpdated {
                        usage: runtime_usage.clone(),
                    });
                    total_usage = Some(runtime_usage);
                }
                AgentEvent::RoutedModel { model } => {
                    pending_routed_model = Some(model.clone());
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
                    error = Some(RuntimeError {
                        code: "loop_detected".into(),
                        message: format!("Doom loop detected: {count} iterations"),
                        retryable: false,
                        provider: None,
                        details: None,
                    });
                }
                AgentEvent::Error { message } => {
                    error = Some(runtime_error(
                        &message,
                        if message.starts_with("Max iterations (") {
                            "max_iterations"
                        } else {
                            "provider_error"
                        },
                    ));
                }
                AgentEvent::ProviderError {
                    message, telemetry, ..
                } => {
                    let details = provider_error_details(&message, &telemetry);
                    error = Some(RuntimeError {
                        code: "provider_error".into(),
                        message,
                        retryable: telemetry.retry_after_ms.is_some()
                            || matches!(
                                telemetry.status,
                                Some(408 | 429 | 500 | 502 | 503 | 504 | 529)
                            ),
                        provider: telemetry
                            .provider
                            .clone()
                            .or_else(|| Some("openrouter".into())),
                        details: Some(details),
                    });
                }
                _ => {}
            }
        }
        drop(stream);
        self.session.messages = messages;

        if options.cancel.is_cancelled() {
            on_event(RuntimeEvent::TurnStateChanged {
                turn_id: options.id.clone(),
                state: TurnState::Cancelling,
            });
            return self.cancelled_outcome(
                start,
                tool_calls_made,
                iterations,
                tool_latency_ms,
                failure_evidence,
                parallelism_observed.load(std::sync::atomic::Ordering::SeqCst),
            );
        }

        let mut routed_models = routed_models_by_assistant.into_iter();
        for msg in self.session.messages.iter().skip(persisted_through + 1) {
            if matches!(msg, Message::Assistant(_)) {
                if let Some(Some(model)) = routed_models.next() {
                    let _ = append_routed_model_marker(&self.session.session_file, &model);
                }
            }
            let _ = append_message(&self.session.session_file, msg);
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
            None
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
            parallelism_observed: parallelism_observed.load(std::sync::atomic::Ordering::SeqCst),
        }
    }

    fn cancelled_outcome(
        &self,
        start: Instant,
        tool_calls_made: Vec<RuntimeToolCall>,
        iterations: u32,
        tool_latency_ms: u64,
        failure_evidence: RuntimeFailureEvidence,
        parallelism_observed: usize,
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
            parallelism_observed,
        }
    }
}

fn map_agent_event(event: &AgentEvent) -> Option<RuntimeEvent> {
    match event {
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
        AgentEvent::ToolEnd { name, result, call } => Some(RuntimeEvent::ToolFinished {
            name: name.clone(),
            result: result.clone(),
            call: call.clone(),
        }),
        AgentEvent::Usage { .. } => None,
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
            error: runtime_error(
                message,
                if message.starts_with("Max iterations (") {
                    "max_iterations"
                } else {
                    "provider_error"
                },
            ),
        }),
        AgentEvent::ProviderError {
            message, telemetry, ..
        } => Some(RuntimeEvent::Error {
            error: RuntimeError {
                code: "provider_error".into(),
                message: message.clone(),
                retryable: telemetry.retry_after_ms.is_some()
                    || matches!(
                        telemetry.status,
                        Some(408 | 429 | 500 | 502 | 503 | 504 | 529)
                    ),
                provider: telemetry
                    .provider
                    .clone()
                    .or_else(|| Some("openrouter".into())),
                details: Some(provider_error_details(message, telemetry)),
            },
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
                RuntimePermissionResponse::Deny => PermissionResponse::Deny,
                RuntimePermissionResponse::DenyWithGuidance(guidance) => {
                    PermissionResponse::DenyWithGuidance(guidance)
                }
                RuntimePermissionResponse::Always => PermissionResponse::Always,
            }
        })
    })
}

fn provider_error_details(
    message: &str,
    telemetry: &crate::provider::types::ProviderTelemetry,
) -> Value {
    // Keep the headless error-details contract stable. Eval artifacts retain
    // the richer telemetry; headless continues to expose its legacy envelope.
    let status_category = telemetry.status.map(|status| format!("{}xx", status / 100));
    serde_json::json!({
        "error": {
            "message": telemetry.detail.as_deref().unwrap_or(message),
            "type": "error",
            "code": telemetry.status,
        },
        "provider": {
            "name": telemetry.provider,
            "status": telemetry.status,
            "status_category": status_category,
            "retry_after_ms": telemetry.retry_after_ms,
            "error_type": telemetry.error_type,
            "provider_code": telemetry.provider_code,
        },
    })
}

fn runtime_error(message: &str, fallback_code: &str) -> RuntimeError {
    let normalized = normalize_error(message, fallback_code);
    RuntimeError {
        code: normalized.code,
        message: normalized.message,
        retryable: normalized.retryable,
        provider: normalized.provider,
        details: normalized.details,
    }
}
