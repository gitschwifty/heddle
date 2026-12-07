//! Tests for the runtime facade without spawning the headless binary.

use tokio_util::sync::CancellationToken;

use heddle::config::features::Mode;
use heddle::config::loader::ApprovalMode;
use heddle::permissions::checker::PermissionChecker;
use heddle::provider::observation::CallOutcome;
use heddle::provider::types::{
    ChunkStream, Provider, ProviderFailure, ProviderFailureKind, ProviderTelemetry,
    TransportObserver,
};
use heddle::runtime::{
    HeddleRuntime, RuntimeEvent, RuntimePermissionResponse, TurnOptions, TurnStatus,
};
use heddle::session::jsonl::{load_session, CONTEXT_RESET_MARKER_TYPE, ROUTED_MODEL_MARKER_TYPE};
use heddle::session::setup::{create_session, PermissionOverrides, SessionOptions};
use heddle::types::{
    AssistantMessage, CompletionTokenDetails, Message, PromptTokenDetails, SystemMessage,
    ToolMessage, Usage, UserMessage,
};
use heddle::types::{Delta, StreamChoice, StreamChunk};
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::Duration;

mod common;
use common::mocks::{finish_chunk, text_chunk, tool_call_chunk, MockProvider};
use common::Sandbox;

fn routed_model_chunk(model: &str) -> StreamChunk {
    StreamChunk {
        model: Some(model.to_string()),
        provider: None,
        openrouter_metadata: None,
        id: "chatcmpl-test".to_string(),
        choices: vec![StreamChoice {
            index: 0,
            delta: Delta::default(),
            finish_reason: None,
        }],
        usage: None,
    }
}

fn detailed_usage_chunk() -> StreamChunk {
    StreamChunk {
        model: None,
        provider: None,
        openrouter_metadata: None,
        id: "gen-runtime-usage".to_string(),
        choices: vec![StreamChoice {
            index: 0,
            delta: Delta::default(),
            finish_reason: Some("stop".to_string()),
        }],
        usage: Some(Usage {
            prompt_tokens: 11,
            completion_tokens: 7,
            total_tokens: 18,
            cost: Some(0.0001234),
            prompt_tokens_details: Some(PromptTokenDetails {
                cached_tokens: Some(5),
                cache_write_tokens: Some(6),
            }),
            completion_tokens_details: Some(CompletionTokenDetails {
                reasoning_tokens: Some(7),
            }),
            ..Usage::default()
        }),
    }
}

struct TimedProvider {
    fail: bool,
}

struct InterruptedProvider(Vec<StreamChunk>);

#[async_trait::async_trait]
impl Provider for InterruptedProvider {
    async fn send(
        &self,
        _: &[Message],
        _: Option<&[heddle::types::ToolDefinition]>,
        _: &serde_json::Value,
    ) -> anyhow::Result<heddle::types::ChatCompletionResponse> {
        unreachable!("interactive calls stream")
    }

    fn stream(
        &self,
        _: Vec<Message>,
        _: Option<Vec<heddle::types::ToolDefinition>>,
        _: serde_json::Value,
    ) -> ChunkStream {
        let chunks = self.0.clone();
        Box::pin(async_stream::try_stream! {
            for chunk in chunks {
                yield chunk;
            }
            Err::<(), _>(anyhow::Error::new(ProviderFailure {
                message: "provider stream disconnected".into(),
                telemetry: ProviderTelemetry {
                    failure_kind: Some(ProviderFailureKind::StreamBodyDecode),
                    request_id: Some("req-disconnected".into()),
                    status: Some(200),
                    ..Default::default()
                },
                debug_detail: Some("safe mock diagnostic chain".into()),
            }))?;
        })
    }

    fn with(&self, _: serde_json::Value) -> Arc<dyn Provider> {
        Arc::new(Self(self.0.clone()))
    }
}

#[tokio::test]
async fn dropping_suspended_agent_stream_reconciles_already_visible_text() {
    use futures::StreamExt;
    use heddle::agent::{loop_::run_agent_loop_streaming, types::AgentEvent};

    let mut messages = vec![Message::User(UserMessage {
        content: "start".into(),
    })];
    let provider = Arc::new(InterruptedProvider(vec![
        text_chunk("visible before drop"),
        tool_call_chunk(0, Some("partial"), Some("write_file"), Some("{")),
        text_chunk("tail must not be polled"),
    ]));
    let mut events = run_agent_loop_streaming(
        provider,
        Default::default(),
        &mut messages,
        Default::default(),
    );
    assert!(
        matches!(events.next().await, Some(AgentEvent::ContentDelta { text }) if text == "visible before drop")
    );
    drop(events);
    assert_eq!(messages.len(), 2);
    assert!(
        matches!(&messages[1], Message::Assistant(AssistantMessage { content: Some(text), tool_calls: None }) if text == "visible before drop")
    );
}

