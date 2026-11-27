//! Core agent loop. Two variants: streaming and non-streaming. Both append to
//! `messages` in place, yield events, and stop on text-only response, error,
//! cancellation, doom loop, or max-iterations.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use async_stream::stream;
use futures::Stream;
use futures::StreamExt;
use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::types::AgentEvent;
use crate::debug::debug;
use crate::hooks::runner::HooksRunner;
use crate::hooks::types::{HookContext, HookEvent};
use crate::permissions::checker::{Decision, PermissionChecker};
use crate::provider::types::{Provider, ProviderFailure};
use crate::tools::registry::ToolRegistry;
use crate::tools::scheduler::{execute_bounded, is_parallel_safe};
use crate::tools::types::ExecOptions;
use crate::types::{
    AssistantMessage, FunctionCall, Message, ToolCall, ToolCallKind, ToolDefinition, ToolMessage,
};

const DEFAULT_MAX_ITERATIONS: u32 = 20;
const DEFAULT_DOOM_LOOP_THRESHOLD: u32 = 3;
const MAX_TOOL_RESULT_BYTES: usize = 24 * 1024;

fn bound_tool_result_for_history(result: String) -> String {
    let result = crate::secret_io::redact(result);
    if result.len() <= MAX_TOOL_RESULT_BYTES {
        return result;
    }
    let mut end = MAX_TOOL_RESULT_BYTES;
    while !result.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n\n[tool output truncated after {} bytes; refine the path, glob, or query to inspect a smaller result]",
        &result[..end], MAX_TOOL_RESULT_BYTES
    )
}
const DEFAULT_EMPTY_RESPONSE_RETRIES: u32 = 1;

/// Returned by the permission resolver callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionResponse {
    Allow,
    Deny,
    DenyWithGuidance(String),
    Always,
}

pub type PermissionResolver = Arc<
    dyn Fn(
            String,
            ToolCall,
            Option<String>,
        ) -> Pin<Box<dyn Future<Output = PermissionResponse> + Send>>
        + Send
        + Sync,
>;

pub type ToolFilter = Arc<dyn Fn(&[ToolDefinition]) -> Vec<ToolDefinition> + Send + Sync>;

#[derive(Default, Clone)]
pub struct AgentLoopOptions {
    pub max_iterations: Option<u32>,
    pub doom_loop_threshold: Option<u32>,
    pub request_overrides: Option<Value>,
    pub permission_checker: Option<Arc<Mutex<PermissionChecker>>>,
    pub permission_resolver: Option<PermissionResolver>,
    pub tool_filter: Option<ToolFilter>,
    pub plan_mode: bool,
    pub signal: Option<CancellationToken>,
    pub hooks_runner: Option<Arc<HooksRunner>>,
    /// Opt-in cap for independent read-only tool calls. `None` preserves the
    /// historical serial execution behavior.
    pub parallel_tool_calls: Option<usize>,
    /// Observed peak parallel tool work for runtime telemetry.
    pub parallelism_observed: Option<Arc<std::sync::atomic::AtomicUsize>>,
}

fn hash_tool_calls(tool_calls: &[ToolCall]) -> String {
    tool_calls
        .iter()
        .map(|tc| {
            let normalized = serde_json::from_str::<Value>(&tc.function.arguments)
                .ok()
                .map(|v| v.to_string())
                .unwrap_or_else(|| tc.function.arguments.clone());
            format!("{}:{}", tc.function.name, normalized)
        })
        .collect::<Vec<_>>()
        .join("|")
}

fn tool_calls_for_provider_history(tool_calls: &[ToolCall]) -> Vec<ToolCall> {
    tool_calls
        .iter()
        .cloned()
        .map(|mut call| {
            let valid_object = serde_json::from_str::<Value>(&call.function.arguments)
                .is_ok_and(|value| value.is_object());
            if !valid_object {
                // Some providers reject the next request before the model can
                // see our Invalid JSON arguments tool result. Keep executing
                // against the original call, but make persisted provider
                // history syntactically valid so the model can repair it.
                call.function.arguments = "{}".into();
            }
            call
        })
        .collect()
}

