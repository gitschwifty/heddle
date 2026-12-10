use super::*;
use tokio::io::{duplex, AsyncWriteExt, BufReader};

struct MockSession;

#[async_trait::async_trait]
impl Session for MockSession {
    async fn replay(&mut self, _: &std::path::Path, sid: &str, output: &Output) -> Result<()> {
        output.send(update_frame(sid, message_chunk("history")))?;
        Ok(())
    }
    async fn prompt(&mut self, text: String, turn: Turn) -> Result<&'static str> {
        turn.update(message_chunk(&text));
        let call = serde_json::from_value(json!({"id":"tool","type":"function",
            "function":{"name":"bash","arguments":"{\"command\":\"pwd\"}"}}))?;
        let mut started = tool_info(&call);
        let answer = (turn.resolver())(RuntimePermissionRequest {
            name: "bash".into(),
            call,
            reason: None,
        })
        .await;
        if turn.cancel.is_cancelled() {
            return Ok("cancelled");
        }
        if matches!(
            answer,
            RuntimePermissionResponse::Allow | RuntimePermissionResponse::Always
        ) {
            started["sessionUpdate"] = json!("tool_call");
            started["status"] = json!("in_progress");
            turn.update(started);
            turn.update(tool_result("tool".into(), "/fixture".into()));
        }
        turn.update(message_chunk(match answer {
            RuntimePermissionResponse::Allow => "allowed",
            RuntimePermissionResponse::Always => "always",
            RuntimePermissionResponse::Deny { .. } => "denied",
        }));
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
    let task = tokio::spawn(serve(
        BufReader::new(server_in),
        server_out,
        None,
        32,
        |_, _| async { Ok(("s".into(), Box::new(MockSession) as Box<dyn Session>)) },
    ));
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
        "allow_always",
        "reject_once",
        "cancelled_outcome",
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
        assert_eq!(permission["params"]["toolCall"]["name"], "bash");
        assert_eq!(permission["params"]["toolCall"]["kind"], "execute");
        assert_eq!(
            permission["params"]["toolCall"]["rawInput"],
            json!({"command":"pwd"})
        );
        assert!(permission["params"]["options"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["optionId"] == "allow_always" && o["kind"] == "allow_always"));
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
            if decision == "cancelled_outcome" {
                reply["result"] = json!({"outcome":{"outcome":"cancelled"}});
            } else if decision != "malformed" {
                reply["result"] = json!({"outcome":{"outcome":"selected","optionId":decision}});
            }
            send(&mut w, reply).await;
            if matches!(decision, "allow_once" | "allow_always") {
                assert_eq!(
                    read(&mut r).await["params"]["update"]["status"],
                    "in_progress"
                );
                assert_eq!(
                    read(&mut r).await["params"]["update"]["status"],
                    "completed"
                );
            }
            assert_eq!(
                read(&mut r).await["params"]["update"]["content"]["text"],
                match decision {
                    "allow_once" => "allowed",
                    "allow_always" => "always",
                    _ => "denied",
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
    let (output, mut frames) = Output::channel();
    let turn = Turn {
        session: "s".into(),
        id: json!(1),
        cancel: CancellationToken::new(),
        callbacks: Callbacks::default(),
        output,
        failure: Default::default(),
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

#[tokio::test]
async fn load_replays_before_reply_and_leaves_session_promptable() {
    let (peer, server) = duplex(8192);
    let (input, output) = tokio::io::split(server);
    let task = tokio::spawn(serve(
        BufReader::new(input),
        output,
        None,
        32,
        |_, requested| async move {
            let sid = requested.ok_or_else(|| anyhow!("expected load"))?;
            Ok((sid, Box::new(MockSession) as Box<dyn Session>))
        },
    ));
    let (input, mut output) = tokio::io::split(peer);
    let mut input = BufReader::new(input).lines();
    send(
        &mut output,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}),
    )
    .await;
    assert_eq!(
        read(&mut input).await["result"]["agentCapabilities"]["loadSession"],
        true
    );
    let sid = "34567890-1234-4567-8901-123456789abc";
    let params = json!({"cwd":"/","mcpServers":[],"sessionId":sid});
    send(&mut output, json!({"jsonrpc":"2.0","id":"prefix","method":"session/load","params":{"cwd":"/","sessionId":"34567890","mcpServers":[]}})).await;
    assert_eq!(read(&mut input).await["error"]["code"], -32602);
    for id in [2, 3] {
        send(
            &mut output,
            json!({"jsonrpc":"2.0","id":id,"method":"session/load","params":params}),
        )
        .await;
        let update = read(&mut input).await;
        assert_eq!(update["params"]["sessionId"], sid);
        assert_eq!(update["params"]["update"], message_chunk("history"));
        assert_eq!(read(&mut input).await, result(&json!(id), json!({})));
    }
    send(&mut output,json!({"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"next"}]}})).await;
    assert_eq!(
        read(&mut input).await["params"]["update"],
        message_chunk("next")
    );
    assert_eq!(read(&mut input).await["params"]["toolCall"]["name"], "bash");
    send(
        &mut output,
        json!({"jsonrpc":"2.0","id":"busy","method":"session/load","params":params}),
    )
    .await;
    let busy = read(&mut input).await;
    assert_eq!(busy["id"], "busy");
    assert_eq!(busy["error"]["code"], -32000);
    send(
        &mut output,
        json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}}),
    )
    .await;
    assert_eq!(
        read(&mut input).await,
        result(&json!(4), json!({"stopReason":"cancelled"}))
    );
    output.shutdown().await.unwrap();
    task.await.unwrap().unwrap();
}

#[test]
fn client_launch_arguments_match_dockyard_and_conclave() {
    use clap::Parser;
    let launch = Launch::try_parse_from([
        "acp",
        "--stdio",
        "--process-per-session",
        "--sandbox",
        "--agent",
        "reviewer",
        "--add-dir",
        "/one",
        "--add-dir",
        "/two",
        "--dangerously-skip-permissions",
    ])
    .unwrap();
    assert!(
        launch.stdio && launch.process_per_session && launch.sandbox && launch.skip_permissions
    );
    assert_eq!(launch.agent.as_deref(), Some("reviewer"));
    assert_eq!(
        launch.add_dir,
        vec![PathBuf::from("/one"), PathBuf::from("/two")]
    );
}

#[tokio::test]
async fn persisted_history_is_complete_and_workspace_bound() {
    use crate::session::jsonl::acp_history;
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let sid = "34567890-1234-4567-8901-123456789abc";
    let path = cwd.join(format!("{sid}.jsonl"));
    let mut file = std::fs::File::create(&path).unwrap();
    for record in [
        json!({"type":"session_meta","id":sid,"cwd":cwd,"model":"test","created":"","heddle_version":"test"}),
        json!({"role":"user","content":"before"}),
        json!({"role":"assistant","tool_calls":[{"id":"tool","type":"function","function":{"name":"bash","arguments":"{}"}}]}),
        json!({"type":"context_reset"}),
        json!({"role":"user","content":"after"}),
    ] {
        writeln!(file, "{record}").unwrap();
    }
    let (_, full) = acp_history(&path, sid, &cwd, false).unwrap();
    assert_eq!(
        full.iter().map(Message::role).collect::<Vec<_>>(),
        ["user", "assistant", "tool", "user"]
    );
    assert!(full[2].content_str().unwrap().contains("interrupted"));
    let (tx, mut frames) = Output::channel();
    for message in full {
        replay_message(message, sid, &tx).await.unwrap();
    }
    let updates: Vec<_> = std::iter::from_fn(|| frames.try_recv().ok()).collect();
    assert_eq!(
        updates[0]["params"]["update"]["sessionUpdate"],
        "user_message_chunk"
    );
    assert_eq!(updates[1]["params"]["update"]["toolCallId"], "tool");
    assert_eq!(updates[2]["params"]["update"]["status"], "failed");
    assert_eq!(updates[3]["params"]["update"]["content"]["text"], "after");
    let (_, active) = acp_history(&path, sid, &cwd, true).unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].content_str(), Some("after"));
    assert!(acp_history(&path, sid, cwd.parent().unwrap(), false).is_err());
    assert!(acp_history(&path, "34567890", &cwd, false).is_err());
    writeln!(file, "broken").unwrap();
    assert!(acp_history(&path, sid, &cwd, true).is_err());
}