#[tokio::test]
async fn disconnect_and_cancel_preserve_text_but_never_execute_tool_fragments() {
    for scenario in ["text_disconnect", "tool_disconnect", "cancel"] {
        let sandbox = Sandbox::new(scenario);
        std::env::set_var("OPENROUTER_API_KEY", "test-key");
        let mut session = create_session(SessionOptions {
            mode: Some(Mode::Headless),
            ..Default::default()
        })
        .await
        .unwrap();
        let fragments = if scenario == "tool_disconnect" {
            vec![tool_call_chunk(
                0,
                Some("unfinished-call"),
                Some("write_file"),
                Some(r#"{"file_path":"must-not-exist.txt","content":"unfinished"#),
            )]
        } else {
            vec![text_chunk("partial answer")]
        };
        session.provider = Arc::new(InterruptedProvider(fragments));
        let path = session.session_file.clone();
        let mut runtime = HeddleRuntime::from_session(session);
        let cancel = CancellationToken::new();
        let outcome = runtime
            .send(
                "first turn".into(),
                TurnOptions {
                    id: "first".into(),
                    cancel: cancel.clone(),
                    permission_resolver: None,
                },
                |event| {
                    if scenario == "cancel" && matches!(event, RuntimeEvent::ContentDelta { .. }) {
                        cancel.cancel();
                    }
                    assert!(!matches!(event, RuntimeEvent::ToolStarted { .. }));
                },
            )
            .await;
        assert_eq!(
            outcome.status,
            if scenario == "cancel" {
                TurnStatus::Cancelled
            } else {
                TurnStatus::Error
            }
        );
        let expected = (scenario != "tool_disconnect").then_some("partial answer");
        assert_eq!(outcome.response.as_deref(), expected);
        let details = outcome.error.unwrap().details.unwrap();
        assert_eq!(details["interruption"]["phase"], "stream_body");
        assert_eq!(details["interruption"]["progress_escaped"], true);
        if scenario != "cancel" {
            assert_eq!(details["interruption"]["request_id"], "req-disconnected");
            let diagnostic =
                std::fs::read_to_string(path.with_extension("provider-errors.jsonl")).unwrap();
            assert!(diagnostic.contains("safe mock diagnostic chain"));
        }
        assert!(!sandbox.project.join("must-not-exist.txt").exists());
        let reloaded = load_session(&path);
        assert_eq!(
            reloaded
                .iter()
                .filter(|message| matches!(message, Message::Assistant(_)))
                .count(),
            usize::from(expected.is_some())
        );
        assert!(!reloaded.iter().any(|message| matches!(
            message,
            Message::Tool(_)
                | Message::Assistant(AssistantMessage {
                    tool_calls: Some(_),
                    ..
                })
        )));

        let provider =
            MockProvider::new().push_chunks(vec![text_chunk("resumed"), finish_chunk("stop")]);
        runtime.session_mut().provider = provider.clone();
        runtime.session_mut().messages = reloaded;
        let resumed = runtime
            .send(
                "continue".into(),
                TurnOptions {
                    id: "next".into(),
                    cancel: CancellationToken::new(),
                    permission_resolver: None,
                },
                |_| {},
            )
            .await;
        assert_eq!(resumed.response.as_deref(), Some("resumed"));
        let requests = provider.stream_requests();
        let previous = requests[0].iter().find_map(|message| match message {
            Message::Assistant(assistant) => assistant.content.as_deref(),
            _ => None,
        });
        assert_eq!(previous, expected);
    }
}

#[tokio::test]
async fn disconnect_after_completed_write_keeps_its_original_result() {
    use heddle::provider::openrouter::create_openrouter_provider;
    use heddle::provider::types::{ProviderConfig, RetryConfig};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

    let sandbox = Sandbox::new("provider-interrupt-after-write");
    std::env::set_var("OPENROUTER_API_KEY", "test-key");
    let server = MockServer::start().await;
    let requests = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            let (chunk, end) = if requests.fetch_add(1, Ordering::SeqCst) == 0 {
                (json!({
                    "id": "gen-before",
                    "choices": [{"index": 0, "delta": {"tool_calls": [{
                        "index": 0, "id": "write-once",
                        "function": {"name": "write_file", "arguments": r#"{"file_path":"written.txt","content":"once"}"#}
                    }]}, "finish_reason": "tool_calls"}]
                }), "data: [DONE]\n\n")
            } else {
                (json!({"id": "gen-after", "choices": [{"index": 0, "delta": {"content": "Wrote"}}]}), "")
            };
            ResponseTemplate::new(200).set_body_string(format!("data: {chunk}\n\n{end}"))
        })
        .expect(2)
        .mount(&server)
        .await;
    let mut session = create_session(SessionOptions {
        mode: Some(Mode::Headless),
        permission_overrides: Some(PermissionOverrides {
            allow: Some(vec!["Write(written.txt)".into()]),
            ..Default::default()
        }),
        ..Default::default()
    })
    .await
    .unwrap();
    session.provider = create_openrouter_provider(ProviderConfig {
        api_key: "test-key".into(),
        model: "test-model".into(),
        base_url: Some(server.uri()),
        request_params: None,
        app_attribution: None,
        retry: Some(RetryConfig::default()),
        stream_idle_timeout_secs: None,
        stream_progress_timeout_secs: None,
    });
    let mut runtime = HeddleRuntime::from_session(session);
    let result = runtime
        .send(
            "write once".into(),
            TurnOptions {
                id: "mutation-turn".into(),
                cancel: CancellationToken::new(),
                permission_resolver: None,
            },
            |_| {},
        )
        .await;
    assert_eq!(result.status, TurnStatus::Error);
    assert_eq!(result.response.as_deref(), Some("Wrote"));
    assert_eq!(result.tool_calls_made.len(), 1);
    assert_eq!(
        std::fs::read_to_string(sandbox.project.join("written.txt")).unwrap(),
        "once"
    );
    let messages = load_session(&runtime.session().session_file);
    let tool_results: Vec<_> = messages
        .iter()
        .filter_map(|message| match message {
            Message::Tool(result) => Some(result),
            _ => None,
        })
        .collect();
    assert_eq!(tool_results.len(), 1);
    assert_eq!(tool_results[0].tool_call_id, "write-once");
    assert!(tool_results[0].content.starts_with("Wrote 4 bytes"));
}

