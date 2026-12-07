//! Core agent loop. Two variants: streaming and non-streaming. Both append to
//! `messages` in place, yield events, and stop on text-only response, error,
//! cancellation, doom loop, or max-iterations.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::context::PromptPrefixTracker;
use crate::failure::TurnFailure;
use crate::session::artifacts::{ArtifactStore, INLINE_TOOL_OUTPUT_BYTES};
use crate::session::turn::TurnJournal;
use crate::tools::mutation::FileMutation;
use async_stream::try_stream;
use futures::StreamExt;
use futures::{stream::SelectAll, Stream};
use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio::sync::{mpsc, Semaphore};
use tokio_util::sync::CancellationToken;

use super::types::AgentEvent;
use crate::debug::debug;
use crate::hooks::runner::HooksRunner;
use crate::hooks::types::{HookContext, HookEvent};
use crate::permissions::checker::{Decision, PermissionChecker, PermissionDecision};
use crate::provider::observation::{cache_tokens, safe_label, CallOutcome, ProviderCall};
use crate::provider::types::Provider;
use crate::provider::types::{
    ProviderFailureKind, StreamInterruption, StreamPhase, TransportObserver,
};
use crate::session::history::interrupted_tool_result;
use crate::session::history::PartialAssistant;
use crate::tools::subagent_event::SubagentLifecycleEvent;
use crate::tools::types::{ExecOptions, ToolConcurrency};
use crate::tools::{
    registry::{PreparedTools, ToolRegistry},
    scheduler,
};
use crate::types::{
    AssistantMessage, FunctionCall, Message, ToolCall, ToolCallKind, ToolDefinition, ToolMessage,
};

const DEFAULT_MAX_ITERATIONS: u32 = 20;
const DEFAULT_DOOM_LOOP_THRESHOLD: u32 = 3;
fn present_tool_output(result: &str, store: Option<&ArtifactStore>) -> String {
    if result.len() <= INLINE_TOOL_OUTPUT_BYTES {
        return result.to_owned();
    }
    let Some(store) = store else {
        // Standalone loops have no durable artifact owner.
        return result.to_owned();
    };
    match store.spill(result) {
        Ok(preview) => preview,
        Err(error) => format!("Error: could not save tool output artifact: {error}\n\n{result}"),
    }
}
const DEFAULT_EMPTY_RESPONSE_RETRIES: u32 = 1;

/// Returned by the permission resolver callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionResponse {
    Allow,
    Always,
    Deny { guidance: Option<String> },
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
pub type AgentTurnStream<'a> =
    Pin<Box<dyn Stream<Item = Result<AgentEvent, TurnFailure>> + Send + 'a>>;

#[derive(Default, Clone)]
pub struct AgentLoopOptions {
    pub prompt_prefix: Option<Arc<PromptPrefixTracker>>,
    pub max_iterations: Option<u32>,
    pub doom_loop_threshold: Option<u32>,
    pub request_overrides: Option<Value>,
    pub permission_checker: Option<Arc<Mutex<PermissionChecker>>>,
    pub permission_resolver: Option<PermissionResolver>,
    pub interactive_permission_floor: bool,
    pub tool_filter: Option<ToolFilter>,
    pub plan_mode: bool,
    pub signal: Option<CancellationToken>,
    pub hooks_runner: Option<Arc<HooksRunner>>,
    pub delegation_depth: u32,
    pub parallel_tool_calls: Option<usize>,
    pub tool_artifacts: Option<ArtifactStore>,
}

fn effective_tools(registry: &ToolRegistry, filter: Option<&ToolFilter>) -> Arc<PreparedTools> {
    let tools = registry.prepared_definitions();
    match filter {
        Some(filter) => Arc::new(PreparedTools::new(filter(tools.as_slice()))),
        None => tools,
    }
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
    denial: Option<PermissionDenial>,
}

#[derive(serde::Serialize)]
struct PermissionDenial {
    reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    guidance: Option<String>,
}

impl PermissionDenial {
    fn new(reason: String, guidance: Option<String>) -> Self {
        Self {
            reason: crate::secret_io::redact(reason),
            guidance: guidance
                .filter(|text| !text.trim().is_empty())
                .map(crate::secret_io::redact),
        }
    }

    fn into_tool_result(self) -> String {
        let mut content = format!("Error: Permission denied — {}", self.reason);
        if let Some(guidance) = self.guidance {
            content.push_str("\n\nUser guidance:\n");
            content.push_str(&guidance);
        }
        content
    }
}

fn classify_permission(
    checker: &PermissionChecker,
    interactive: bool,
    tool: &str,
    args: Option<&Value>,
) -> PermissionDecision {
    if interactive {
        checker.check_interactive(tool, args)
    } else {
        checker.check(tool, args)
    }
}