#[test]
fn client_policy_requests_even_local_reads_and_preserves_denials() {
    use crate::config::{ApprovalMode, PermissionsLayer};
    use crate::permissions::checker::Decision;
    let policy = [PermissionsLayer {
        allow: vec![],
        ask: vec![],
        deny: vec!["bash".into()],
    }];
    let mut checker =
        crate::permissions::PermissionChecker::new(ApprovalMode::Suggest, Some(&policy), None);
    checker.require_client_approval = true;
    assert_eq!(
        checker.check_interactive("read_file", None).decision,
        Decision::Ask
    );
    checker.approve_action("read_file", None);
    assert_eq!(
        checker.check_interactive("read_file", None).decision,
        Decision::Allow
    );
    checker.approve_action("bash", None);
    assert_eq!(
        checker.check_interactive("bash", None).decision,
        Decision::Deny
    );
}

#[tokio::test]
async fn invalid_envelopes_cannot_dispatch_and_notifications_have_no_reply() {
    let (client, server) = duplex(8192);
    let (input, output) = tokio::io::split(server);
    let task = tokio::spawn(serve(
        BufReader::new(input),
        output,
        None,
        32,
        |_, _| async { panic!("invalid session request reached session creation") },
    ));
    let (r, mut w) = tokio::io::split(client);
    let mut r = BufReader::new(r).lines();
    for (frame, code) in [
        (
            json!({"jsonrpc":"2.0","id":"a","method":"initialize","params":{"protocolVersion":1},"result":{}}),
            -32600,
        ),
        (
            json!({"jsonrpc":"2.0","id":"a","method":"initialize","params":false}),
            -32602,
        ),
        (
            json!({"jsonrpc":"2.0","id":"a","method":"initialize","params":{"protocolVersion":"1"}}),
            -32602,
        ),
    ] {
        send(&mut w, frame).await;
        let reply = read(&mut r).await;
        assert_eq!(reply["id"], "a");
        assert_eq!(reply["error"]["code"], code);
        assert!(reply.get("result").is_none());
    }
    send(
        &mut w,
        json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"unknown"}}),
    )
    .await;
    send(
        &mut w,
        json!({"jsonrpc":"2.0","id":99,"method":"initialize","params":{"protocolVersion":1}}),
    )
    .await;
    assert_eq!(read(&mut r).await["id"], 99);
    send(&mut w,json!({"jsonrpc":"2.0","id":100,"method":"session/new","params":{"cwd":"/","mcpServers":{}}})).await;
    assert_eq!(read(&mut r).await["error"]["code"], -32602);
    w.shutdown().await.unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn protocol_writer_is_isolated_from_ordinary_stdout() {
    const CHILD: &str = "HEDDLE_TEST_ACP_PRIVATE_STDOUT";
    if std::env::var_os(CHILD).is_some() {
        let mut wire = protocol_output().unwrap();
        println!("incidental stdout canary");
        wire.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n")
            .await
            .unwrap();
        wire.flush().await.unwrap();
        return;
    }
    // Changing stdout is process-wide. Keep the parent test runner untouched.
    let output = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "acp::tests::protocol_writer_is_isolated_from_ordinary_stdout",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .await
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#));
    assert!(!stdout.contains("incidental stdout canary"));
    assert!(String::from_utf8(output.stderr)
        .unwrap()
        .contains("incidental stdout canary"));
}