#[async_trait::async_trait]
impl Provider for TimedProvider {
    async fn send(
        &self,
        _: &[Message],
        _: Option<&[heddle::types::ToolDefinition]>,
        _: &serde_json::Value,
    ) -> anyhow::Result<heddle::types::ChatCompletionResponse> {
        unreachable!("interactive calls stream")
    }

    fn stream(
        &self,
        _: Vec<Message>,
        _: Option<Vec<heddle::types::ToolDefinition>>,
        _: serde_json::Value,
    ) -> ChunkStream {
        unreachable!("interactive calls are observed")
    }

    fn stream_observed(
        &self,
        _: Vec<Message>,
        _: Option<Vec<heddle::types::ToolDefinition>>,
        _: serde_json::Value,
        observer: TransportObserver,
    ) -> ChunkStream {
        let fail = self.fail;
        Box::pin(async_stream::try_stream! {
            tokio::time::sleep(Duration::from_millis(5)).await;
            {
                let mut facts = observer.lock();
                facts.retry_count = Some(1);
                facts.status = Some(if fail { 503 } else { 200 });
                facts.request_id = Some("req-correlation".into());
            }
            if fail {
                Err::<(), _>(anyhow::Error::new(ProviderFailure {
                    message: "service unavailable".into(),
                    telemetry: ProviderTelemetry { status: Some(503), detail: Some("private error payload".into()), ..Default::default() },
                    debug_detail: Some("private diagnostics".into()),
                }))?;
            }
            yield routed_model_chunk("routed/test");
            yield text_chunk("");
            tokio::time::sleep(Duration::from_millis(7)).await;
            let mut chunk = text_chunk("visible output");
            chunk.provider = Some("Example Upstream".into());
            yield chunk;
            tokio::time::sleep(Duration::from_millis(11)).await;
            yield detailed_usage_chunk();
        })
    }

    fn with(&self, _: serde_json::Value) -> Arc<dyn Provider> {
        Arc::new(Self { fail: self.fail })
    }
}

