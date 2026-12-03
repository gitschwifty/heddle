use futures::StreamExt;
use heddle::provider::openrouter::create_openrouter_provider;
use heddle::provider::types::{
    ProviderConfig, ProviderFailure, ProviderFailureKind, RetryConfig, TransportObserver,
};
use heddle::types::{Message, UserMessage};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn provider(base_url: String) -> std::sync::Arc<dyn heddle::provider::types::Provider> {
    provider_with_idle_timeout(base_url, None)
}

fn provider_with_idle_timeout(
    base_url: String,
    stream_idle_timeout_secs: Option<u64>,
) -> std::sync::Arc<dyn heddle::provider::types::Provider> {
    provider_with_timeouts(base_url, stream_idle_timeout_secs, None)
}

fn provider_with_timeouts(
    base_url: String,
    stream_idle_timeout_secs: Option<u64>,
    stream_progress_timeout_secs: Option<u64>,
) -> std::sync::Arc<dyn heddle::provider::types::Provider> {
    create_openrouter_provider(ProviderConfig {
        api_key: "sk-test".to_string(),
        model: "test-model".to_string(),
        base_url: Some(base_url),
        request_params: None,
        app_attribution: None,
        retry: None,
        stream_idle_timeout_secs,
        stream_progress_timeout_secs,
    })
}

#[tokio::test]
async fn heartbeats_do_not_extend_progress_deadline() {
    for data in [
        ": keepalive\n\n".to_string(),
        format!(
            "data: {}\n\n",
            json!({"id":"empty", "choices":[{"index":0,"delta":{"content":""}}]})
        ),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n").await.unwrap();
            loop {
                let frame = format!("{:x}\r\n{data}\r\n", data.len());
                if socket.write_all(frame.as_bytes()).await.is_err() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        });
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            drain_stream(provider_with_timeouts(
                format!("http://{address}"),
                Some(5),
                Some(1),
            )),
        )
        .await;
        server.abort();
        let (_, error) = outcome.expect("heartbeats must not keep the stream alive indefinitely");
        let failure = error
            .expect("progress timeout")
            .downcast::<ProviderFailure>()
            .unwrap();
        assert!(failure.message.contains("progress timeout"));
        assert_eq!(
            failure.telemetry.failure_kind,
            Some(ProviderFailureKind::StreamProgressTimeout)
        );
        assert!(failure.telemetry.detail.unwrap().contains("elapsed_secs="));
    }
}

#[tokio::test]
async fn meaningful_deltas_renew_deadline_but_stalls_after_output_fail() {
    for delta in [
        json!({"content":"x"}),
        json!({"reasoning":"thinking"}),
        json!({"reasoning_content":"thinking"}),
        json!({"reasoning_details":[{"type":"reasoning.encrypted","data":"opaque"}]}),
        json!({"tool_calls":[{"index":0,"function":{"arguments":"{"}}]}),
    ] {
        for complete in [true, false] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let data = format!(
                "data: {}\n\n",
                json!({"id":"progress", "choices":[{"index":0,"delta":delta}]})
            );
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n").await.unwrap();
                for _ in 0..5 {
                    let frame = format!("{:x}\r\n{data}\r\n", data.len());
                    socket.write_all(frame.as_bytes()).await.unwrap();
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                }
                if complete {
                    socket
                        .write_all(b"e\r\ndata: [DONE]\n\n\r\n0\r\n\r\n")
                        .await
                        .unwrap();
                } else {
                    loop {
                        if socket.write_all(b"6\r\n: hb\n\n\r\n").await.is_err() {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                }
            });
            let outcome = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                drain_stream(provider_with_timeouts(
                    format!("http://{address}"),
                    Some(5),
                    Some(1),
                )),
            )
            .await;
            server.abort();
            let (chunks, error) = outcome.unwrap();
            assert_eq!(chunks.len(), 5);
            if complete {
                assert!(error.is_none(), "{error:?}");
            } else {
                assert_eq!(
                    error
                        .unwrap()
                        .downcast::<ProviderFailure>()
                        .unwrap()
                        .telemetry
                        .failure_kind,
                    Some(ProviderFailureKind::StreamProgressTimeout)
                );
            }
        }
    }
}