#[tokio::test]
async fn replay_client_permission_transcript_and_compare_complete_trace() {
    const FIXTURE: &str = include_str!("../../tests/fixtures/acp/permission-turn.jsonl");
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("wire.jsonl");
    let digest = fixture_lock(temp.path());
    let trace = trace::Trace::open(&path, "assistant", None).unwrap();
    let (peer, server) = duplex(8192);
    let (input, output) = tokio::io::split(server);
    let task = tokio::spawn(serve(
        BufReader::new(input),
        output,
        Some(trace),
        32,
        |_, _| async {
            Ok((
                "fixture-session".into(),
                Box::new(MockSession) as Box<dyn Session>,
            ))
        },
    ));
    let (input, mut output) = tokio::io::split(peer);
    let mut input = BufReader::new(input).lines();
    let mut expected = Vec::new();
    let mut callback = None;
    for line in FIXTURE.lines() {
        let mut record: Value = serde_json::from_str(line).unwrap();
        let inbound = record["direction"] == "in";
        let frame = &mut record["frame"];
        if inbound {
            if frame["method"] == "session/new" {
                assert_eq!(frame["params"]["cwd"], "$cwd");
                frame["params"]["cwd"] = json!(temp.path().canonicalize().unwrap());
            }
            if frame["id"] == "$permission" {
                frame["id"] = callback.take().expect("permission reply without request");
            }
            send(&mut output, frame.clone()).await;
        } else {
            let actual = read(&mut input).await;
            if frame["id"] == "$permission" {
                assert!(actual["id"].is_string());
                assert!(callback.replace(actual["id"].clone()).is_none());
                frame["id"] = actual["id"].clone();
            }
            if frame.pointer("/result/agentInfo/version") == Some(&json!("$version")) {
                frame["result"]["agentInfo"]["version"] = json!(env!("CARGO_PKG_VERSION"));
            }
            assert_eq!(&actual, &*frame);
        }
        expected.push(record);
    }
    assert!(callback.is_none());
    output.shutdown().await.unwrap();
    assert!(input.next_line().await.unwrap().is_none());
    task.await.unwrap().unwrap();
    let data = std::fs::read_to_string(path).unwrap();
    let envelope: Value = serde_json::from_str(&data).unwrap();
    assert_eq!(envelope["cladding_lock_sha384"], digest);
    let (_, actual) = trace::records(envelope).unwrap();
    assert_eq!(actual, expected);

    let replay_path = temp.path().join("replay.jsonl");
    let lock = cladding::load(temp.path()).unwrap();
    let replay_trace = trace::Trace::open(&replay_path, "assistant", lock.clone()).unwrap();
    let wire = |direction: &str| {
        actual
            .iter()
            .filter(|r| r["direction"] == direction)
            .map(|r| format!("{}\n", r["frame"]))
            .collect::<String>()
    };
    let mut replayed = Vec::new();
    replay::run(
        data.as_bytes(),
        wire("in").as_bytes(),
        &mut replayed,
        lock.as_deref(),
        Some(&replay_trace),
    )
    .await
    .unwrap();
    replay_trace.finish(true).await.unwrap();
    assert_eq!(replayed, wire("out").as_bytes());
    let envelope: Value = serde_json::from_slice(&std::fs::read(replay_path).unwrap()).unwrap();
    assert_eq!(envelope["cladding_lock_sha384"], digest);
    assert_eq!(trace::records(envelope).unwrap().1, actual);
    let mut output = Vec::new();
    let different_digest = "0".repeat(96);
    let error = replay::run(
        data.as_bytes(),
        wire("in").as_bytes(),
        &mut output,
        Some(&different_digest),
        None,
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("cladding.lock digest conflicts"));
    assert!(output.is_empty());
}

