//! Inspect the executable's complete stdout stream, including startup and EOF.
use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

#[tokio::test]
async fn missing_session_is_a_correlated_error_on_a_clean_wire_in_both_modes() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    for isolated in [false, true] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_heddle"));
        command.args(["acp", "--stdio"]);
        let trace_path = cwd.join("acp.jsonl");
        if isolated {
            command.args(["--process-per-session", "--trace-acp", "-"]);
        } else {
            command.arg("--trace-acp").arg(&trace_path);
        }
        let mut child = command
            .current_dir(&cwd)
            .env("HEDDLE_HOME", cwd.join("state"))
            .env("HEDDLE_DEBUG", "config")
            .env_remove("HEDDLE_DEBUG_FILE")
            .env("OPENROUTER_API_KEY", "fixture-credential")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut frames = BufReader::new(child.stdout.take().unwrap()).lines();
        tokio::time::timeout(Duration::from_secs(10), async {
            for (method, id, params) in [
                ("initialize", json!(1), json!({"protocolVersion":1,"clientCapabilities":{}})),
                ("session/load", json!("saved"), json!({"sessionId":"34567890-1234-4567-8901-123456789abc","cwd":cwd,"mcpServers":[]})),
            ] {
                let request = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
                input.write_all(format!("{request}\n").as_bytes()).await.unwrap();
                let line = frames.next_line().await.unwrap().unwrap();
                let frame: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(frame["id"], id);
                assert_eq!(frame["jsonrpc"], "2.0");
                if method == "initialize" {
                    assert_eq!(frame["result"]["agentCapabilities"]["loadSession"], true);
                } else {
                    assert_eq!(frame["error"],json!({"code":-32602,"message":"session not found"}));
                    assert!(frame.get("result").is_none());
                }
            }
            drop(input);
            assert!(frames.next_line().await.unwrap().is_none());
            let output = child.wait_with_output().await.unwrap();
            assert!(output.status.success());
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(stderr.contains("[heddle:config]"));
            let records = if isolated {
                stderr.lines().filter(|s| s.starts_with('{')).collect::<Vec<_>>().join("\n")
            } else {
                std::fs::read_to_string(&trace_path).unwrap()
            };
            let envelope: Value = serde_json::from_str(&records).unwrap();
            assert_eq!(envelope["truncated"], false);
            let records: Vec<_> = envelope["events"].as_array().unwrap().iter().map(|e| &e["payload"]).collect();
            assert_eq!(records.len(), 4);
            assert_eq!(records[0]["frame"]["method"], "initialize");
            assert_eq!(records[1]["direction"], "out");
            assert_eq!(records[2]["frame"]["method"], "session/load");
            assert_eq!(records[3]["frame"]["error"]["code"], -32602);
        }).await.expect("ACP did not drain and close");
    }
}