#[tokio::test]
async fn stream_idle_timeout_is_typed_and_configurable() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n",
            )
            .await
            .unwrap();
        socket.flush().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    });

    let p = provider_with_idle_timeout(format!("http://{address}"), Some(1));
    let (_chunks, err) = drain_stream(p).await;
    let failure = err
        .expect("idle stream should time out")
        .downcast::<ProviderFailure>()
        .expect("idle timeout should retain typed provider telemetry");
    assert_eq!(
        failure.telemetry.failure_kind,
        Some(ProviderFailureKind::StreamIdleTimeout)
    );
    assert!(failure.message.contains("after 1s"));
    assert!(failure
        .debug_detail
        .as_deref()
        .is_some_and(|detail| detail.contains("phase=stream_body")));
}

fn user_msgs() -> Vec<Message> {
    vec![Message::User(UserMessage {
        content: "Hi".to_string(),
    })]
}

#[tokio::test]
async fn stream_preserves_split_utf8_text_and_arguments() {
    for character in ["é", "中", "🧶"] {
        for split in 1..character.len() {
            let record = format!(
                "data: {}\n\ndata: [DONE]\n\n",
                json!({
                    "id": "utf8", "choices": [{"index": 0, "delta": {
                        "content": character,
                        "tool_calls": [{"index": 0, "id": "call_0", "type": "function",
                            "function": {"name": "echo", "arguments": format!("{{\"text\":\"{character}\"}}")}}]
                    }, "finish_reason": "tool_calls"}]
                })
            );
            let boundary = record.find(character).unwrap() + split;
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(socket.read_u8().await.unwrap());
                    assert!(request.len() < 8192, "oversized test request headers");
                }
                let length: usize = std::str::from_utf8(&request)
                    .unwrap()
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().unwrap())
                    })
                    .unwrap();
                assert!(length < 8192);
                socket.read_exact(&mut vec![0; length]).await.unwrap();
                socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n").await.unwrap();
                for part in [
                    &record.as_bytes()[..boundary],
                    &record.as_bytes()[boundary..],
                ] {
                    socket
                        .write_all(format!("{:x}\r\n", part.len()).as_bytes())
                        .await
                        .unwrap();
                    socket.write_all(part).await.unwrap();
                    socket.write_all(b"\r\n").await.unwrap();
                }
                socket.write_all(b"0\r\n\r\n").await.unwrap();
            });
            let (chunks, error) = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                drain_stream(provider(format!("http://{address}"))),
            )
            .await
            .unwrap();
            server.await.unwrap();
            assert!(error.is_none(), "{error:?}");
            assert_eq!(chunks.len(), 1, "lost {character} at byte {split}");
            let delta = &chunks[0].choices[0].delta;
            assert_eq!(delta.content.as_deref(), Some(character));
            assert_eq!(
                delta.tool_calls.as_ref().unwrap()[0]
                    .function
                    .as_ref()
                    .unwrap()
                    .arguments
                    .as_deref(),
                Some(format!("{{\"text\":\"{character}\"}}").as_str())
            );
        }
    }
}

// ─── send() error handling ────────────────────────────────────────────────

#[tokio::test]
async fn send_errors_on_network_failure() {
    // Point at a closed port (127.0.0.1:1) → connection refused.
    let p = provider("http://127.0.0.1:1".to_string());
    let err = p
        .send(&user_msgs(), None, &json!({}))
        .await
        .expect_err("expected error");
    let msg = err.to_string().to_lowercase();
    assert!(
        msg.contains("connection") || msg.contains("refused") || msg.contains("error"),
        "unexpected error: {msg}"
    );
    let failure = err
        .downcast_ref::<ProviderFailure>()
        .expect("network failure should retain structured provider diagnostics");
    assert_eq!(
        failure.telemetry.failure_kind,
        Some(ProviderFailureKind::TransportError)
    );
    assert!(failure
        .debug_detail
        .as_deref()
        .is_some_and(|detail| detail.contains("phase=connect")));
}