fn fixture_lock(dir: &Path) -> &'static str {
    std::fs::write(
        dir.join("cladding.lock"),
        include_bytes!("../../tests/fixtures/acp/cladding.lock"),
    )
    .unwrap();
    "1fe34785cc372f376dff46590f019dea67651229b7bbf6c18f8e8b7d3de5a7288903b693f21aaac04f2c42b4d6c2e9dd"
}

#[test]
fn verifies_cladding_lock_and_rejects_tampering() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(cladding::load(dir.path()).unwrap(), None);
    let digest = fixture_lock(dir.path());
    assert_eq!(cladding::load(dir.path()).unwrap().as_deref(), Some(digest));
    let path = dir.path().join("cladding.lock");
    let original = std::fs::read_to_string(&path).unwrap();
    for (tampered, error) in [
        (
            original.replace("strict", "loose"),
            "manifest_sha384 mismatch",
        ),
        (
            original.replace("\"strict\"", "\"strict\", \"stockade_profile\": \"strict\""),
            "duplicate",
        ),
        (
            original.replace(digest, &"0".repeat(96)),
            "manifest_sha384 mismatch",
        ),
    ] {
        std::fs::write(&path, tampered).unwrap();
        assert!(format!("{:#}", cladding::load(dir.path()).unwrap_err()).contains(error));
    }
}