async fn check_permission(
    checker: &Arc<Mutex<PermissionChecker>>,
    options: &AgentLoopOptions,
    call: &ToolCall,
    approved_in_wave: bool,
) -> PermissionOutcome {
    let args = serde_json::from_str::<Value>(&call.function.arguments).ok();
    let interactive = options.permission_resolver.is_some() || options.interactive_permission_floor;
    let initial = if approved_in_wave {
        // Classification for a concurrent wave has already allowed this call.
        PermissionDecision {
            decision: Decision::Allow,
            reason: None,
        }
    } else {
        classify_permission(
            &checker.lock(),
            interactive,
            &call.function.name,
            args.as_ref(),
        )
    };
    let decision = initial.decision;
    let mut outcome = resolve_permission(
        checker,
        &options.permission_resolver,
        call,
        initial,
        args.as_ref(),
    )
    .await;
    if interactive {
        let mut guard = checker.lock();
        if let Some(path) = guard.interactive_session_file.clone() {
            let mut marker = serde_json::json!({
                "type": "interactive_policy_decision",
                "timestamp": chrono::Utc::now().to_rfc3339(),
                "call_id": call.id,
                "category": crate::permissions::interactive::classify(&call.function.name, args.as_ref()),
                "policy_decision": format!("{decision:?}").to_lowercase(),
                "outcome": if outcome.denial.is_some() { "deny" } else { "allow" },
                "scope": "tool_for_session",
                "session_approval": guard.has_action_approval(&call.function.name, args.as_ref()),
                "rule": guard.interactive_rule_id(&call.function.name, args.as_ref()),
            });
            if let Some(denial) = &outcome.denial {
                marker["denial"] = serde_json::json!(denial);
            }
            // An approved action must not start if its audit record cannot be saved.
            if let Err(error) = crate::session::jsonl::append_context_marker(&path, &marker) {
                guard.revoke_action_approval(&call.function.name, args.as_ref());
                let audit_error = crate::secret_io::redact(format!(
                    "Could not persist interactive policy decision: {error}"
                ));
                if let Some(denial) = &mut outcome.denial {
                    denial.reason.push_str(". ");
                    denial.reason.push_str(&audit_error);
                } else {
                    outcome.denial = Some(PermissionDenial::new(audit_error, None));
                }
            }
        }
    }
    outcome
}

async fn resolve_permission(
    checker: &Arc<Mutex<PermissionChecker>>,
    resolver: &Option<PermissionResolver>,
    call: &ToolCall,
    result: PermissionDecision,
    args: Option<&Value>,
) -> PermissionOutcome {
    let tool_name = &call.function.name;
    let mut events = Vec::new();
    let denial = match result.decision {
        Decision::Allow => None,
        Decision::Deny => Some(PermissionDenial::new(
            result.reason.unwrap_or_else(|| "Permission denied".into()),
            None,
        )),
        Decision::Ask => {
            let reason = result
                .reason
                .unwrap_or_else(|| format!("{tool_name} requires approval"));
            let Some(resolver) = resolver else {
                return PermissionOutcome {
                    events,
                    denial: Some(PermissionDenial::new(reason, None)),
                };
            };
            events.push(AgentEvent::PermissionRequest {
                name: tool_name.clone(),
                call: call.clone(),
                reason: Some(reason.clone()),
            });
            let response = resolver(tool_name.clone(), call.clone(), Some(reason.clone())).await;
            match response {
                PermissionResponse::Always => {
                    checker.lock().approve_action(tool_name, args);
                    None
                }
                PermissionResponse::Allow => None,
                PermissionResponse::Deny { guidance } => {
                    Some(PermissionDenial::new(reason, guidance))
                }
            }
        }
    };
    PermissionOutcome { events, denial }
}

fn aborted(signal: &Option<CancellationToken>) -> bool {
    signal.as_ref().is_some_and(|s| s.is_cancelled())
}

fn phase_allows(tools: &[ToolDefinition], call: &ToolCall) -> bool {
    tools
        .iter()
        .any(|tool| tool.function.name == call.function.name)
}

fn can_run_in_wave(
    registry: &ToolRegistry,
    tools: &[ToolDefinition],
    options: &AgentLoopOptions,
    call: &ToolCall,
) -> bool {
    if !phase_allows(tools, call) {
        return false;
    }
    let Ok(args) = serde_json::from_str::<Value>(&call.function.arguments) else {
        return false;
    };
    if !args.is_object() {
        return false;
    }
    registry
        .get(&call.function.name)
        .is_some_and(|tool| tool.can_run_concurrently(&args))
        && options.permission_checker.as_ref().is_none_or(|checker| {
            let decision = classify_permission(
                &checker.lock(),
                options.permission_resolver.is_some() || options.interactive_permission_floor,
                &call.function.name,
                Some(&args),
            );
            decision.decision == Decision::Allow
        })
}

enum CallUpdate {
    Event(Box<AgentEvent>),
    Result(String),
    AwaitingFeedback(String, Vec<FileMutation>),
    Finished(String, Vec<FileMutation>),
}

#[derive(Clone)]
enum WaveResult {
    Presented(String),
    AwaitingFeedback(String),
}

struct WaveHistory<'a> {
    messages: &'a mut Vec<Message>,
    calls: &'a [ToolCall],
    results: Vec<Option<WaveResult>>,
    store: Option<&'a ArtifactStore>,
}