#[tokio::test]
async fn send_retries_transient_pre_header_transport_failure() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (first, _) = listener.accept().await.unwrap();
        drop(first); // Peer reset before it returns HTTP headers.

        let (mut second, _) = listener.accept().await.unwrap();
        let mut request = [0_u8; 4096];
        let _ = second.read(&mut request).await.unwrap();
        let body = r#"{"id":"retry-test","choices":[{"index":0,"message":{"content":"ok"},"finish_reason":"stop"}]}"#;
        second
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    });

    let p = create_openrouter_provider(ProviderConfig {
        api_key: "sk-test".into(),
        model: "test-model".into(),
        base_url: Some(format!("http://{address}")),
        request_params: None,
        app_attribution: None,
        retry: Some(heddle::provider::types::RetryConfig {
            max_retries: 1,
            base_delay_ms: 1,
            max_delay_ms: 1,
        }),
        stream_idle_timeout_secs: None,
        stream_progress_timeout_secs: None,
    });

    let response = p.send(&user_msgs(), None, &json!({})).await.unwrap();
    assert_eq!(response.choices[0].message.content.as_deref(), Some("ok"));
}

#[tokio::test]
async fn send_http_error_retains_typed_status_and_safe_detail() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(401).set_body_json(json!({"error": {"message": "Unauthorized"}})),
        )
        .mount(&server)
        .await;

    let p = provider(server.uri());
    let err = p
        .send(&user_msgs(), None, &json!({}))
        .await
        .expect_err("expected error");
    let failure = err
        .downcast_ref::<ProviderFailure>()
        .expect("HTTP failure should retain typed provider telemetry");
    assert_eq!(failure.telemetry.status, Some(401));
    assert_eq!(failure.telemetry.detail.as_deref(), Some("Unauthorized"));
}

#[tokio::test]
async fn send_non_json_error_body_is_not_exposed_as_normal_telemetry() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(500).set_body_string("Internal server error"))
        .mount(&server)
        .await;

    let p = provider(server.uri());
    let err = p
        .send(&user_msgs(), None, &json!({}))
        .await
        .expect_err("expected error");
    let failure = err
        .downcast_ref::<ProviderFailure>()
        .expect("HTTP failure should retain typed provider telemetry");
    assert_eq!(failure.telemetry.status, Some(500));
    assert!(failure.telemetry.detail.is_none());
    assert!(
        !err.to_string().contains("Internal server error"),
        "raw provider body must not be exposed: {err}"
    );
}

#[tokio::test]
async fn send_empty_success_json_body_has_typed_safe_failure() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "application/json")
                .set_body_string(""),
        )
        .mount(&server)
        .await;

    let err = provider(server.uri())
        .send(&user_msgs(), None, &json!({}))
        .await
        .expect_err("empty successful JSON response must fail");
    let failure = err
        .downcast_ref::<ProviderFailure>()
        .expect("failure should retain typed provider telemetry");
    assert_eq!(failure.telemetry.status, Some(200));
    assert_eq!(
        failure.telemetry.failure_kind,
        Some(ProviderFailureKind::EmptySuccessBody)
    );
    assert!(failure.telemetry.detail.is_none());
}

#[tokio::test]
async fn send_errors_on_403_forbidden() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(403).set_body_json(json!({"error": {"message": "Forbidden"}})),
        )
        .mount(&server)
        .await;

    let p = provider(server.uri());
    let r = p.send(&user_msgs(), None, &json!({})).await;
    assert!(r.is_err());
}

// ─── stream() error handling ──────────────────────────────────────────────