#[tokio::test]
async fn stdio_launch_verifies_lock_for_live_and_offline_runs() {
    const CHILD_MODE: &str = "HEDDLE_TEST_ACP_LOCK_MODE";
    if let Ok(mode) = std::env::var(CHILD_MODE) {
        use clap::Parser;
        let mut args = vec!["acp", "--stdio", "--trace-acp"];
        if mode == "replay" {
            args.extend(["replay.jsonl", "--replay", "live.jsonl"]);
        } else {
            args.push("live.jsonl");
        }
        run_stdio(Launch::try_parse_from(args).unwrap())
            .await
            .unwrap();
        return;
    }

    async fn launch(dir: &Path, mode: &str) -> std::process::Output {
        use std::process::Stdio;
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "acp::tests::stdio_launch_verifies_lock_for_live_and_offline_runs",
                "--nocapture",
            ])
            .current_dir(dir)
            .env(CHILD_MODE, mode)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let input =
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}});
        if let Err(e) = child
            .stdin
            .take()
            .unwrap()
            .write_all(format!("{input}\n").as_bytes())
            .await
        {
            assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe);
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), child.wait_with_output())
            .await
            .unwrap()
            .unwrap()
    }

    let dir = tempfile::tempdir().unwrap();
    let digest = fixture_lock(dir.path());
    for mode in ["live", "replay"] {
        let output = launch(dir.path(), mode).await;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let data = std::fs::read(dir.path().join(format!("{mode}.jsonl"))).unwrap();
        let trace: Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(trace["cladding_lock_sha384"], digest);
    }
    let path = dir.path().join("cladding.lock");
    let tampered = std::fs::read_to_string(&path)
        .unwrap()
        .replace("strict", "loose");
    std::fs::write(&path, tampered).unwrap();
    for mode in ["live", "replay"] {
        let output = launch(dir.path(), mode).await;
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("manifest_sha384 mismatch"));
    }
}

#[tokio::test]
async fn prompt_overflow_drains_queued_updates_before_reporting_error() {
    struct Burst;
    #[async_trait::async_trait]
    impl Session for Burst {
        async fn replay(&mut self, _: &Path, _: &str, _: &Output) -> Result<()> {
            Ok(())
        }

        async fn prompt(&mut self, _: String, turn: Turn) -> Result<&'static str> {
            for i in 0..=framing::QUEUE_FRAMES {
                turn.update(
                    json!({"sessionUpdate":"tool_call_update","toolCallId":"tool",
                    "status":"in_progress","_meta":{"elapsedMs":i}}),
                );
            }
            assert!(turn.cancel.is_cancelled());
            Ok("cancelled")
        }
    }

    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        let dir = tempfile::tempdir().unwrap();
        let (peer, server) = duplex(2048);
        let (input, output) = tokio::io::split(server);
        let task = tokio::spawn(serve(BufReader::new(input), output, None, 1, |_, _| async {
            Ok(("s".into(), Box::new(Burst) as Box<dyn Session>))
        }));
        let (input, mut output) = tokio::io::split(peer);
        let mut input = BufReader::new(input).lines();
        send(&mut output, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}})).await;
        assert_eq!(read(&mut input).await["id"], 1);
        send(&mut output, json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":dir.path(),"mcpServers":[]}})).await;
        assert_eq!(read(&mut input).await["result"]["sessionId"], "s");
        send(&mut output, json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"s","prompt":[]}})).await;
        for i in 0..framing::QUEUE_FRAMES {
            let update = read(&mut input).await;
            assert_eq!(update["params"]["update"]["_meta"]["elapsedMs"], i);
        }
        let reply = read(&mut input).await;
        assert_eq!(reply["id"], 3);
        assert_eq!(reply["error"]["code"], -32010);
        assert!(reply["error"]["message"].as_str().unwrap().contains("queued frame budget"));
        output.shutdown().await.unwrap();
        task.await.unwrap().unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn frame_budget_distinguishes_exact_eof_and_overflow_before_delimiter() {
    let mut exact = FrameReader::new(&b"abcd"[..], 4);
    assert_eq!(exact.next_line().await.unwrap().as_deref(), Some("abcd"));
    assert!(exact.next_line().await.unwrap().is_none());
    let mut over = FrameReader::new(&b"abcde\nok\n"[..], 4);
    assert!(over
        .next_line()
        .await
        .unwrap_err()
        .to_string()
        .contains("frame byte budget"));
    assert_eq!(over.next_line().await.unwrap().as_deref(), Some("ok"));
}