impl Drop for WaveHistory<'_> {
    fn drop(&mut self) {
        for (call, result) in self.calls.iter().zip(&mut self.results) {
            let content = match result.take() {
                Some(WaveResult::Presented(content)) => content,
                Some(WaveResult::AwaitingFeedback(content)) if call.function.name == "subagent" => {
                    content
                }
                Some(WaveResult::AwaitingFeedback(content)) => {
                    present_tool_output(&content, self.store)
                }
                None => {
                    self.messages
                        .push(Message::Tool(interrupted_tool_result(call)));
                    continue;
                }
            };
            self.messages.push(Message::Tool(ToolMessage {
                tool_call_id: call.id.clone(),
                content,
            }));
        }
    }
}

fn execute_call<'a>(
    call: &'a ToolCall,
    tools: &'a [ToolDefinition],
    registry: &'a ToolRegistry,
    options: &'a AgentLoopOptions,
    permits: &'a Semaphore,
    parallel: bool,
    subagent_events: &'a mpsc::UnboundedSender<SubagentLifecycleEvent>,
) -> Pin<Box<dyn Stream<Item = CallUpdate> + Send + 'a>> {
    Box::pin(async_stream::stream! {
        let Ok(_permit) = permits.acquire().await else {
            yield CallUpdate::Result("Error: tool scheduler is closed".into());
            return;
        };
        if aborted(&options.signal) { return; }

        if !phase_allows(tools, call) {
            let reason = "Tool is not available in this phase".to_string();
            yield CallUpdate::Result(format!("Error: {reason}"));
            yield CallUpdate::Event(Box::new(AgentEvent::PermissionDenied {
                name: call.function.name.clone(),
                call: call.clone(),
                reason,
            }));
            return;
        }
        if let Some(checker) = &options.permission_checker {
            let outcome = check_permission(checker, options, call, parallel).await;
            let denial_event = if let Some(denial) = outcome.denial {
                let event = AgentEvent::PermissionDenied {
                    name: call.function.name.clone(),
                    call: call.clone(),
                    reason: denial.reason.clone(),
                };
                // Steering is user input carried by this tool result.
                yield CallUpdate::Result(denial.into_tool_result());
                Some(event)
            } else {
                None
            };
            for event in outcome.events {
                yield CallUpdate::Event(Box::new(event));
            }
            if let Some(event) = denial_event {
                yield CallUpdate::Event(Box::new(event));
                return;
            }
            if aborted(&options.signal) { return; }
        }

        if let Some(runner) = &options.hooks_runner {
            let context = HookContext {
                tool_name: Some(call.function.name.clone()),
                tool_args: Some(call.function.arguments.clone()),
                ..Default::default()
            };
            let results = runner.run(HookEvent::PreTool, context).await;
            if let Some(blocked) = results.iter().find(|result| result.blocked) {
                let reason = blocked.reason.as_deref().unwrap_or("hook rejected");
                let result = crate::secret_io::redact(format!("Error: Blocked by hook — {reason}"));
                yield CallUpdate::Result(present_tool_output(&result, options.tool_artifacts.as_ref()));
                return;
            }
        }
        if aborted(&options.signal) { return; }
        yield CallUpdate::Event(Box::new(AgentEvent::ToolStart {
            name: call.function.name.clone(),
            call: call.clone(),
        }));
        if aborted(&options.signal) { return; }

        let is_subagent = registry.get(&call.function.name).is_some_and(|tool| {
            tool.concurrency_class() == ToolConcurrency::Subagent
        });
        let (mutation_tx, mut mutation_rx) = mpsc::unbounded_channel();
        let exec_options = ExecOptions {
            signal: options.signal.clone(),
            request_overrides: options.request_overrides.clone(),
            plan_mode: options.plan_mode,
            delegation_depth: options.delegation_depth,
            permission_checker: options.permission_checker.clone(),
            interactive_permission_floor: options.permission_resolver.is_some() || options.interactive_permission_floor,
            subagent_events: is_subagent.then(|| subagent_events.clone()),
            file_mutations: Some(mutation_tx),
            tool_artifacts: options.tool_artifacts.clone(),
            phase_tools: options.tool_filter.as_ref().map(|_| {
                tools.iter().map(|tool| tool.function.name.clone()).collect()
            }),
        };
        // Keep child futures in this stream so dropping the wave synchronously
        // finalizes their lifecycle records before the terminal events are drained.
        let result = if parallel && !is_subagent {
            let registry = registry.clone();
            let call = call.clone();
            scheduler::run_parallel(async move {
                registry.execute(&call.function.name, &call.function.arguments, exec_options).await
            }).await
        } else {
            registry.execute(&call.function.name, &call.function.arguments, exec_options).await
        };
        let mut mutations = Vec::new();
        while let Ok(change) = mutation_rx.try_recv() {
            mutations.push(change);
        }
        let mut result = crate::secret_io::redact(result);

        if let Some(runner) = options.hooks_runner.as_ref().filter(|_| !aborted(&options.signal)) {
            // Keep the completed output recoverable while the hook runs.
            // The normal path presents and spills the final result only once.
            yield CallUpdate::AwaitingFeedback(result.clone(), std::mem::take(&mut mutations));
            let context = HookContext {
                tool_name: Some(call.function.name.clone()),
                tool_args: Some(call.function.arguments.clone()),
                tool_result: Some(result.clone()),
                ..Default::default()
            };
            let results = runner.run(HookEvent::PostTool, context).await;
            let feedback: Vec<_> = results.iter().filter_map(|result| {
                result.feedback.as_deref().filter(|feedback| !feedback.is_empty())
            }).collect();
            if !feedback.is_empty() {
                let feedback = format!("[hook feedback] {}", feedback.join("\n"));
                let combined = if result.len() + feedback.len() + 2 <= INLINE_TOOL_OUTPUT_BYTES {
                    format!("{result}\n\n{feedback}")
                } else {
                    let prefix = if result.trim_start().starts_with("Error:") { "Error: " } else { "" };
                    format!("{prefix}{feedback}\n\n{result}")
                };
                result = crate::secret_io::redact(combined);
            }
        }
        yield CallUpdate::Finished(
            if call.function.name == "subagent" { result } else { present_tool_output(&result, options.tool_artifacts.as_ref()) },
            mutations,
        );
    })
}