#[tokio::test]
async fn observed_stream_counts_actual_http_retries_and_keeps_final_headers() {
    let server = MockServer::start().await;
    let attempts = std::sync::atomic::AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(move |_: &wiremock::Request| {
            if attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                ResponseTemplate::new(429).insert_header("x-request-id", "req-first")
            } else {
                ResponseTemplate::new(200)
                    .insert_header("x-request-id", "req-final")
                    .insert_header("x-generation-id", "gen-final")
                    .set_body_string("data: [DONE]\n\n")
            }
        })
        .expect(2)
        .mount(&server)
        .await;
    let provider = create_openrouter_provider(ProviderConfig {
        api_key: "sk-test".into(),
        model: "test-model".into(),
        base_url: Some(server.uri()),
        request_params: None,
        app_attribution: None,
        retry: Some(RetryConfig {
            max_retries: 1,
            base_delay_ms: 1,
            max_delay_ms: 1,
        }),
        stream_idle_timeout_secs: None,
        stream_progress_timeout_secs: None,
    });
    let observer = TransportObserver::default();
    let mut stream = provider.stream_observed(user_msgs(), None, json!({}), observer.clone());
    assert!(stream.next().await.is_none());
    let observation = observer.lock();
    assert_eq!(observation.retry_count, Some(1));
    assert_eq!(observation.status, Some(200));
    assert_eq!(observation.request_id.as_deref(), Some("req-final"));
    assert_eq!(observation.generation_id.as_deref(), Some("gen-final"));
}

#[tokio::test]
async fn retries_only_body_failures_before_progress_and_discards_failed_attempt_usage() {
    for (first_progress, recover) in [(false, true), (false, false), (true, false)] {
        let server = MockServer::start().await;
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(move |_: &wiremock::Request| {
                let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let initial = if first_progress {
                    "data: {\"id\":\"gen-partial\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call-partial\"}]}}]}\n\n"
                } else {
                    "data: {\"id\":\"gen-discarded\",\"choices\":[],\"usage\":{\"prompt_tokens\":99,\"completion_tokens\":0,\"total_tokens\":99}}\n\n"
                };
                let body = if attempt == 1 && recover {
                    "data: {\"id\":\"gen-recovered\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"}}],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":1,\"total_tokens\":5}}\n\ndata: [DONE]\n\n"
                } else {
                    initial
                };
                ResponseTemplate::new(200)
                    .insert_header("x-request-id", if attempt == 0 { "req-first" } else { "req-last" })
                    .set_body_string(body)
            })
            .expect(if first_progress { 1 } else { 2 })
            .mount(&server)
            .await;
        let provider = create_openrouter_provider(ProviderConfig {
            api_key: "sk-test".into(),
            model: "test-model".into(),
            base_url: Some(server.uri()),
            request_params: None,
            app_attribution: None,
            retry: Some(RetryConfig {
                max_retries: 1,
                base_delay_ms: 1,
                max_delay_ms: 1,
            }),
            stream_idle_timeout_secs: None,
            stream_progress_timeout_secs: None,
        });
        let observer = TransportObserver::default();
        let items: Vec<_> = provider
            .stream_observed(user_msgs(), None, json!({}), observer.clone())
            .collect()
            .await;
        if recover {
            assert_eq!(items.len(), 1);
            let usage = items[0].as_ref().unwrap().usage.as_ref().unwrap();
            assert_eq!(usage.prompt_tokens, 4);
            assert_eq!(observer.lock().retry_count, Some(1));
        } else {
            assert_eq!(items.len(), if first_progress { 2 } else { 1 });
            let error = items.last().unwrap().as_ref().unwrap_err();
            let failure = error.downcast_ref::<ProviderFailure>().unwrap();
            let evidence = failure.telemetry.interruption.as_ref().unwrap();
            assert_eq!(
                evidence.phase,
                heddle::provider::types::StreamPhase::StreamBody
            );
            assert_eq!(
                evidence.retry_count,
                Some(if first_progress { 0 } else { 1 })
            );
            assert_eq!(evidence.progress_escaped, first_progress);
            assert_eq!(
                evidence.request_id.as_deref(),
                Some(if first_progress {
                    "req-first"
                } else {
                    "req-last"
                })
            );
        }
    }
}