#[tokio::test(start_paused = true)]
async fn records_safe_call_timings_for_stream_success_and_http_failure() {
    let _sandbox = Sandbox::new("provider-call-timing");
    std::env::set_var("OPENROUTER_API_KEY", "test-key");
    let mut session = create_session(SessionOptions {
        mode: Some(Mode::Headless),
        ..Default::default()
    })
    .await
    .unwrap();
    session.provider = Arc::new(TimedProvider { fail: false });
    let mut runtime = HeddleRuntime::from_session(session);

    for fail in [false, true] {
        runtime.session_mut().provider = Arc::new(TimedProvider { fail });
        let mut events = Vec::new();
        let outcome = runtime
            .send(
                "user prompt".into(),
                TurnOptions {
                    id: "external-turn".into(),
                    cancel: CancellationToken::new(),
                    permission_resolver: None,
                },
                |event| events.push(event),
            )
            .await;
        let status = runtime.status(false).provider_calls;
        let latest = status.latest.unwrap();
        let turn = status.turn.unwrap();
        assert_eq!(turn.turn_id, latest.turn_id);
        assert_eq!(turn.call_count, 1);
        assert_eq!(turn.provider_total_ms, latest.total_duration_ms);
        assert_eq!(turn.tool_phase_ms, 0);
        assert_eq!(latest.retry_count, Some(1));
        assert_eq!(latest.request_id.as_deref(), Some("req-correlation"));
        assert!(events.iter().any(|event| matches!(event,
            RuntimeEvent::ProviderCallObserved { call } if call.turn_id == latest.turn_id)));
        if fail {
            assert_eq!(outcome.status, TurnStatus::Error);
            assert_eq!(latest.outcome, CallOutcome::Error);
            assert_eq!(latest.failure_kind, Some(ProviderFailureKind::HttpError));
            assert_eq!(latest.http_status, Some(503));
            assert_eq!(latest.total_duration_ms, 5);
            assert_eq!(latest.time_to_first_output_ms, None);
            assert_eq!(latest.cached_tokens, None);
        } else {
            assert_eq!(outcome.status, TurnStatus::Ok);
            assert_eq!(latest.outcome, CallOutcome::Success);
            assert_eq!(latest.total_duration_ms, 23);
            assert_eq!(latest.time_to_first_chunk_ms, Some(5));
            assert_eq!(latest.time_to_first_output_ms, Some(12));
            assert_eq!(latest.generation_id.as_deref(), Some("gen-runtime-usage"));
            assert_eq!(
                latest.upstream_provider.as_deref(),
                Some("Example Upstream")
            );
            assert_eq!(latest.routed_model.as_deref(), Some("routed/test"));
            assert_eq!(
                (latest.cached_tokens, latest.uncached_tokens),
                (Some(5), Some(6))
            );
        }
    }
    let raw = std::fs::read_to_string(&runtime.session().session_file).unwrap();
    let observations: Vec<_> = raw
        .lines()
        .filter(|line| line.contains(r#""type":"provider_call""#))
        .collect();
    assert_eq!(observations.len(), 2);
    for observation in observations {
        for secret in [
            "test-key",
            "private diagnostics",
            "private error payload",
            "user prompt",
            "visible output",
        ] {
            assert!(!observation.contains(secret));
        }
    }
}

#[tokio::test]
async fn runtime_reports_prefix_drift_across_turns() {
    let _sandbox = Sandbox::new("runtime-prefix-drift");
    std::env::set_var("OPENROUTER_API_KEY", "test-key");
    let mut session = create_session(SessionOptions {
        mode: Some(Mode::Headless),
        ..Default::default()
    })
    .await
    .unwrap();
    session.provider = MockProvider::new()
        .push_chunks(vec![text_chunk("first"), finish_chunk("stop")])
        .push_chunks(vec![text_chunk("second"), finish_chunk("stop")])
        .push_chunks(vec![text_chunk("third"), finish_chunk("stop")]);
    let mut runtime = HeddleRuntime::from_session(session);

    for turn in 0..3 {
        if turn == 2 {
            let Message::System(system) = &mut runtime.session_mut().messages[0] else {
                panic!("session should begin with a system message");
            };
            system.content.push_str("\nUpdated instructions.");
        }
        let outcome = runtime
            .send(
                format!("request {turn}"),
                TurnOptions {
                    id: format!("turn-{turn}"),
                    cancel: CancellationToken::new(),
                    permission_resolver: None,
                },
                |_| {},
            )
            .await;
        assert_eq!(outcome.status, TurnStatus::Ok);
        assert_eq!(
            runtime.status(false).prompt_prefix_changes,
            if turn == 2 { 1 } else { 0 }
        );
    }
}

#[tokio::test]
async fn runtime_send_emits_events_and_returns_outcome() {
    let _sb = Sandbox::new("runtime-send");
    std::env::set_var("OPENROUTER_API_KEY", "test-key");

    let mut session = create_session(SessionOptions {
        mode: Some(Mode::Headless),
        ..SessionOptions::default()
    })
    .await
    .expect("create_session");
    let provider = MockProvider::new().push_chunks(vec![
        text_chunk("Hello"),
        text_chunk(", runtime"),
        detailed_usage_chunk(),
        finish_chunk("stop"),
    ]);
    session.provider = provider;

    let mut runtime = HeddleRuntime::from_session(session);
    let mut events = Vec::new();
    let outcome = runtime
        .send(
            "hi".to_string(),
            TurnOptions {
                id: "turn-1".to_string(),
                cancel: CancellationToken::new(),
                permission_resolver: None,
            },
            |event| events.push(event),
        )
        .await;

    assert_eq!(outcome.status, TurnStatus::Ok);
    assert_eq!(outcome.response.as_deref(), Some("Hello, runtime"));
    assert_eq!(outcome.iterations, 1);
    let usage = outcome.usage.as_ref().unwrap();
    assert_eq!(usage.total_tokens, 18);
    assert_eq!(usage.cost_micros, Some(123));
    assert_eq!(usage.cost_currency.as_deref(), Some("USD"));
    assert_eq!(usage.cached_tokens, Some(5));
    assert_eq!(usage.cache_write_tokens, Some(6));
    assert_eq!(usage.reasoning_tokens, Some(7));
    assert_eq!(usage.generation_id.as_deref(), Some("gen-runtime-usage"));
    assert_eq!(usage.router, "openrouter");
    assert!(usage.time_to_first_chunk_ms.is_some());
    assert!(usage.time_to_first_output_ms.is_some());
    assert!(events
        .iter()
        .any(|e| matches!(e, RuntimeEvent::ContentDelta { text } if text == "Hello")));
    assert!(events
        .iter()
        .any(|e| matches!(e, RuntimeEvent::UsageUpdated { usage } if usage.total_tokens == 18)));
    let status = runtime.status(false);
    assert_eq!(status.messages_count, 2);
    assert_eq!(status.total_input_tokens, 11);
    assert_eq!(status.total_output_tokens, 7);
    assert_eq!(status.prompt_cache.cached_tokens(), Some(5));
    assert_eq!(status.prompt_cache.uncached_tokens(), Some(6));
    assert_eq!(status.prompt_cache.write_tokens, Some(6));
    assert_eq!(status.prompt_cache.hit_ratio(), Some(5.0 / 11.0));

    let transcript = std::fs::read_to_string(&runtime.session().session_file).unwrap();
    let persisted = transcript
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .find(|record| record["type"] == "provider_usage")
        .unwrap();
    assert_eq!(persisted["cached_tokens"], 5);
    assert_eq!(persisted["cache_write_tokens"], 6);
    assert_eq!(persisted["prompt_tokens"], 11);
    assert!(persisted["total_duration_ms"].is_u64());
    assert!(persisted.get("prompt_cache").is_none());
}

#[tokio::test]
async fn runtime_status_tracks_last_routed_model_from_stream() {
    let _sb = Sandbox::new("runtime-routed-model");
    std::env::set_var("OPENROUTER_API_KEY", "test-key");

    let mut session = create_session(SessionOptions {
        mode: Some(Mode::Headless),
        model: Some("openrouter/free".to_string()),
        ..SessionOptions::default()
    })
    .await
    .expect("create_session");
    let session_file = session.session_file.clone();
    session.provider = MockProvider::new().push_chunks(vec![
        routed_model_chunk("openai/gpt-oss-120b"),
        text_chunk("Hello"),
        finish_chunk("stop"),
    ]);

    let mut runtime = HeddleRuntime::from_session(session);
    let mut events = Vec::new();
    let outcome = runtime
        .send(
            "hi".to_string(),
            TurnOptions {
                id: "turn-1".to_string(),
                cancel: CancellationToken::new(),
                permission_resolver: None,
            },
            |event| events.push(event),
        )
        .await;

    assert_eq!(outcome.status, TurnStatus::Ok);
    assert!(events.iter().any(
        |event| matches!(event, RuntimeEvent::RoutedModel { model } if model == "openai/gpt-oss-120b")
    ));
    let status = runtime.status(false);
    assert_eq!(status.model, "openrouter/free");
    assert_eq!(
        status.last_routed_model.as_deref(),
        Some("openai/gpt-oss-120b")
    );
    let transcript = std::fs::read_to_string(session_file).unwrap();
    let marker = format!(r#""type":"{ROUTED_MODEL_MARKER_TYPE}""#);
    assert!(transcript.contains(&marker));
    assert!(
        transcript.find(&marker).unwrap() < transcript.find(r#""content":"Hello""#).unwrap(),
        "routed-model marker should precede its assistant message: {transcript}"
    );
}

#[tokio::test]
async fn runtime_status_counts_user_and_assistant_messages_only() {
    let _sb = Sandbox::new("runtime-status-message-count");
    std::env::set_var("OPENROUTER_API_KEY", "test-key");

    let mut session = create_session(SessionOptions {
        mode: Some(Mode::Headless),
        ..SessionOptions::default()
    })
    .await
    .expect("create_session");
    session.messages.push(Message::System(SystemMessage {
        content: "system".to_string(),
    }));
    session.messages.push(Message::User(UserMessage {
        content: "prompt".to_string(),
    }));
    session.messages.push(Message::Assistant(AssistantMessage {
        content: Some("answer".to_string()),
        tool_calls: None,
    }));
    session.messages.push(Message::Tool(ToolMessage {
        tool_call_id: "call_1".to_string(),
        content: "tool output".to_string(),
    }));

    let runtime = HeddleRuntime::from_session(session);
    let status = runtime.status(false);

    assert_eq!(status.messages_count, 2);
}

#[tokio::test]
async fn runtime_clear_context_keeps_session_id_and_rebuilds_system_prompt() {
    let _sb = Sandbox::new("runtime-clear-context");
    std::env::set_var("OPENROUTER_API_KEY", "test-key");

    let session = create_session(SessionOptions {
        mode: Some(Mode::Headless),
        system_prompt: Some("custom base prompt".to_string()),
        ..SessionOptions::default()
    })
    .await
    .expect("create_session");
    let session_id = session.session_id.clone();
    let session_file = session.session_file.clone();
    let original_system = session.messages[0].content_str().unwrap().to_string();

    let mut runtime = HeddleRuntime::from_session(session);
    runtime
        .session_mut()
        .messages
        .push(Message::User(UserMessage {
            content: "old prompt".to_string(),
        }));
    runtime
        .session_mut()
        .messages
        .push(Message::Assistant(AssistantMessage {
            content: Some("old answer".to_string()),
            tool_calls: None,
        }));

    runtime.clear_context().expect("clear context");

    assert_eq!(runtime.session().session_id, session_id);
    assert_eq!(runtime.status(false).messages_count, 0);
    assert_eq!(runtime.session().messages.len(), 1);
    let reset_system = runtime.session().messages[0].content_str().unwrap();
    assert!(reset_system.contains("custom base prompt"));
    assert_eq!(reset_system, original_system);

    let raw = std::fs::read_to_string(&session_file).expect("session jsonl");
    assert!(raw.contains(&format!(r#""type":"{CONTEXT_RESET_MARKER_TYPE}""#)));
    let loaded = load_session(&session_file);
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].content_str(), Some(reset_system));
}

#[tokio::test]
async fn runtime_permission_resolver_denies_and_turn_continues() {
    permission_denial_continues(RuntimePermissionResponse::Deny { guidance: None }, None).await;
}

#[tokio::test]
async fn runtime_permission_guidance_blocks_tool_and_continues() {
    let guidance = "Do not edit files. Show me the patch instead.\nUse README.md.";
    permission_denial_continues(
        RuntimePermissionResponse::Deny {
            guidance: Some(guidance.into()),
        },
        Some(guidance),
    )
    .await;
}

#[tokio::test]
async fn runtime_blank_permission_guidance_is_plain_denial() {
    permission_denial_continues(
        RuntimePermissionResponse::Deny {
            guidance: Some(" \n ".into()),
        },
        None,
    )
    .await;
}

#[tokio::test]
async fn runtime_passes_full_multiline_denial_guidance_inline_to_the_model() {
    let guidance = format!(
        "  Show your proposal.\n{}\nKeep this instruction too.  ",
        "界".repeat(9_000)
    );
    permission_denial_continues(
        RuntimePermissionResponse::Deny {
            guidance: Some(guidance.clone()),
        },
        Some(&guidance),
    )
    .await;
}

async fn permission_denial_continues(response: RuntimePermissionResponse, guidance: Option<&str>) {
    let _sb = Sandbox::new("runtime-permission-deny");
    std::env::set_var("OPENROUTER_API_KEY", "test-key");

    let mut session = create_session(SessionOptions {
        mode: Some(Mode::Headless),
        ..SessionOptions::default()
    })
    .await
    .expect("create_session");
    session.permission_checker = Some(Arc::new(Mutex::new(PermissionChecker::new(
        ApprovalMode::Suggest,
        None,
        None,
    ))));
    let provider = MockProvider::new()
        .push_chunks(vec![
            text_chunk("I will not write it."),
            finish_chunk("stop"),
        ])
        .push_chunks(vec![
            tool_call_chunk(
                0,
                Some("call_0"),
                Some("write_file"),
                Some(r#"{"file_path":"foo.txt","content":"bar"}"#),
            ),
            finish_chunk("tool_calls"),
        ]);
    session.provider = provider.clone();

    let mut runtime = HeddleRuntime::from_session(session);
    let mut events = Vec::new();
    let outcome = runtime
        .send(
            "write foo".to_string(),
            TurnOptions {
                id: "turn-permission".to_string(),
                cancel: CancellationToken::new(),
                permission_resolver: Some(Arc::new(move |request| {
                    let response = response.clone();
                    Box::pin(async move {
                        assert_eq!(request.name, "write_file");
                        assert_eq!(request.call.id, "call_0");
                        assert!(request.reason.is_some());
                        response
                    })
                })),
            },
            |event| events.push(event),
        )
        .await;

    assert_eq!(outcome.status, TurnStatus::Ok);
    assert_eq!(outcome.response.as_deref(), Some("I will not write it."));
    assert!(!std::path::Path::new("foo.txt").exists());
    let denied = runtime
        .session()
        .messages
        .iter()
        .find_map(|message| match message {
            Message::Tool(tool) if tool.tool_call_id == "call_0" => Some(&tool.content),
            _ => None,
        })
        .expect("denied tool result in conversation");
    let reloaded = load_session(&runtime.session().session_file);
    assert!(reloaded.iter().any(|message|
        matches!(message, Message::Tool(tool) if tool.tool_call_id == "call_0" && &tool.content == denied)
    ));
    let requests = provider.stream_requests();
    assert_eq!(requests.len(), 2);
    assert!(matches!(requests[1].last(), Some(Message::Tool(tool))
        if tool.tool_call_id == "call_0" && &tool.content == denied));

    let raw = std::fs::read_to_string(&runtime.session().session_file).unwrap();
    let records: Vec<serde_json::Value> = raw
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let audit = records
        .iter()
        .position(|record| {
            record["type"] == "interactive_policy_decision" && record["call_id"] == "call_0"
        })
        .unwrap();
    let tool = records
        .iter()
        .position(|record| record["role"] == "tool" && record["tool_call_id"] == "call_0")
        .unwrap();
    assert!(audit < tool);
    assert_eq!(records[audit]["outcome"], "deny");
    assert!(records[audit]["denial"]["reason"].as_str().is_some());
    assert_eq!(records[audit]["denial"]["guidance"].as_str(), guidance);
    assert_eq!(records[tool]["content"].as_str(), Some(denied.as_str()));
    assert!(denied.starts_with("Error: Permission denied"));
    if let Some(guidance) = guidance {
        assert!(denied.ends_with(&format!("\n\nUser guidance:\n{guidance}")));
    } else {
        assert!(!denied.contains("User guidance:"));
    }
    assert!(events.iter().any(
        |e| matches!(e, RuntimeEvent::PermissionRequested { name, .. } if name == "write_file")
    ));
    assert!(events
        .iter()
        .any(|e| matches!(e, RuntimeEvent::PermissionDenied { name, .. } if name == "write_file")));
}

#[tokio::test]
async fn cancelled_batch_persists_completed_and_interrupted_calls_across_resume() {
    let _sb = Sandbox::new("runtime-cancel-reload");
    std::env::set_var("OPENROUTER_API_KEY", "test-key");
    let mut session = create_session(SessionOptions::default()).await.unwrap();
    session.provider = MockProvider::new().push_chunks(vec![
        tool_call_chunk(0, Some("done"), Some("glob"), Some(r#"{"pattern":"*"}"#)),
        tool_call_chunk(1, Some("pending"), Some("glob"), Some(r#"{"pattern":"*"}"#)),
        finish_chunk("tool_calls"),
    ]);
    session.config.approval_mode = None;
    let mut runtime = HeddleRuntime::from_session(session);
    let cancel = CancellationToken::new();
    let outcome = runtime
        .send(
            "Find files".into(),
            TurnOptions {
                id: "cancel".into(),
                cancel: cancel.clone(),
                permission_resolver: None,
            },
            |event| {
                if matches!(event, RuntimeEvent::ToolFinished { .. }) {
                    cancel.cancel()
                }
            },
        )
        .await;
    assert_eq!(outcome.status, TurnStatus::Cancelled);
    let expected = serde_json::to_value(&runtime.session().messages).unwrap();
    let path = runtime.session().session_file.clone();
    let id = runtime.session().session_id.clone();
    drop(runtime);

    // Inspect raw records before loading: load_session could itself repair a
    // missing interrupted result and hide a regression in the turn journal.
    let raw = std::fs::read_to_string(&path).unwrap();
    let results: Vec<serde_json::Value> = raw
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|record| record["role"] == "tool")
        .collect();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["tool_call_id"], "done");
    assert!(!results[0]["content"]
        .as_str()
        .unwrap()
        .contains("interrupted"));
    assert_eq!(results[1]["tool_call_id"], "pending");
    assert!(results[1]["content"]
        .as_str()
        .unwrap()
        .contains("interrupted"));

    let mut resumed = create_session(SessionOptions {
        resume: Some(id),
        ..SessionOptions::default()
    })
    .await
    .unwrap();
    assert_eq!(resumed.session_file, path);
    assert_eq!(serde_json::to_value(&resumed.messages).unwrap(), expected);
    resumed.provider =
        MockProvider::new().push_chunks(vec![text_chunk("Resumed"), finish_chunk("stop")]);
    let mut runtime = HeddleRuntime::from_session(resumed);
    let outcome = runtime
        .send(
            "Continue".into(),
            TurnOptions {
                id: "resume".into(),
                cancel: CancellationToken::new(),
                permission_resolver: None,
            },
            |_| {},
        )
        .await;
    assert_eq!(outcome.status, TurnStatus::Ok);
    assert_eq!(outcome.response.as_deref(), Some("Resumed"));
    assert!(outcome.tool_calls_made.is_empty());
}

#[tokio::test]
async fn approved_action_is_journaled_before_dispatch() {
    let sb = Sandbox::new("runtime-approval-order");
    std::env::set_var("OPENROUTER_API_KEY", "test-key");
    let mut session = create_session(SessionOptions::default()).await.unwrap();
    session.provider = MockProvider::new()
        .push_chunks(vec![text_chunk("done"), finish_chunk("stop")])
        .push_chunks(vec![
            tool_call_chunk(
                0,
                Some("approved"),
                Some("write_file"),
                Some(r#"{"file_path":"approved.txt","content":"ok"}"#),
            ),
            finish_chunk("tool_calls"),
        ]);
    session.permission_checker = Some(Arc::new(Mutex::new(PermissionChecker::new(
        ApprovalMode::Suggest,
        None,
        None,
    ))));
    let path = session.session_file.clone();
    let output = sb.project.join("approved.txt");
    let mut runtime = HeddleRuntime::from_session(session);
    let mut saw_start = false;
    let outcome = runtime
        .send(
            "write".into(),
            TurnOptions {
                id: "approve".into(),
                cancel: CancellationToken::new(),
                permission_resolver: Some(Arc::new(|_| {
                    Box::pin(async { RuntimePermissionResponse::Allow })
                })),
            },
            |event| {
                if matches!(event, RuntimeEvent::ToolStarted { .. }) {
                    let records: Vec<serde_json::Value> = std::fs::read_to_string(&path)
                        .unwrap()
                        .lines()
                        .map(|line| serde_json::from_str(line).unwrap())
                        .collect();
                    let decision = records
                        .iter()
                        .position(|r| {
                            r["type"] == "interactive_policy_decision"
                                && r["call_id"] == "approved"
                                && r["outcome"] == "allow"
                        })
                        .unwrap();
                    assert!(records[..decision].iter().any(
                        |r| r["role"] == "assistant" && r["tool_calls"][0]["id"] == "approved"
                    ));
                    assert!(!output.exists());
                    saw_start = true;
                }
            },
        )
        .await;
    assert_eq!(outcome.status, TurnStatus::Ok);
    assert!(saw_start);
    assert_eq!(std::fs::read_to_string(output).unwrap(), "ok");
}

#[tokio::test]
async fn runtime_reports_child_lifecycle_and_splits_session_usage() {
    use common::mocks::text_response;
    use heddle::tools::registry::ToolRegistry;
    use heddle::tools::subagent::{create_subagent_tool, SubagentOptions};

    let _sb = Sandbox::new("runtime-child-lifecycle");
    std::env::set_var("OPENROUTER_API_KEY", "test-key");
    let mut session = create_session(SessionOptions::default()).await.unwrap();
    let mut registry = ToolRegistry::new();
    registry
        .register(create_subagent_tool(
            MockProvider::new().push_response(text_response("child private response")),
            ToolRegistry::new(),
            SubagentOptions {
                cost_tracker: Some(session.cost_tracker.clone()),
                ..Default::default()
            },
        ))
        .unwrap();
    session.registry = registry;
    session
        .permission_checker
        .as_ref()
        .unwrap()
        .lock()
        .allow_always("subagent");
    session.provider = MockProvider::new()
        .push_chunks(vec![text_chunk("Done"), detailed_usage_chunk()])
        .push_chunks(vec![
            tool_call_chunk(
                0,
                Some("delegate"),
                Some("subagent"),
                Some(r#"{"prompt":"child private prompt"}"#),
            ),
            finish_chunk("tool_calls"),
        ]);
    let mut runtime = HeddleRuntime::from_session(session);
    let mut lifecycle = Vec::new();
    let outcome = runtime
        .send(
            "Delegate".into(),
            TurnOptions {
                id: "delegate-turn".into(),
                cancel: CancellationToken::new(),
                permission_resolver: None,
            },
            |event| match event {
                RuntimeEvent::SubagentStarted { child } => lifecycle.push((child, None)),
                RuntimeEvent::SubagentCompleted { child, usage, .. } => {
                    lifecycle.push((child, Some(usage)))
                }
                _ => {}
            },
        )
        .await;
    assert_eq!(outcome.status, TurnStatus::Ok);
    assert_eq!(lifecycle.len(), 2);
    assert_eq!(lifecycle[0].0.id, lifecycle[1].0.id);
    assert!(lifecycle[0].1.is_none());
    assert_eq!(lifecycle[1].1.as_ref().unwrap().input_tokens, 10);
    let status = runtime.status(false);
    assert_eq!(status.parent_usage.input_tokens, 11);
    assert_eq!(status.subagent_usage.input_tokens, 10);
    assert_eq!(status.total_input_tokens, 21);
    assert_eq!(status.total_output_tokens, 12);
}

#[tokio::test]
async fn oversized_tool_output_can_be_reopened_after_session_resume() {
    use async_trait::async_trait;
    use heddle::tools::types::{ExecOptions, HeddleTool};
    use serde_json::{json, Value};

    struct LargeOutput(String);
    #[async_trait]
    impl HeddleTool for LargeOutput {
        fn name(&self) -> &str {
            "large_output"
        }
        fn description(&self) -> &str {
            "Return one long line"
        }
        fn parameters(&self) -> Value {
            json!({"type":"object"})
        }
        async fn execute(&self, _: Value, _: ExecOptions) -> String {
            self.0.clone()
        }
    }

    let _sb = Sandbox::new("runtime-tool-artifact-resume");
    std::env::set_var("OPENROUTER_API_KEY", "test-key");
    let mut session = create_session(SessionOptions::default()).await.unwrap();
    let output = format!("{}\nEND", "界".repeat(15_000));
    session
        .permission_checker
        .as_ref()
        .unwrap()
        .lock()
        .allow_always("large_output");
    session
        .registry
        .register(Arc::new(LargeOutput(output.clone())))
        .unwrap();
    session.provider = MockProvider::new()
        .push_chunks(vec![text_chunk("Done"), finish_chunk("stop")])
        .push_chunks(vec![
            tool_call_chunk(0, Some("large"), Some("large_output"), Some("{}")),
            finish_chunk("tool_calls"),
        ]);
    let id = session.session_id.clone();
    let mut runtime = HeddleRuntime::from_session(session);
    let options = || TurnOptions {
        id: "artifact-turn".into(),
        cancel: CancellationToken::new(),
        permission_resolver: None,
    };
    assert_eq!(
        runtime
            .send("Produce output".into(), options(), |_| {})
            .await
            .status,
        TurnStatus::Ok
    );
    let recorded = load_session(&runtime.session().session_file);
    let preview = recorded
        .iter()
        .find_map(|message| match message {
            Message::Tool(tool) if tool.tool_call_id == "large" => Some(tool.content.as_str()),
            _ => None,
        })
        .unwrap();
    assert!(preview.len() <= 24 * 1024);
    let reference = preview
        .split_whitespace()
        .find(|word| word.starts_with("heddle-artifact://"))
        .unwrap();
    assert!(!preview.contains("END"));
    drop(runtime);

    let mut resumed = create_session(SessionOptions {
        resume: Some(id),
        ..Default::default()
    })
    .await
    .unwrap();
    let args = json!({"file_path":reference, "start_byte":output.len()-3}).to_string();
    resumed.provider = MockProvider::new()
        .push_chunks(vec![text_chunk("Read it"), finish_chunk("stop")])
        .push_chunks(vec![
            tool_call_chunk(0, Some("slice"), Some("read_file"), Some(&args)),
            finish_chunk("tool_calls"),
        ]);
    let mut runtime = HeddleRuntime::from_session(resumed);
    assert_eq!(
        runtime
            .send("Read the end".into(), options(), |_| {})
            .await
            .status,
        TurnStatus::Ok
    );
    assert!(runtime
        .session()
        .messages
        .iter()
        .any(|message| matches!(message,
        Message::Tool(tool) if tool.tool_call_id == "slice" && tool.content.ends_with("END"))));
}