fn execute_batch<'a>(
    mut calls: &'a [ToolCall],
    tools: &'a [ToolDefinition],
    registry: &'a ToolRegistry,
    messages: &'a mut Vec<Message>,
    options: &'a AgentLoopOptions,
    mut journal: Option<&'a mut TurnJournal>,
) -> AgentTurnStream<'a> {
    Box::pin(try_stream! {
        let requested = options.parallel_tool_calls.unwrap_or(scheduler::DEFAULT_PARALLEL_TOOL_CALLS);
        let limit = requested.clamp(scheduler::DEFAULT_PARALLEL_TOOL_CALLS, scheduler::MAX_PARALLEL_TOOL_CALLS);
        if requested != limit {
            tracing::warn!(requested, limit, "tool parallelism is outside the supported range");
        }
        let permits = Semaphore::new(limit);
        while !calls.is_empty() && !aborted(&options.signal) {
            if let Some(journal) = journal.as_deref_mut() { journal.flush(messages)?; }

            let size = if limit == 1 {
                1
            } else {
                scheduler::wave_size(calls, |call| can_run_in_wave(registry, tools, options, call))
            };
            let (wave, rest) = calls.split_at(size);
            let mut history = WaveHistory {
                messages: &mut *messages, calls: wave, results: vec![None; size],
                store: options.tool_artifacts.as_ref(),
            };
            if size > 1 {
                yield AgentEvent::ToolWaveChanged { total: Some(size) };
            }
            let (subagent_tx, mut subagent_rx) = mpsc::unbounded_channel();
            let mut running: SelectAll<_> = wave.iter().enumerate().map(|(index, call)| {
                execute_call(call, tools, registry, options, &permits, size > 1, &subagent_tx)
                    .map(move |event| (index, event))
            }).collect();
            loop {
                let update = tokio::select! {
                    biased;
                    _ = async {
                        match &options.signal {
                            Some(signal) => signal.cancelled().await,
                            None => std::future::pending::<()>().await,
                        }
                    } => break,
                    Some(event) = subagent_rx.recv() => {
                        yield AgentEvent::from(event);
                        continue;
                    },
                    update = running.next() => update,
                };
                let event = match update {
                    Some((_, CallUpdate::Event(event))) => Some(*event),
                    Some((index, CallUpdate::Result(content))) => {
                        history.results[index] = Some(WaveResult::Presented(content));
                        None
                    }
                    Some((index, CallUpdate::AwaitingFeedback(content, mutations))) => {
                        history.results[index] = Some(WaveResult::AwaitingFeedback(content));
                        for change in mutations {
                            yield AgentEvent::FileMutated { call_id: wave[index].id.clone(), change };
                        }
                        None
                    }
                    Some((index, CallUpdate::Finished(result, mutations))) => {
                        history.results[index] = Some(WaveResult::Presented(result.clone()));
                        for change in mutations {
                            yield AgentEvent::FileMutated { call_id: wave[index].id.clone(), change };
                        }
                        Some(AgentEvent::ToolEnd {
                            name: wave[index].function.name.clone(),
                            result,
                            call: wave[index].clone(),
                        })
                    }
                    None => break,
                };
                // A child can emit lifecycle events on the same poll that
                // produces its tool result. Forward those events first.
                while let Ok(event) = subagent_rx.try_recv() {
                    yield AgentEvent::from(event);
                }
                if let Some(event) = event {
                    yield event;
                }
            }
            drop(running);
            drop(history);
            while let Ok(event) = subagent_rx.try_recv() {
                yield AgentEvent::from(event);
            }
            if size > 1 {
                yield AgentEvent::ToolWaveChanged { total: None };
            }
            calls = rest;
        }
        messages.extend(calls.iter().map(|call| Message::Tool(interrupted_tool_result(call))));
        if let Some(journal) = journal { journal.flush(messages)?; }
    })
}

pub fn run_agent_loop<'a>(
    provider: Arc<dyn Provider>,
    registry: ToolRegistry,
    messages: &'a mut Vec<Message>,
    options: AgentLoopOptions,
) -> Pin<Box<dyn Stream<Item = AgentEvent> + Send + 'a>> {
    Box::pin(
        run_agent_loop_typed(provider, registry, messages, options)
            .map(|event| event.unwrap_or_else(AgentEvent::from)),
    )
}