#[tokio::test]
async fn offline_replay_matches_both_permission_turns() {
    let fixture = include_str!("../../tests/fixtures/acp/offline-multiturn.ndjson");
    let records: Vec<Value> = fixture
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let wire = |direction: &str| {
        records
            .iter()
            .filter(|r| r["direction"] == direction)
            .map(|r| format!("{}\n", r["frame"]))
            .collect::<String>()
    };
    let input = wire("in");
    let mut output = Vec::new();
    replay::run(
        fixture.as_bytes(),
        input.as_bytes(),
        &mut output,
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(String::from_utf8(output).unwrap(), wire("out"));
}

#[tokio::test]
async fn setup_reserves_capacity_before_open_and_close_releases_it() {
    let dir = tempfile::tempdir().unwrap();
    let (peer, server) = duplex(8192);
    let (r, w) = tokio::io::split(server);
    let gate = Arc::new(tokio::sync::Notify::new());
    let open = gate.clone();
    let server = tokio::spawn(serve(BufReader::new(r), w, None, 1, move |_, _| {
        let gate = open.clone();
        async move {
            gate.notified().await;
            Ok(("s".into(), Box::new(MockSession) as Box<dyn Session>))
        }
    }));
    let (r, mut w) = tokio::io::split(peer);
    let mut r = BufReader::new(r).lines();
    send(
        &mut w,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}),
    )
    .await;
    read(&mut r).await;
    let create = |id| json!({"jsonrpc":"2.0","id":id,"method":"session/new","params":{"cwd":dir.path(),"mcpServers":[]}});
    send(&mut w, create(2)).await;
    send(&mut w, create(3)).await;
    assert_eq!(read(&mut r).await["error"]["code"], -32011);
    gate.notify_one();
    assert_eq!(read(&mut r).await["result"]["sessionId"], "s");
    send(
        &mut w,
        json!({"jsonrpc":"2.0","id":4,"method":"session/close","params":{"sessionId":"s"}}),
    )
    .await;
    assert!(read(&mut r).await["result"].is_object());
    gate.notify_one();
    send(&mut w, create(5)).await;
    assert_eq!(read(&mut r).await["result"]["sessionId"], "s");
    drop(w);
    drop(r);
    server.await.unwrap().unwrap();
}

#[test]
fn spindle_context_is_inlined_in_block_order_without_fetching() {
    let blocks = json!({"prompt":[{"type":"text","text":"before"},{"type":"resource","resource":{"uri":"spindle://pack/a","text":"resource text"}},{"type":"text","text":"after"}]});
    assert_eq!(
        prompt_text(&blocks).unwrap(),
        "before\nresource text\nafter"
    );
}

#[test]
fn trace_redacts_unregistered_fixture_bearer() {
    let raw = "Authorization: Bearer fake-fixture-credential";
    assert!(!redact(raw.to_owned()).contains("fake-fixture-credential"));
    let mut stream = RedactedStream::default();
    let mut rendered = stream.push("Authoriza");
    rendered.push_str(&stream.push("tion: Bearer fake-fixture-credential"));
    rendered.push_str(&stream.finish());
    assert!(!rendered.contains("fake-fixture-credential"));
}

#[tokio::test]
async fn mismatch_identifies_record_without_echoing_private_input() {
    let fixture = include_bytes!("../../tests/fixtures/acp/offline-multiturn.ndjson");
    let mut output = Vec::new();
    let input = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"private-fixture\"}\n";
    let error = replay::run(&fixture[..], &input[..], &mut output, None, None)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("record 1"));
    let output = String::from_utf8(output).unwrap();
    assert!(output.contains("-32012") && !output.contains("private-fixture"));
}

#[tokio::test]
async fn unrelated_session_can_prompt_while_first_waits_for_approval() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (peer, server) = duplex(8192);
    let (r, w) = tokio::io::split(server);
    let next = AtomicUsize::new(1);
    let server = tokio::spawn(serve(BufReader::new(r), w, None, 2, move |_, _| {
        let id = next.fetch_add(1, Ordering::Relaxed).to_string();
        async move { Ok((id, Box::new(MockSession) as Box<dyn Session>)) }
    }));
    let (r, mut w) = tokio::io::split(peer);
    let mut r = BufReader::new(r).lines();
    send(
        &mut w,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}),
    )
    .await;
    read(&mut r).await;
    for sid in ["1", "2"] {
        send(&mut w,json!({"jsonrpc":"2.0","id":"new","method":"session/new","params":{"cwd":std::env::current_dir().unwrap(),"mcpServers":[]}})).await;
        assert_eq!(read(&mut r).await["result"]["sessionId"], sid);
        send(&mut w,json!({"jsonrpc":"2.0","id":sid,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"hello"}]}})).await;
        let permission = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            read(&mut r).await;
            read(&mut r).await
        })
        .await
        .unwrap();
        assert_eq!(permission["method"], "session/request_permission");
        assert_eq!(permission["params"]["sessionId"], sid);
    }
    w.shutdown().await.unwrap();
    while r.next_line().await.unwrap().is_some() {}
    server.await.unwrap().unwrap();
}