fn is_doom_loop(hashes: &[String], threshold: u32) -> bool {
    if (hashes.len() as u32) < threshold {
        return false;
    }
    let last = match hashes.last() {
        Some(l) => l,
        None => return false,
    };
    hashes
        .iter()
        .rev()
        .take(threshold as usize)
        .all(|h| h == last)
}

struct PermissionOutcome {
    events: Vec<AgentEvent>,
    tool_message: Option<ToolMessage>,
}

async fn check_permission(
    checker: &Arc<Mutex<PermissionChecker>>,
    resolver: &Option<PermissionResolver>,
    call: &ToolCall,
) -> PermissionOutcome {
    let args = serde_json::from_str::<Value>(&call.function.arguments).ok();
    let interactive = resolver.is_some();
    let initial = if interactive {
        checker
            .lock()
            .check_interactive(&call.function.name, args.as_ref())
    } else {
        checker.lock().check(&call.function.name, args.as_ref())
    };
    let mut outcome = resolve_permission(checker, resolver, call).await;
    if interactive {
        let mut guard = checker.lock();
        if let Some(path) = guard.interactive_session_file.clone() {
            let marker = serde_json::json!({
                "type": "interactive_policy_decision",
                "timestamp": chrono::Utc::now().to_rfc3339(),
                "call_id": call.id,
                "category": crate::permissions::interactive::classify(&call.function.name, args.as_ref()),
                "policy_decision": format!("{:?}", initial.decision).to_lowercase(),
                "outcome": if outcome.tool_message.is_some() { "deny" } else { "allow" },
                "scope": "tool_for_session",
                "session_approval": guard.has_action_approval(&call.function.name, args.as_ref()),
                "rule": guard.interactive_rule_id(&call.function.name, args.as_ref()),
            });
            // An approved action must not start if its audit record cannot be saved.
            if crate::session::jsonl::append_context_marker(&path, &marker).is_err() {
                guard.revoke_action_approval(&call.function.name, args.as_ref());
                let reason = "Could not persist interactive policy decision".to_string();
                outcome.events.push(AgentEvent::PermissionDenied {
                    name: call.function.name.clone(),
                    call: call.clone(),
                    reason: reason.clone(),
                });
                outcome.tool_message = Some(ToolMessage {
                    tool_call_id: call.id.clone(),
                    content: format!("Error: {reason}"),
                });
            }
        }
    }
    outcome
}

async fn resolve_permission(
    checker: &Arc<Mutex<PermissionChecker>>,
    resolver: &Option<PermissionResolver>,
    call: &ToolCall,
) -> PermissionOutcome {
    let tool_name = call.function.name.clone();
    let args: Option<Value> = serde_json::from_str(&call.function.arguments).ok();
    let result = if resolver.is_some() {
        checker.lock().check_interactive(&tool_name, args.as_ref())
    } else {
        checker.lock().check(&tool_name, args.as_ref())
    };

    match result.decision {
        Decision::Allow => PermissionOutcome {
            events: Vec::new(),
            tool_message: None,
        },
        Decision::Deny => {
            let reason = result.reason.unwrap_or_else(|| "Permission denied".into());
            PermissionOutcome {
                events: vec![AgentEvent::PermissionDenied {
                    name: tool_name.clone(),
                    call: call.clone(),
                    reason: reason.clone(),
                }],
                tool_message: Some(ToolMessage {
                    tool_call_id: call.id.clone(),
                    content: format!("Error: Permission denied — {reason}"),
                }),
            }
        }
        Decision::Ask => {
            let reason = result
                .reason
                .unwrap_or_else(|| format!("{tool_name} requires approval"));
            let resolver = match resolver {
                Some(r) => r,
                None => {
                    return PermissionOutcome {
                        events: vec![AgentEvent::PermissionDenied {
                            name: tool_name.clone(),
                            call: call.clone(),
                            reason: reason.clone(),
                        }],
                        tool_message: Some(ToolMessage {
                            tool_call_id: call.id.clone(),
                            content: format!("Error: Permission denied — {reason}"),
                        }),
                    };
                }
            };
            let mut events = vec![AgentEvent::PermissionRequest {
                name: tool_name.clone(),
                call: call.clone(),
                reason: Some(reason.clone()),
            }];
            let response = resolver(tool_name.clone(), call.clone(), Some(reason.clone())).await;
            match response {
                PermissionResponse::Always => {
                    checker.lock().approve_action(&tool_name, args.as_ref());
                    PermissionOutcome {
                        events,
                        tool_message: None,
                    }
                }
                PermissionResponse::Allow => PermissionOutcome {
                    events,
                    tool_message: None,
                },
                PermissionResponse::Deny | PermissionResponse::DenyWithGuidance(_) => {
                    let mut content = format!("Error: Permission denied — {reason}");
                    if let PermissionResponse::DenyWithGuidance(guidance) = response {
                        if !guidance.trim().is_empty() {
                            content.push_str("\n\nUser guidance:\n");
                            content.push_str(&guidance);
                        }
                    }
                    events.push(AgentEvent::PermissionDenied {
                        name: tool_name.clone(),
                        call: call.clone(),
                        reason: reason.clone(),
                    });
                    PermissionOutcome {
                        events,
                        tool_message: Some(ToolMessage {
                            tool_call_id: call.id.clone(),
                            content,
                        }),
                    }
                }
            }
        }
    }
}