async fn drain_stream(
    p: std::sync::Arc<dyn heddle::provider::types::Provider>,
) -> (Vec<heddle::types::StreamChunk>, Option<anyhow::Error>) {
    let mut stream = p.stream(user_msgs(), None, json!({}));
    let mut chunks = Vec::new();
    let mut err: Option<anyhow::Error> = None;
    while let Some(item) = stream.next().await {
        match item {
            Ok(c) => chunks.push(c),
            Err(e) => {
                err = Some(e);
                break;
            }
        }
    }
    (chunks, err)
}

#[tokio::test]
async fn stream_errors_on_network_failure() {
    let p = provider("http://127.0.0.1:1".to_string());
    let (chunks, err) = drain_stream(p).await;
    assert!(chunks.is_empty());
    let err = err.expect("expected an error");
    let failure = err
        .downcast_ref::<ProviderFailure>()
        .expect("network failure should retain structured provider diagnostics");
    assert_eq!(
        failure.telemetry.failure_kind,
        Some(ProviderFailureKind::TransportError)
    );
}

#[tokio::test]
async fn stream_rejects_eof_without_done() {
    for tail in ["", "\n\n"] {
        for delta in [
            json!({"content": "partial"}),
            json!({"tool_calls": [{"index": 0, "id": "call_0", "function": {"name": "bash", "arguments": "{"}}]}),
        ] {
            let server = MockServer::start().await;
            let body = format!(
                "data: {}{tail}",
                json!({"id": "partial", "choices": [{"index": 0, "delta": delta}]})
            );
            Mock::given(method("POST"))
                .and(path("/chat/completions"))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .expect(1)
                .mount(&server)
                .await;
            let (chunks, error) = drain_stream(provider(server.uri())).await;
            assert_eq!(chunks.len(), 1);
            assert!(
                error.is_some(),
                "early EOF must not complete a partial response"
            );
        }
    }
}

#[tokio::test]
async fn stream_accepts_done_without_final_newline() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_string("data: [DONE]"))
        .mount(&server)
        .await;
    let (_, error) = drain_stream(provider(server.uri())).await;
    assert!(error.is_none());
}

#[tokio::test]
async fn stream_handles_only_done_marker() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string("data: [DONE]\n\n"),
        )
        .mount(&server)
        .await;

    let p = provider(server.uri());
    let (chunks, err) = drain_stream(p).await;
    assert!(err.is_none(), "unexpected error: {err:?}");
    assert!(chunks.is_empty());
}

#[tokio::test]
async fn stream_ignores_comments_and_blanks() {
    let server = MockServer::start().await;
    let chunk_json = json!({
        "id": "test",
        "choices": [{"index": 0, "delta": {"content": "hi"}, "finish_reason": null}]
    })
    .to_string();
    let body = format!(": this is a comment\n\n\ndata: {chunk_json}\n\ndata: [DONE]\n\n");

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string(body),
        )
        .mount(&server)
        .await;

    let p = provider(server.uri());
    let (chunks, err) = drain_stream(p).await;
    assert!(err.is_none(), "unexpected error: {err:?}");
    assert_eq!(chunks.len(), 1);
}

#[tokio::test]
async fn stream_errors_on_malformed_json() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string("data: {invalid json}\n\n"),
        )
        .mount(&server)
        .await;

    let p = provider(server.uri());
    let (_chunks, err) = drain_stream(p).await;
    assert!(err.is_some(), "expected parse error");
}

#[tokio::test]
async fn stream_errors_on_http_failure_status() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(500).set_body_string("server boom"))
        .mount(&server)
        .await;

    let p = provider(server.uri());
    let (_chunks, err) = drain_stream(p).await;
    assert!(err.is_some(), "expected http error");
}
