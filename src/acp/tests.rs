use super::*;
use tokio::io::{duplex, AsyncWriteExt, BufReader};

struct MockSession;

#[async_trait::async_trait]
impl Session for MockSession {
    async fn prompt(&mut self, text: String, turn: Turn) -> Result<&'static str> {
        turn.update(message_chunk(&text));
        let call = serde_json::from_value(json!({"id":"tool","type":"function",
            "function":{"name":"bash","arguments":"{\"command\":\"pwd\"}"}}))?;
        let answer = (turn.resolver())(RuntimePermissionRequest {
            name: "bash".into(),
            call,
            reason: None,
        })
        .await;
        if turn.cancel.is_cancelled() {
            return Ok("cancelled");
        }
        turn.update(message_chunk(
            if answer == RuntimePermissionResponse::Allow {
                "allowed"
            } else {
                "denied"
            },
        ));
        Ok("end_turn")
    }
}

async fn send(w: &mut (impl AsyncWrite + Unpin), frame: Value) {
    w.write_all(format!("{frame}\n").as_bytes()).await.unwrap();
}
async fn read(r: &mut tokio::io::Lines<impl AsyncBufRead + Unpin>) -> Value {
    serde_json::from_str(&r.next_line().await.unwrap().unwrap()).unwrap()
}

#[tokio::test]
async fn dockyard_stdio_session_approval_and_cancel() {
    let (client, server) = duplex(8192);
    let (server_in, server_out) = tokio::io::split(server);
    let task = tokio::spawn(serve(BufReader::new(server_in), server_out, |_| async {
        Ok(("s".into(), Box::new(MockSession) as Box<dyn Session>))
    }));
    let (r, mut w) = tokio::io::split(client);
    let mut r = BufReader::new(r).lines();
    w.write_all(b"broken\n").await.unwrap();
    assert_eq!(read(&mut r).await["error"]["code"], -32700);
    send(&mut w, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}})).await;
    assert_eq!(read(&mut r).await["result"]["protocolVersion"], 1);
    send(&mut w, json!({"jsonrpc":"2.0","id":"2","method":"session/new","params":{"cwd":"/","mcpServers":[]}})).await;
    assert_eq!(
        read(&mut r).await,
        result(&json!("2"), json!({"sessionId":"s"}))
    );
    let text = " Δ\n".repeat(50_000);
    for decision in [
        "allow_once",
        "reject_once",
        "unoffered",
        "malformed",
        "cancel",
        "eof",
    ] {
        send(
            &mut w,
            json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{
            "sessionId":"s","prompt":[{"type":"text","text":text}]}}),
        )
        .await;
        let update = read(&mut r).await;
        assert_eq!(update["method"], "session/update");
        assert_eq!(update["params"]["update"]["content"]["text"], text);
        let permission = read(&mut r).await;
        assert_eq!(permission["method"], "session/request_permission");
        assert_eq!(permission["params"]["toolCall"]["toolCallId"], "tool");
        if decision == "eof" {
            w.shutdown().await.unwrap();
            assert_eq!(
                read(&mut r).await,
                result(&json!(3), json!({"stopReason":"cancelled"}))
            );
            assert!(r.next_line().await.unwrap().is_none());
            break;
        } else if decision == "cancel" {
            send(
                &mut w,
                json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s"}}),
            )
            .await;
            assert_eq!(
                read(&mut r).await,
                result(&json!(3), json!({"stopReason":"cancelled"}))
            );
        } else {
            let mut reply = json!({"jsonrpc":"2.0","id":permission["id"]});
            if decision != "malformed" {
                reply["result"] = json!({"outcome":{"outcome":"selected","optionId":decision}});
            }
            send(&mut w, reply).await;
            assert_eq!(
                read(&mut r).await["params"]["update"]["content"]["text"],
                if decision == "allow_once" {
                    "allowed"
                } else {
                    "denied"
                }
            );
            assert_eq!(
                read(&mut r).await,
                result(&json!(3), json!({"stopReason":"end_turn"}))
            );
        }
    }
    task.await.unwrap().unwrap();
}

#[test]
fn prompt_blocks_keep_every_character_or_fail_explicitly() {
    assert_eq!(
        prompt_text(
            &json!({"prompt":[{"type":"text","text":"  α\n"},{"type":"text","text":"\nβ  "}]})
        )
        .unwrap(),
        "  α\n\nβ  "
    );
    assert!(prompt_text(
        &json!({"prompt":[{"type":"text","text":"first"},{"type":"image","data":"AA=="}]})
    )
    .is_err());
}

#[tokio::test]
async fn outstanding_permissions_are_independently_correlated_and_revoked() {
    let (output, mut frames) = mpsc::unbounded_channel();
    let turn = Turn {
        session: "s".into(),
        id: json!(1),
        cancel: CancellationToken::new(),
        callbacks: Callbacks::default(),
        output,
    };
    let resolver = turn.resolver();
    let request = |id| RuntimePermissionRequest {
        name: "bash".into(),
        reason: None,
        call: serde_json::from_value(
            json!({"id":id,"type":"function","function":{"name":"bash","arguments":"{}"}}),
        )
        .unwrap(),
    };
    let first = tokio::spawn(resolver(request("a")));
    let a = frames.recv().await.unwrap();
    let second = tokio::spawn(resolver(request("b")));
    let b = frames.recv().await.unwrap();
    assert_ne!(a["id"], b["id"]);
    assert_eq!(b["params"]["toolCall"]["toolCallId"], "b");
    resolve_callback(
        &turn.callbacks,
        &json!({"jsonrpc":"2.0","id":b["id"],"result":{"outcome":{"outcome":"selected","optionId":"allow_once"}}}),
    );
    assert_eq!(second.await.unwrap(), RuntimePermissionResponse::Allow);
    turn.cancel.cancel();
    assert_eq!(
        first.await.unwrap(),
        RuntimePermissionResponse::Deny { guidance: None }
    );
    resolve_callback(
        &turn.callbacks,
        &json!({"jsonrpc":"2.0","id":a["id"],"result":{"outcome":{"outcome":"selected","optionId":"allow_once"}}}),
    );
    assert!(turn.callbacks.lock().is_empty());
}

#[test]
fn streamed_redaction_survives_provider_chunk_boundaries() {
    let credential = "example multiword credential";
    crate::secret_io::register_credential(credential);
    let text = format!("Hello world. {credential}\nAPI_KEY = \"private value\"\nDone.");
    let mut stream = crate::secret_io::RedactedStream::default();
    let mut output = String::new();
    for ch in text.chars() {
        output.push_str(&stream.push(&ch.to_string()));
    }
    output.push_str(&stream.finish());
    assert_eq!(output, crate::secret_io::redact(text));
    assert!(!output.contains(credential));
}

#[test]
fn approval_details_mask_secrets_and_keep_command_structure() {
    let call = serde_json::from_value(json!({"id":"tool","type":"function",
        "function":{"name":"bash","arguments":r#"{"command":"TOKEN=private run","description":"review"}"#}})).unwrap();
    let info = tool_info(&call);
    assert_eq!(
        info["rawInput"]["command"],
        "TOKEN=[REDACTED: credential] run"
    );
    assert_eq!(info["rawInput"]["description"], "review");
}