fn aborted(signal: &Option<CancellationToken>) -> bool {
    signal.as_ref().is_some_and(|s| s.is_cancelled())
}

pub fn run_agent_loop<'a>(
    provider: Arc<dyn Provider>,
    registry: ToolRegistry,
    messages: &'a mut Vec<Message>,
    options: AgentLoopOptions,
) -> Pin<Box<dyn Stream<Item = AgentEvent> + Send + 'a>> {
    Box::pin(stream! {
        crate::session::history::recover_interrupted_tools(messages);
        let recovery = crate::session::history::HistoryRecovery(messages);
        let messages = &mut *recovery.0;
        let max_iterations = options.max_iterations.unwrap_or(DEFAULT_MAX_ITERATIONS);
        let doom_threshold = options.doom_loop_threshold.unwrap_or(DEFAULT_DOOM_LOOP_THRESHOLD);
        let mut tools = registry.definitions();
        if let Some(filter) = &options.tool_filter {
            tools = filter(&tools);
        }
        let mut recent_hashes: Vec<String> = Vec::new();
        let mut empty_response_retries = 0;
        let overrides = options.request_overrides.clone().unwrap_or(json!({}));

        #[allow(unused_assignments)]
        let mut last_assistant_content: Option<String> = None;

        for _iteration in 0..max_iterations {
            if aborted(&options.signal) { return; }

            let tools_arg: Option<&[ToolDefinition]> = if tools.is_empty() { None } else { Some(&tools) };
            let provider_call_started = std::time::Instant::now();
            let response = match provider.send(messages, tools_arg, &overrides).await {
                Ok(r) => r,
                Err(e) => {
                    if let Some(failure) = e.downcast_ref::<ProviderFailure>() {
                        yield AgentEvent::ProviderError {
                            message: failure.message.clone(),
                            telemetry: failure.telemetry.clone(),
                            debug_detail: failure.debug_detail.clone(),
                        };
                    } else {
                        yield AgentEvent::Error { message: e.to_string() };
                    }
                    return;
                }
            };
            if aborted(&options.signal) { return; }

            if let Some(model) = response.model.clone() {
                yield AgentEvent::RoutedModel { model };
            }
            if let Some(provider) = response.provider.clone().or_else(|| {
                response
                    .openrouter_metadata
                    .as_ref()
                    .and_then(|metadata| metadata.selected_provider().map(str::to_string))
            }) {
                yield AgentEvent::UpstreamProvider { provider };
            }
            let response_usage = response.usage.clone();
            let choice = match response.choices.into_iter().next() {
                Some(c) => c,
                None => {
                    yield AgentEvent::Error { message: "No choice in response".to_string() };
                    return;
                }
            };
            let tool_calls = choice.message.tool_calls.clone().filter(|tcs| !tcs.is_empty());
            let assistant_msg = AssistantMessage {
                content: choice.message.content.clone(),
                tool_calls: tool_calls
                    .as_ref()
                    .map(|calls| tool_calls_for_provider_history(calls)),
            };
            if assistant_msg
                .content
                .as_deref()
                .is_none_or(|c| c.trim().is_empty())
                && assistant_msg.tool_calls.is_none()
            {
                let finish_reason = choice.finish_reason.as_deref().unwrap_or("unknown");
                let usage = response_usage
                    .as_ref()
                    .map(|u| format!(
                        "prompt_tokens={}, completion_tokens={}, total_tokens={}",
                        u.prompt_tokens, u.completion_tokens, u.total_tokens
                    ))
                    .unwrap_or_else(|| "usage unavailable".to_string());
                if empty_response_retries < DEFAULT_EMPTY_RESPONSE_RETRIES {
                    empty_response_retries += 1;
                    yield AgentEvent::Error {
                        message: format!(
                            "Empty assistant response from provider (finish_reason={finish_reason}, {usage}); retrying once"
                        ),
                    };
                    continue;
                }
                yield AgentEvent::Error {
                    message: format!(
                        "Empty assistant response from provider (finish_reason={finish_reason}, {usage})"
                    ),
                };
                return;
            }
            empty_response_retries = 0;
            if let Some(usage) = response_usage.clone() {
                yield AgentEvent::Usage {
                    usage,
                    generation_id: Some(response.id.clone()),
                    timing: crate::agent::types::ProviderCallTiming {
                        // A non-streaming response has no observable earlier chunk.
                        time_to_first_chunk_ms: None,
                        time_to_first_output_ms: Some(provider_call_started.elapsed().as_millis() as u64),
                        total_duration_ms: provider_call_started.elapsed().as_millis() as u64,
                    },
                };
            }
            messages.push(Message::Assistant(assistant_msg.clone()));
            yield AgentEvent::AssistantMessage {
                message: assistant_msg.clone(),
                finish_reason: choice.finish_reason.clone(),
            };
            last_assistant_content = assistant_msg.content.clone();

            let tool_calls = match tool_calls {
                Some(tcs) => tcs,
                _ => {
                    if options.plan_mode {
                        if let Some(c) = last_assistant_content {
                            yield AgentEvent::PlanComplete { plan: c };
                        }
                    }
                    return;
                }
            };

            let parallel_results = if options.permission_checker.is_none()
                && options.hooks_runner.is_none()
            {
                let cap = options.parallel_tool_calls.unwrap_or(1);
                if cap <= 1 {
                    None
                } else {
                    let peak = options.parallelism_observed.clone().unwrap_or_default();
                    Some(execute_bounded(&registry, &tool_calls, cap, options.signal.clone(), &peak).await)
                }
            } else {
                None
            };

            for call in &tool_calls {
                if aborted(&options.signal) { return; }

                if !tools.iter().any(|tool| tool.function.name == call.function.name) {
                    let reason = "Tool is not available in this phase".to_string();
                    messages.push(Message::Tool(ToolMessage {
                        tool_call_id: call.id.clone(),
                        content: format!("Error: {reason}"),
                    }));
                    yield AgentEvent::PermissionDenied {
                        name: call.function.name.clone(),
                        call: call.clone(),
                        reason,
                    };
                    continue;
                }

                if let Some(checker) = &options.permission_checker {
                    let outcome = check_permission(checker, &options.permission_resolver, call).await;
                    let denied = outcome.tool_message.is_some();
                    if let Some(tm) = outcome.tool_message {
                        messages.push(Message::Tool(tm));
                    }
                    for ev in outcome.events {
                        yield ev;
                    }
                    if denied {
                        continue;
                    }
                }

                // Pre-tool hooks
                if let Some(runner) = &options.hooks_runner {
                    let ctx = HookContext {
                        tool_name: Some(call.function.name.clone()),
                        tool_args: Some(call.function.arguments.clone()),
                        ..Default::default()
                    };
                    let results = runner.run(HookEvent::PreTool, ctx).await;
                    if let Some(blocked) = results.iter().find(|r| r.blocked) {
                        messages.push(Message::Tool(ToolMessage {
                            tool_call_id: call.id.clone(),
                            content: format!(
                                "Error: Blocked by hook — {}",
                                blocked.reason.as_deref().unwrap_or("hook rejected")
                            ),
                        }));
                        continue;
                    }
                }

                yield AgentEvent::ToolStart { name: call.function.name.clone(), call: call.clone() };
                let exec_opts = ExecOptions { signal: options.signal.clone() };
                let result = if let Some(results) = &parallel_results {
                    if is_parallel_safe(call) {
                        bound_tool_result_for_history(results.get(&call.id).cloned().unwrap_or_else(|| "Error: parallel tool execution did not return a result".into()))
                    } else {
                        bound_tool_result_for_history(registry.execute(&call.function.name, &call.function.arguments, exec_opts).await)
                    }
                } else {
                    bound_tool_result_for_history(registry.execute(&call.function.name, &call.function.arguments, exec_opts).await)
                };
                let result_index = messages.len();
                messages.push(Message::Tool(ToolMessage {
                    tool_call_id: call.id.clone(),
                    content: result.clone(),
                }));
                yield AgentEvent::ToolEnd {
                    name: call.function.name.clone(),
                    result: result.clone(),
                    call: call.clone(),
                };

                let mut final_result = result.clone();
                if let Some(runner) = &options.hooks_runner {
                    let ctx = HookContext {
                        tool_name: Some(call.function.name.clone()),
                        tool_args: Some(call.function.arguments.clone()),
                        tool_result: Some(result.clone()),
                        ..Default::default()
                    };
                    let results = runner.run(HookEvent::PostTool, ctx).await;
                    let feedback: Vec<&str> = results
                        .iter()
                        .filter_map(|r| r.feedback.as_deref())
                        .filter(|s| !s.is_empty())
                        .collect();
                    if !feedback.is_empty() {
                        final_result = format!("{result}\n\n[hook feedback] {}", feedback.join("\n"));
                    }
                }
                messages[result_index] = Message::Tool(ToolMessage {
                    tool_call_id: call.id.clone(),
                    content: bound_tool_result_for_history(final_result),
                });
            }

            let hash = hash_tool_calls(&tool_calls);
            recent_hashes.push(hash);
            if recent_hashes.len() as u32 > doom_threshold {
                recent_hashes.remove(0);
            }
            if is_doom_loop(&recent_hashes, doom_threshold) {
                yield AgentEvent::LoopDetected { count: doom_threshold };
                return;
            }
        }

        yield AgentEvent::Error {
            message: format!("Max iterations ({max_iterations}) reached — possible infinite loop"),
        };
    })
}