pub fn run_agent_loop_typed<'a>(
    provider: Arc<dyn Provider>,
    registry: ToolRegistry,
    messages: &'a mut Vec<Message>,
    options: AgentLoopOptions,
) -> AgentTurnStream<'a> {
    Box::pin(try_stream! {
        crate::session::history::recover_interrupted_tools(messages);
        let recovery = crate::session::history::HistoryRecovery(messages);
        let messages = &mut *recovery.0;
        let max_iterations = options.max_iterations.unwrap_or(DEFAULT_MAX_ITERATIONS);
        let doom_threshold = options.doom_loop_threshold.unwrap_or(DEFAULT_DOOM_LOOP_THRESHOLD);
        let tools = effective_tools(&registry, options.tool_filter.as_ref());
        let mut recent_hashes: Vec<String> = Vec::new();
        let mut empty_response_retries = 0;
        let overrides = options.request_overrides.clone().unwrap_or(json!({}));

        #[allow(unused_assignments)]
        let mut last_assistant_content: Option<String> = None;

        for iteration in 0..max_iterations {
            if aborted(&options.signal) { return; }

            if let Some(prefix) = options.prompt_prefix.as_ref().filter(|_| iteration == 0) {
                prefix.observe(messages, &tools).map_err(|e| TurnFailure::Provider(e.to_string()))?;
            }
            let provider_call_started = std::time::Instant::now();
            let response = provider.send_prepared(messages, &tools, &overrides).await
                .map_err(TurnFailure::from_provider)?;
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
            let choice = response.choices.into_iter().next()
                .ok_or_else(|| TurnFailure::Provider("No choice in response".into()))?;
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
                Err::<(), _>(TurnFailure::Provider(format!(
                    "Empty assistant response from provider (finish_reason={finish_reason}, {usage})"
                )))?;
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

            {
                let mut batch = execute_batch(&tool_calls, tools.as_slice(), &registry, messages, &options, None);
                while let Some(event) = batch.next().await {
                    let event = event?;
                    yield event;
                }
            }
            if aborted(&options.signal) { return; }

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

        Err::<(), _>(TurnFailure::IterationLimit(max_iterations))?;
    })
}

pub fn run_agent_loop_streaming<'a>(
    provider: Arc<dyn Provider>,
    registry: ToolRegistry,
    messages: &'a mut Vec<Message>,
    options: AgentLoopOptions,
) -> Pin<Box<dyn Stream<Item = AgentEvent> + Send + 'a>> {
    Box::pin(
        run_agent_loop_streaming_typed(provider, registry, messages, options, None)
            .map(|event| event.unwrap_or_else(AgentEvent::from)),
    )
}