pub fn run_agent_loop_streaming<'a>(
    provider: Arc<dyn Provider>,
    registry: ToolRegistry,
    messages: &'a mut Vec<Message>,
    options: AgentLoopOptions,
) -> Pin<Box<dyn Stream<Item = AgentEvent> + Send + 'a>> {
    Box::pin(stream! {
        crate::session::history::recover_interrupted_tools(messages);
        let recovery = crate::session::history::HistoryRecovery(messages);
        let messages = &mut *recovery.0;
        let max_iterations = options.max_iterations.unwrap_or(DEFAULT_MAX_ITERATIONS);
        let doom_threshold = options.doom_loop_threshold.unwrap_or(DEFAULT_DOOM_LOOP_THRESHOLD);
        let mut tools = registry.definitions();
        if let Some(filter) = &options.tool_filter {
            tools = filter(&tools);
        }
        let mut recent_hashes: Vec<String> = Vec::new();
        let mut empty_response_retries = 0;
        let overrides = options.request_overrides.clone().unwrap_or(json!({}));

        #[allow(unused_assignments)]
        let mut last_assistant_content: Option<String> = None;

        for _iteration in 0..max_iterations {
            if aborted(&options.signal) { return; }

            let messages_clone = messages.clone();
            let tools_clone = if tools.is_empty() { None } else { Some(tools.clone()) };
            let provider_call_started = std::time::Instant::now();
            let mut chunk_stream = provider.stream(messages_clone, tools_clone, overrides.clone());

            let mut content_parts = String::new();
            let mut assembled: HashMap<u32, (String, String, String)> = HashMap::new(); // index → (id, name, args)
            let mut stream_usage = None;
            let mut finish_reasons: Vec<String> = Vec::new();
            let mut last_routed_model: Option<String> = None;
            let mut last_upstream_provider: Option<String> = None;
            let mut usage_generation_id: Option<String> = None;
            let mut time_to_first_chunk_ms: Option<u64> = None;
            let mut time_to_first_output_ms: Option<u64> = None;

            loop {
                let chunk_res = match &options.signal {
                    Some(token) => {
                        tokio::select! {
                            _ = token.cancelled() => return,
                            next = chunk_stream.next() => next,
                        }
                    }
                    None => chunk_stream.next().await,
                };
                let chunk_res = match chunk_res {
                    Some(c) => c,
                    None => break,
                };
                let chunk = match chunk_res {
                    Ok(c) => c,
                    Err(e) => {
                        if let Some(failure) = e.downcast_ref::<ProviderFailure>() {
                            yield AgentEvent::ProviderError {
                                message: failure.message.clone(),
                                telemetry: failure.telemetry.clone(),
                                debug_detail: failure.debug_detail.clone(),
                            };
                        } else {
                            yield AgentEvent::Error { message: e.to_string() };
                        }
                        return;
                    }
                };
                time_to_first_chunk_ms.get_or_insert_with(|| {
                    provider_call_started.elapsed().as_millis() as u64
                });
                if let Some(model) = chunk.model.clone() {
                    if last_routed_model.as_deref() != Some(model.as_str()) {
                        last_routed_model = Some(model.clone());
                        yield AgentEvent::RoutedModel { model };
                    }
                }
                if let Some(provider) = chunk.provider.clone().or_else(|| {
                    chunk
                        .openrouter_metadata
                        .as_ref()
                        .and_then(|metadata| metadata.selected_provider().map(str::to_string))
                }) {
                    if last_upstream_provider.as_deref() != Some(provider.as_str()) {
                        last_upstream_provider = Some(provider.clone());
                        yield AgentEvent::UpstreamProvider { provider };
                    }
                }
                // OpenAI-compatible gateways (including Straitly) commonly
                // send usage in a final chunk with an empty `choices` array.
                // Record it before skipping chunks that carry no delta.
                if let Some(u) = chunk.usage {
                    debug("agent", "usage chunk received");
                    usage_generation_id = Some(chunk.id.clone());
                    stream_usage = Some(u);
                }
                let choice = match chunk.choices.into_iter().next() {
                    Some(c) => c,
                    None => continue,
                };
                if let Some(reason) = choice.finish_reason.clone() {
                    finish_reasons.push(reason);
                }
                if let Some(text) = choice.delta.content.clone() {
                    time_to_first_output_ms.get_or_insert_with(|| {
                        provider_call_started.elapsed().as_millis() as u64
                    });
                    yield AgentEvent::ContentDelta { text: text.clone() };
                    content_parts.push_str(&text);
                }
                if let Some(tcs) = choice.delta.tool_calls {
                    if !tcs.is_empty() {
                        time_to_first_output_ms.get_or_insert_with(|| {
                            provider_call_started.elapsed().as_millis() as u64
                        });
                    }
                    for tc in tcs {
                        let entry = assembled.entry(tc.index).or_insert_with(|| (String::new(), String::new(), String::new()));
                        if let Some(id) = tc.id {
                            entry.0 = id;
                        }
                        if let Some(func) = tc.function {
                            if let Some(name) = func.name {
                                entry.1.push_str(&name);
                            }
                            if let Some(args) = func.arguments {
                                entry.2.push_str(&args);
                            }
                        }
                    }
                }
            }
            if aborted(&options.signal) { return; }

            let mut indices: Vec<u32> = assembled.keys().copied().collect();
            indices.sort();
            let tool_calls: Vec<ToolCall> = indices
                .into_iter()
                .map(|i| {
                    let (id, name, args) = assembled.get(&i).cloned().unwrap_or_default();
                    ToolCall { id, kind: ToolCallKind::Function, function: FunctionCall { name, arguments: args } }
                })
                .collect();

            let assistant_msg = AssistantMessage {
                content: if content_parts.is_empty() { None } else { Some(content_parts) },
                tool_calls: if tool_calls.is_empty() {
                    None
                } else {
                    Some(tool_calls_for_provider_history(&tool_calls))
                },
            };
            if assistant_msg
                .content
                .as_deref()
                .is_none_or(|c| c.trim().is_empty())
                && assistant_msg.tool_calls.is_none()
            {
                let finish_reason = if finish_reasons.is_empty() {
                    "unknown".to_string()
                } else {
                    finish_reasons.join(",")
                };
                let usage = stream_usage
                    .as_ref()
                    .map(|u| format!(
                        "prompt_tokens={}, completion_tokens={}, total_tokens={}",
                        u.prompt_tokens, u.completion_tokens, u.total_tokens
                    ))
                    .unwrap_or_else(|| "usage unavailable".to_string());
                if empty_response_retries < DEFAULT_EMPTY_RESPONSE_RETRIES {
                    empty_response_retries += 1;
                    yield AgentEvent::Error {
                        message: format!(
                            "Empty assistant response from provider (finish_reason={finish_reason}, {usage}); retrying once"
                        ),
                    };
                    continue;
                }
                yield AgentEvent::Error {
                    message: format!(
                        "Empty assistant response from provider (finish_reason={finish_reason}, {usage})"
                    ),
                };
                return;
            }
            empty_response_retries = 0;
            messages.push(Message::Assistant(assistant_msg.clone()));
            yield AgentEvent::AssistantMessage {
                message: assistant_msg.clone(),
                finish_reason: if finish_reasons.is_empty() {
                    None
                } else {
                    Some(finish_reasons.join(","))
                },
            };
            if let Some(u) = stream_usage.take() {
                yield AgentEvent::Usage {
                    usage: u,
                    generation_id: usage_generation_id.clone(),
                    timing: crate::agent::types::ProviderCallTiming {
                        time_to_first_chunk_ms,
                        time_to_first_output_ms,
                        total_duration_ms: provider_call_started.elapsed().as_millis() as u64,
                    },
                };
            }
            last_assistant_content = assistant_msg.content.clone();

            if tool_calls.is_empty() {
                if options.plan_mode {
                    if let Some(c) = last_assistant_content {
                        yield AgentEvent::PlanComplete { plan: c };
                    }
                }
                return;
            }

            let parallel_results = if options.permission_checker.is_none()
                && options.hooks_runner.is_none()
            {
                let cap = options.parallel_tool_calls.unwrap_or(1);
                if cap <= 1 {
                    None
                } else {
                    let peak = options.parallelism_observed.clone().unwrap_or_default();
                    Some(execute_bounded(&registry, &tool_calls, cap, options.signal.clone(), &peak).await)
                }
            } else {
                None
            };

            // Same per-tool-call permission/hooks/execute flow as non-streaming
            for call in &tool_calls {
                if aborted(&options.signal) { return; }

                if !tools.iter().any(|tool| tool.function.name == call.function.name) {
                    let reason = "Tool is not available in this phase".to_string();
                    messages.push(Message::Tool(ToolMessage {
                        tool_call_id: call.id.clone(),
                        content: format!("Error: {reason}"),
                    }));
                    yield AgentEvent::PermissionDenied {
                        name: call.function.name.clone(),
                        call: call.clone(),
                        reason,
                    };
                    continue;
                }

                if let Some(checker) = &options.permission_checker {
                    let outcome = check_permission(checker, &options.permission_resolver, call).await;
                    let denied = outcome.tool_message.is_some();
                    if let Some(tm) = outcome.tool_message {
                        messages.push(Message::Tool(tm));
                    }
                    for ev in outcome.events {
                        yield ev;
                    }
                    if denied {
                        continue;
                    }
                }
                if let Some(runner) = &options.hooks_runner {
                    let ctx = HookContext {
                        tool_name: Some(call.function.name.clone()),
                        tool_args: Some(call.function.arguments.clone()),
                        ..Default::default()
                    };
                    let results = runner.run(HookEvent::PreTool, ctx).await;
                    if let Some(blocked) = results.iter().find(|r| r.blocked) {
                        messages.push(Message::Tool(ToolMessage {
                            tool_call_id: call.id.clone(),
                            content: format!(
                                "Error: Blocked by hook — {}",
                                blocked.reason.as_deref().unwrap_or("hook rejected")
                            ),
                        }));
                        continue;
                    }
                }
                yield AgentEvent::ToolStart { name: call.function.name.clone(), call: call.clone() };
                let exec_opts = ExecOptions { signal: options.signal.clone() };
                let result = if let Some(results) = &parallel_results {
                    if is_parallel_safe(call) {
                        bound_tool_result_for_history(results.get(&call.id).cloned().unwrap_or_else(|| "Error: parallel tool execution did not return a result".into()))
                    } else {
                        bound_tool_result_for_history(registry.execute(&call.function.name, &call.function.arguments, exec_opts).await)
                    }
                } else {
                    bound_tool_result_for_history(registry.execute(&call.function.name, &call.function.arguments, exec_opts).await)
                };
                let result_index = messages.len();
                messages.push(Message::Tool(ToolMessage {
                    tool_call_id: call.id.clone(),
                    content: result.clone(),
                }));
                yield AgentEvent::ToolEnd {
                    name: call.function.name.clone(),
                    result: result.clone(),
                    call: call.clone(),
                };

                let mut final_result = result.clone();
                if let Some(runner) = &options.hooks_runner {
                    let ctx = HookContext {
                        tool_name: Some(call.function.name.clone()),
                        tool_args: Some(call.function.arguments.clone()),
                        tool_result: Some(result.clone()),
                        ..Default::default()
                    };
                    let results = runner.run(HookEvent::PostTool, ctx).await;
                    let feedback: Vec<&str> = results
                        .iter()
                        .filter_map(|r| r.feedback.as_deref())
                        .filter(|s| !s.is_empty())
                        .collect();
                    if !feedback.is_empty() {
                        final_result = format!("{result}\n\n[hook feedback] {}", feedback.join("\n"));
                    }
                }
                messages[result_index] = Message::Tool(ToolMessage {
                    tool_call_id: call.id.clone(),
                    content: bound_tool_result_for_history(final_result),
                });
            }

            let hash = hash_tool_calls(&tool_calls);
            recent_hashes.push(hash);
            if recent_hashes.len() as u32 > doom_threshold {
                recent_hashes.remove(0);
            }
            if is_doom_loop(&recent_hashes, doom_threshold) {
                yield AgentEvent::LoopDetected { count: doom_threshold };
                return;
            }
        }

        yield AgentEvent::Error {
            message: format!("Max iterations ({max_iterations}) reached — possible infinite loop"),
        };
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool_call(arguments: &str) -> ToolCall {
        ToolCall {
            id: "call_1".into(),
            kind: ToolCallKind::Function,
            function: FunctionCall {
                name: "read_file".into(),
                arguments: arguments.into(),
            },
        }
    }

    #[test]
    fn provider_history_sanitizes_malformed_tool_arguments() {
        let calls = tool_calls_for_provider_history(&[tool_call(r#"{"path":"unterminated}"#)]);
        assert_eq!(calls[0].function.arguments, "{}");
    }

    #[test]
    fn provider_history_preserves_valid_object_arguments() {
        let calls = tool_calls_for_provider_history(&[tool_call(r#"{"path":"README.md"}"#)]);
        assert_eq!(calls[0].function.arguments, r#"{"path":"README.md"}"#);
    }

    #[test]
    fn oversized_tool_results_are_bounded_before_history_replay() {
        let result = bound_tool_result_for_history("x".repeat(MAX_TOOL_RESULT_BYTES + 10));
        assert!(result.contains("tool output truncated"));
        assert!(result.len() < MAX_TOOL_RESULT_BYTES + 200);
    }
}