pub(crate) fn run_agent_loop_streaming_typed<'a>(
    provider: Arc<dyn Provider>,
    registry: ToolRegistry,
    messages: &'a mut Vec<Message>,
    options: AgentLoopOptions,
    mut journal: Option<&'a mut TurnJournal>,
) -> AgentTurnStream<'a> {
    Box::pin(try_stream! {
        crate::session::history::recover_interrupted_tools(messages);
        let recovery = crate::session::history::HistoryRecovery(messages);
        let messages = &mut *recovery.0;
        let max_iterations = options.max_iterations.unwrap_or(DEFAULT_MAX_ITERATIONS);
        let doom_threshold = options.doom_loop_threshold.unwrap_or(DEFAULT_DOOM_LOOP_THRESHOLD);
        let tools = effective_tools(&registry, options.tool_filter.as_ref());
        let mut recent_hashes: Vec<String> = Vec::new();
        let mut empty_response_retries = 0;
        let overrides = options.request_overrides.clone().unwrap_or(json!({}));

        #[allow(unused_assignments)]
        let mut last_assistant_content: Option<String> = None;

        for iteration in 0..max_iterations {
            if aborted(&options.signal) { return; }

            if let Some(prefix) = options.prompt_prefix.as_ref().filter(|_| iteration == 0) {
                prefix.observe(messages, &tools).map_err(|e| TurnFailure::Provider(e.to_string()))?;
            }
            let provider_call_started = tokio::time::Instant::now();
            let identity = journal.as_deref().and_then(TurnJournal::provider);
            let observer = TransportObserver::default();
            let mut chunk_stream = provider.stream_prepared(
                messages, &tools, &overrides, identity.is_some().then(|| observer.clone())
            );

            let mut partial = PartialAssistant::new(messages);
            let mut tool_progress = false;
            let mut assembled: HashMap<u32, (String, String, String)> = HashMap::new(); // index → (id, name, args)
            let mut stream_usage = None;
            let mut finish_reasons: Vec<String> = Vec::new();
            let mut last_routed_model: Option<String> = None;
            let mut last_upstream_provider: Option<String> = None;
            let mut usage_generation_id: Option<String> = None;
            let mut observed_generation_id: Option<String> = None;
            let mut time_to_first_chunk_ms: Option<u64> = None;
            let mut time_to_first_output_ms: Option<u64> = None;

            let end = loop {
                let chunk_res = match &options.signal {
                    Some(token) => {
                        tokio::select! {
                            biased;
                            _ = token.cancelled() => break None,
                            next = chunk_stream.next() => next,
                        }
                    }
                    None => chunk_stream.next().await,
                };
                let chunk = match chunk_res {
                    Some(Ok(chunk)) => chunk,
                    Some(Err(error)) => break Some(Err(TurnFailure::from_provider(error))),
                    None => break Some(Ok(())),
                };
                let elapsed_ms = provider_call_started.elapsed().as_millis() as u64;
                time_to_first_chunk_ms.get_or_insert(elapsed_ms);
                if identity.is_some() {
                    if let Some(id) = safe_label(Some(&chunk.id), false) {
                        observed_generation_id = Some(id);
                    }
                }
                if chunk.choices.first().is_some_and(|choice| {
                    choice.delta.content.as_ref().is_some_and(|text| !text.is_empty())
                        || choice.delta.tool_calls.as_ref().is_some_and(|calls| {
                            calls.iter().any(|call| {
                                call.function.as_ref().is_some_and(|function| {
                                    function.name.as_ref().is_some_and(|name| !name.is_empty())
                                        || function.arguments.as_ref().is_some_and(|args| !args.is_empty())
                                })
                            })
                        })
                }) {
                    time_to_first_output_ms.get_or_insert(elapsed_ms);
                }
                let model = if identity.is_some() {
                    safe_label(chunk.model.as_deref(), true)
                } else {
                    chunk.model.clone()
                };
                if let Some(model) = model {
                    if last_routed_model.as_deref() != Some(model.as_str()) {
                        last_routed_model = Some(model.clone());
                        if let Some(journal) = journal.as_deref_mut() { journal.routed(&model); }
                        yield AgentEvent::RoutedModel { model };
                    }
                }
                let upstream = chunk.provider.clone().or_else(|| {
                    chunk
                        .openrouter_metadata
                        .as_ref()
                        .and_then(|metadata| metadata.selected_provider().map(str::to_string))
                });
                let upstream = if identity.is_some() {
                    safe_label(upstream.as_deref(), true)
                } else {
                    upstream
                };
                if let Some(provider) = upstream {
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
                    partial.text.push_str(&text);
                    yield AgentEvent::ContentDelta { text: text.clone() };
                }
                if let Some(tcs) = choice.delta.tool_calls {
                    tool_progress |= !tcs.is_empty();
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
            };
            let total_duration_ms = provider_call_started.elapsed().as_millis() as u64;
            drop(chunk_stream);
            let transport = observer.lock().clone();
            let progress_escaped = transport.progress_escaped || !partial.text.is_empty() || tool_progress;
            let empty = partial.text.trim().is_empty() && assembled.is_empty();
            let completed = matches!(&end, Some(Ok(())));
            if !completed {
                partial.commit();
                if let Some(journal) = journal.as_deref_mut() { journal.flush(partial.messages())?; }
            }
            if let (Some((router, configured_model)), Some(journal)) = (identity, journal.as_deref_mut()) {
                let (prompt_tokens, cached_tokens, uncached_tokens) = cache_tokens(stream_usage.as_ref());
                let mut call = ProviderCall {
                    interruption: None,
                    turn_id: String::new(),
                    call_index: 0,
                    configured_provider: router.into(),
                    configured_model,
                    total_duration_ms,
                    time_to_first_chunk_ms,
                    time_to_first_output_ms,
                    retry_count: None,
                    http_status: None,
                    outcome: match &end {
                        None => CallOutcome::Cancelled,
                        Some(Ok(())) if !empty => CallOutcome::Success,
                        _ => CallOutcome::Error,
                    },
                    failure_kind: None,
                    request_id: None,
                    generation_id: None,
                    upstream_provider: safe_label(last_upstream_provider.as_deref(), true),
                    routed_model: safe_label(last_routed_model.as_deref(), true),
                    prompt_tokens,
                    cached_tokens,
                    uncached_tokens,
                };
                call.record_transport(&transport);
                if let Some(Err(TurnFailure::Upstream(failure))) = &end {
                    let facts = &failure.telemetry;
                    call.http_status = facts.status.or(call.http_status);
                    call.request_id = call.request_id.or_else(|| safe_label(facts.request_id.as_deref(), false));
                    call.generation_id = call.generation_id.or_else(|| safe_label(facts.generation_id.as_deref(), false));
                    call.upstream_provider = call.upstream_provider.or_else(|| safe_label(facts.provider.as_deref(), true));
                    call.failure_kind = facts.failure_kind;
                    call.interruption = facts.interruption.clone();
                }
                call.generation_id = call.generation_id.or(observed_generation_id);
                if call.interruption.is_none() && (end.is_none()
                    || call.failure_kind.is_some_and(ProviderFailureKind::is_stream_interruption)
                    || (matches!(&end, Some(Err(TurnFailure::Provider(_)))) && progress_escaped)) {
                    call.interruption = Some(StreamInterruption {
                        phase: transport.phase.unwrap_or_else(|| {
                            if end.is_none() && time_to_first_chunk_ms.is_none() {
                                StreamPhase::Headers
                            } else {
                                StreamPhase::StreamBody
                            }
                        }),
                        router: Some(router.into()),
                        model: call.configured_model.clone(),
                        request_id: call.request_id.clone(),
                        retry_count: call.retry_count,
                        progress_escaped,
                    });
                }
                if call.outcome == CallOutcome::Error && call.failure_kind.is_none() {
                    call.failure_kind = Some(match &end {
                        Some(Ok(())) => ProviderFailureKind::EmptySuccessBody,
                        _ if call.http_status.is_some_and(|status| status >= 400) => ProviderFailureKind::HttpError,
                        _ => ProviderFailureKind::Unknown,
                    });
                }
                journal.record_provider_call(&mut call)?;
                if call.interruption.is_some() {
                    if let Some(Err(TurnFailure::Upstream(failure))) = &end {
                        if let Some(detail) = failure.debug_detail.as_deref() {
                            journal.record_provider_diagnostic(&call, detail)?;
                        }
                    }
                }
                yield AgentEvent::ProviderCallObserved { call: Box::new(call) };
            }
            if !completed && progress_escaped {
                if let Some(usage) = stream_usage.take() {
                    yield AgentEvent::Usage {
                        usage,
                        generation_id: usage_generation_id.take(),
                        timing: crate::agent::types::ProviderCallTiming {
                            time_to_first_chunk_ms,
                            time_to_first_output_ms,
                            total_duration_ms,
                        },
                    };
                }
            }
            match end {
                Some(result) => result?,
                None => return,
            }
            if aborted(&options.signal) {
                // The provider finished, but cancellation won before dispatch.
                // Keep its text and leave the unexecuted calls out of history.
                partial.commit();
                if let Some(journal) = journal.as_deref_mut() { journal.flush(partial.messages())?; }
                return;
            }
            let content_parts = std::mem::take(&mut partial.text);
            drop(partial);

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
                if !progress_escaped && empty_response_retries < DEFAULT_EMPTY_RESPONSE_RETRIES {
                    empty_response_retries += 1;
                    yield AgentEvent::Error {
                        message: format!(
                            "Empty assistant response from provider (finish_reason={finish_reason}, {usage}); retrying once"
                        ),
                    };
                    continue;
                }
                if progress_escaped && assistant_msg.content.is_some() {
                    messages.push(Message::Assistant(assistant_msg));
                    if let Some(journal) = journal.as_deref_mut() { journal.flush(messages)?; }
                    Err::<(), _>(TurnFailure::Provider("Provider completed without a usable reply after emitting partial output. The call was not replayed.".into()))?;
                    return;
                }
                Err::<(), _>(TurnFailure::Provider(format!(
                    "Empty assistant response from provider (finish_reason={finish_reason}, {usage})"
                )))?;
                return;
            }
            empty_response_retries = 0;
            messages.push(Message::Assistant(assistant_msg.clone()));
            if let Some(journal) = journal.as_deref_mut() { journal.flush(messages)?; }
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
                        total_duration_ms,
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

            let tool_phase_started = tokio::time::Instant::now();
            let batch_result = {
                let mut batch = execute_batch(&tool_calls, tools.as_slice(), &registry, messages, &options, journal.as_deref_mut());
                let mut result = Ok(());
                while let Some(event) = batch.next().await {
                    match event {
                        Ok(event) => yield event,
                        Err(error) => {
                            result = Err(error);
                            break;
                        }
                    }
                }
                result
            };
            if let Some(journal) = journal.as_deref_mut() {
                journal.add_tool_phase(tool_phase_started.elapsed().as_millis() as u64);
            }
            batch_result?;
            if aborted(&options.signal) { return; }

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

        Err::<(), _>(TurnFailure::IterationLimit(max_iterations))?;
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

    #[tokio::test]
    async fn audit_write_failure_keeps_user_denial_and_guidance() {
        use crate::config::ApprovalMode;

        let dir = tempfile::tempdir().unwrap();
        let mut checker = PermissionChecker::new(ApprovalMode::Suggest, None, None);
        checker.interactive_session_file = Some(dir.path().to_owned());
        let checker = Arc::new(Mutex::new(checker));
        let mut call = tool_call("{}");
        call.function.name = "write_file".into();
        let options = AgentLoopOptions {
            permission_resolver: Some(Arc::new(|_, _, _| {
                Box::pin(async {
                    PermissionResponse::Deny {
                        guidance: Some("Show the patch instead.".into()),
                    }
                })
            })),
            ..Default::default()
        };
        let outcome = check_permission(&checker, &options, &call, false).await;
        let content = outcome.denial.unwrap().into_tool_result();
        assert!(content.starts_with("Error: Permission denied"));
        assert!(content.contains("Could not persist interactive policy decision:"));
        assert!(content.ends_with("\n\nUser guidance:\nShow the patch instead."));
    }

    #[tokio::test]
    async fn cancellation_flushes_later_waves_before_finishing_the_journal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let mut messages = Vec::new();
        let mut journal = TurnJournal::begin(&path, &mut messages, "Run tools".into()).unwrap();
        let input = dir.path().join("input.txt");
        std::fs::write(&input, "completed output").unwrap();
        let output = dir.path().join("output.txt");
        let first = tool_call(&json!({"file_path": input}).to_string());
        let mut second = first.clone();
        second.id = "call_2".into();
        second.function.name = "write_file".into();
        second.function.arguments =
            json!({"file_path": output, "content": "must not run"}).to_string();
        let mut third = first.clone();
        third.id = "call_3".into();
        let calls = [first, second, third];
        messages.push(Message::Assistant(AssistantMessage {
            content: None,
            tool_calls: Some(calls.to_vec()),
        }));
        let mut registry = ToolRegistry::new();
        registry.register(crate::tools::create_read_tool()).unwrap();
        registry
            .register(crate::tools::create_write_tool())
            .unwrap();
        let tools = registry.definitions();
        let signal = CancellationToken::new();
        let options = AgentLoopOptions {
            parallel_tool_calls: Some(2),
            signal: Some(signal.clone()),
            ..Default::default()
        };
        let mut batch = execute_batch(
            &calls,
            &tools,
            &registry,
            &mut messages,
            &options,
            Some(&mut journal),
        );
        let mut starts = Vec::new();
        while let Some(event) = batch.next().await {
            match event.unwrap() {
                AgentEvent::ToolStart { call, .. } => starts.push(call.id),
                AgentEvent::ToolEnd { call, .. } if call.id == "call_1" => signal.cancel(),
                _ => {}
            }
        }
        drop(batch);
        assert_eq!(starts, ["call_1"]);
        assert!(!output.exists());
        // Read raw JSONL before journal.finish or any reload can repair it.
        let raw = std::fs::read_to_string(path).unwrap();
        let results: Vec<Value> = raw
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|row| row["role"] == "tool")
            .collect();
        assert_eq!(results.len(), 3);
        assert_eq!(results[0]["tool_call_id"], "call_1");
        assert_eq!(results[0]["content"], "completed output");
        assert_eq!(results[1]["tool_call_id"], "call_2");
        assert_eq!(results[2]["tool_call_id"], "call_3");
        for interrupted in &results[1..] {
            assert!(interrupted["content"]
                .as_str()
                .unwrap()
                .contains("interrupted"));
        }
    }

    #[tokio::test]
    async fn post_tool_feedback_and_history_share_one_artifact() {
        use crate::hooks::types::{HookMode, ResolvedHookDefinition};

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("large.txt");
        let full_output = format!("{}\nartifact-tail", "界".repeat(INLINE_TOOL_OUTPUT_BYTES));
        std::fs::write(&file, &full_output).unwrap();
        let calls = [tool_call(
            &json!({"file_path":file, "full_file":true}).to_string(),
        )];
        let mut registry = ToolRegistry::new();
        registry.register(crate::tools::create_read_tool()).unwrap();
        let tools = registry.definitions();
        let artifact_dir = dir.path().join("artifacts");
        let options = AgentLoopOptions {
            tool_artifacts: Some(ArtifactStore::new(artifact_dir.clone())),
            hooks_runner: Some(Arc::new(HooksRunner::new(
                [(
                    HookEvent::PostTool,
                    vec![ResolvedHookDefinition {
                        command: "cat >/dev/null && printf post-tool-note".into(),
                        timeout: 10_000,
                        mode: HookMode::Both,
                        r#async: false,
                        matchers: None,
                    }],
                )]
                .into(),
                HookMode::Headless,
                "session".into(),
                ".".into(),
                "model".into(),
            ))),
            ..Default::default()
        };
        let mut messages = Vec::new();
        let events: Vec<_> =
            execute_batch(&calls, &tools, &registry, &mut messages, &options, None)
                .collect()
                .await;
        let presented = events
            .into_iter()
            .find_map(|event| match event.unwrap() {
                AgentEvent::ToolEnd { result, .. } => Some(result),
                _ => None,
            })
            .unwrap();
        let Some(Message::Tool(tool)) = messages.last() else {
            panic!("missing tool result")
        };
        assert_eq!(presented, tool.content);
        assert!(presented.contains("[hook feedback] post-tool-note"));
        assert!(!presented.contains("artifact-tail"));
        assert!(presented.len() <= INLINE_TOOL_OUTPUT_BYTES);
        let entries = std::fs::read_dir(artifact_dir)
            .unwrap()
            .collect::<std::io::Result<Vec<_>>>()
            .unwrap();
        let [entry] = entries.as_slice() else {
            panic!("expected one artifact, found {}", entries.len())
        };
        let name = entry.file_name();
        let id = name.to_str().unwrap().strip_suffix(".txt").unwrap();
        assert!(presented.starts_with(&format!("[tool output saved to heddle-artifact://{id} |")));
        assert_eq!(
            std::fs::read_to_string(entry.path()).unwrap(),
            format!("[hook feedback] post-tool-note\n\n{full_output}")
        );
    }

    #[test]
    fn oversized_tool_output_is_preserved_when_storage_fails() {
        let temp = tempfile::tempdir().unwrap();
        let invalid_dir = temp.path().join("already-a-file");
        std::fs::write(&invalid_dir, "").unwrap();
        let store = ArtifactStore::new(invalid_dir);
        let text = "x".repeat(INLINE_TOOL_OUTPUT_BYTES + 10);
        let result = present_tool_output(&text, Some(&store));
        assert!(result.starts_with("Error: could not save tool output artifact"));
        assert!(result.ends_with(&text));
        assert_eq!(present_tool_output(&text, None), text);
    }
}
