//! Each session owns its child process and working directory.
use super::*;
use std::process::Stdio;

use tokio::process::{Child, ChildStdin, ChildStdout, Command};

struct Worker {
    child: Child,
    writer: ChildStdin,
    reader: FrameReader<BufReader<ChildStdout>>,
    cwd: PathBuf,
    info: Option<Value>,
}

async fn send(writer: &mut (impl AsyncWrite + Unpin), frame: Value) -> Result<()> {
    let line = serde_json::to_vec(&frame)?;
    anyhow::ensure!(
        line.len() <= FRAME_BYTES,
        "ACP worker frame byte budget exceeded"
    );
    writer.write_all(&line).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await?;
    Ok(())
}

async fn receive(reader: &mut FrameReader<impl AsyncBufRead + Unpin>) -> Result<Value> {
    let line = reader
        .next_line()
        .await?
        .ok_or_else(|| anyhow!("ACP worker closed its output"))?;
    Ok(serde_json::from_str(&line)?)
}

fn response(frame: Value, expected_id: &Value) -> Result<Value> {
    anyhow::ensure!(
        frame["jsonrpc"] == "2.0" && &frame["id"] == expected_id,
        "unexpected ACP worker response"
    );
    anyhow::ensure!(
        frame.get("method").is_none()
            && frame.get("params").is_none()
            && (frame.get("result").is_some() != frame.get("error").is_some()),
        "invalid ACP worker response envelope"
    );
    if let Some(error) = frame.get("error") {
        let code = error["code"]
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .ok_or_else(|| anyhow!("invalid ACP worker error code"))?;
        let message = error["message"]
            .as_str()
            .ok_or_else(|| anyhow!("invalid ACP worker error message"))?
            .to_owned();
        return Err(WorkerError { code, message }.into());
    }
    frame
        .get("result")
        .cloned()
        .ok_or_else(|| anyhow!("missing ACP worker result"))
}

fn request(method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0","id":1,"method":method,"params":params})
}

pub(super) async fn open(
    launch: &Launch,
    cwd: PathBuf,
    resume: Option<String>,
) -> Result<(String, Box<dyn Session>)> {
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.args(["acp", "--stdio", "--session-worker"]);
    if launch.sandbox {
        cmd.arg("--sandbox");
    }
    if launch.skip_permissions {
        cmd.arg("--dangerously-skip-permissions");
    }
    if let Some(name) = &launch.agent {
        cmd.arg("--agent").arg(name);
    }
    for path in &launch.add_dir {
        cmd.arg("--add-dir").arg(path);
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let writer = child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("missing worker stdin"))?;
    let reader = FrameReader::new(
        BufReader::new(
            child
                .stdout
                .take()
                .ok_or_else(|| anyhow!("missing worker stdout"))?,
        ),
        FRAME_BYTES,
    );
    let mut worker = Worker {
        child,
        reader,
        writer,
        info: None,
        cwd,
    };
    send(
        &mut worker.writer,
        request(
            "initialize",
            json!({"protocolVersion":1,"clientCapabilities":{}}),
        ),
    )
    .await?;
    let init = response(receive(&mut worker.reader).await?, &json!(1))?;
    anyhow::ensure!(
        init["protocolVersion"] == 1,
        "unexpected worker protocol version"
    );
    let sid = match resume {
        Some(sid) => sid, // serve calls replay before acknowledging this load.
        None => {
            send(
                &mut worker.writer,
                request("session/new", json!({"cwd":worker.cwd,"mcpServers":[]})),
            )
            .await?;
            let body = response(receive(&mut worker.reader).await?, &json!(1))?;
            worker.info = body.get("_meta").cloned();
            body["sessionId"]
                .as_str()
                .ok_or_else(|| anyhow!("missing worker session ID"))?
                .to_owned()
        }
    };
    Ok((sid, Box::new(worker)))
}

#[async_trait::async_trait]
impl Session for Worker {
    fn info(&self) -> Option<Value> {
        self.info.clone()
    }
    async fn close(mut self: Box<Self>) -> Result<()> {
        drop(self.writer);
        let status = match tokio::time::timeout(
            std::time::Duration::from_secs(5),
            self.child.wait(),
        )
        .await
        {
            Ok(result) => result?,
            Err(_) => {
                self.child.kill().await?;
                bail!("ACP worker shutdown timed out");
            }
        };
        anyhow::ensure!(status.success(), "ACP worker exited with {status}");
        Ok(())
    }

    async fn replay(&mut self, cwd: &Path, sid: &str, output: &Output) -> Result<()> {
        anyhow::ensure!(cwd == self.cwd, "session workspace mismatch");
        send(
            &mut self.writer,
            request(
                "session/load",
                json!({"cwd":cwd,"sessionId":sid,"mcpServers":[]}),
            ),
        )
        .await?;
        loop {
            let frame = receive(&mut self.reader).await?;
            if frame["jsonrpc"] == "2.0"
                && frame.get("id").is_none()
                && frame["method"] == "session/update"
                && frame["params"]["sessionId"] == sid
            {
                output.send_reliable(frame).await?;
            } else {
                response(frame, &json!(1))?;
                return Ok(());
            }
        }
    }

    async fn prompt(&mut self, text: String, turn: Turn) -> Result<&'static str> {
        send(
            &mut self.writer,
            json!({"jsonrpc":"2.0","id":turn.id,"method":"session/prompt",
                "params":{"sessionId":turn.session,"prompt":[{"type":"text","text":text}]}}),
        )
        .await?;
        let result = relay_prompt(&mut self.reader, &mut self.writer, turn).await;
        if result.as_ref().is_err_and(|e| !e.is::<WorkerError>()) {
            self.child.kill().await?;
        }
        result
    }
}

async fn relay_prompt(
    reader: &mut FrameReader<impl AsyncBufRead + Unpin>,
    writer: &mut (impl AsyncWrite + Unpin),
    turn: Turn,
) -> Result<&'static str> {
    let mut approvals = JoinSet::new();
    let mut cancelling = false;
    let cancel_deadline = tokio::time::sleep(std::time::Duration::ZERO);
    tokio::pin!(cancel_deadline);
    loop {
        tokio::select! {
            biased;
            _ = turn.cancel.cancelled(), if !cancelling => {
                cancelling = true;
                cancel_deadline.as_mut().reset(tokio::time::Instant::now()+std::time::Duration::from_secs(5));
                send(writer,json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":turn.session}})).await?;
            }
            _ = &mut cancel_deadline, if cancelling => bail!("ACP worker cancellation timed out"),
            Some(reply) = approvals.join_next(), if !approvals.is_empty() => send(writer,reply?).await?,
            frame = receive(reader) => {
                let frame = frame?;
                anyhow::ensure!(frame["jsonrpc"] == "2.0", "invalid ACP worker envelope");
                match frame["method"].as_str() {
                    None => return match response(frame, &turn.id)?["stopReason"].as_str() {
                        Some("end_turn") => Ok("end_turn"),
                        Some("cancelled") => Ok("cancelled"),
                        Some("max_tokens") => Ok("max_tokens"),
                        Some("max_turn_requests") => Ok("max_turn_requests"),
                        Some("refusal") => Ok("refusal"),
                        _ => Err(anyhow!("unexpected ACP worker stop reason")),
                    },
                    Some(_) if frame["params"]["sessionId"] != turn.session => bail!("unexpected ACP worker session"),
                    Some("session/update") if frame.get("id").is_none() => turn.forward(frame),
                    Some("session/request_permission") if frame["id"].is_string() || frame["id"].is_number() => {
                        anyhow::ensure!(approvals.len() < framing::QUEUE_FRAMES, "ACP pending approval budget exceeded");
                        let turn = turn.clone();
                        approvals.spawn(async move {
                            let answer = turn.permission(frame["params"]["toolCall"].clone()).await;
                            let option = match answer {
                                RuntimePermissionResponse::Allow => "allow_once",
                                RuntimePermissionResponse::Always => "allow_always",
                                RuntimePermissionResponse::Deny { .. } => "reject_once",
                            };
                            result(&frame["id"],json!({"outcome":{"outcome":"selected","optionId":option}}))
                        });
                    }
                    _ => bail!("unexpected ACP worker method"),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{duplex, split};

    #[tokio::test]
    async fn isolated_session_correlates_approvals_and_forwards_cancel() {
        let (peer, worker) = duplex(8192);
        let (input, mut output) = split(peer);
        let mut input = FrameReader::new(BufReader::new(input), FRAME_BYTES);
        let (output_tx, mut frames) = Output::channel();
        let turn = Turn {
            session: "session".into(),
            id: json!(7),
            cancel: CancellationToken::new(),
            callbacks: Callbacks::default(),
            output: output_tx,
            failure: Default::default(),
        };
        let task = tokio::spawn({
            let turn = turn.clone();
            async move {
                let (input, mut output) = split(worker);
                relay_prompt(
                    &mut FrameReader::new(BufReader::new(input), FRAME_BYTES),
                    &mut output,
                    turn,
                )
                .await
            }
        });
        let tool = json!({"name":"bash","toolCallId":"t","kind":"execute","title":"bash","rawInput":{"command":"pwd"}});
        send(&mut output,json!({"jsonrpc":"2.0","id":"inner","method":"session/request_permission","params":{"sessionId":"session","toolCall":tool}})).await.unwrap();
        let callback = frames.recv().await.unwrap();
        assert_eq!(callback["params"]["toolCall"], tool);
        assert_ne!(callback["id"], "inner");
        let selected = json!({"outcome":{"outcome":"selected","optionId":"allow_always"}});
        resolve_callback(&turn.callbacks, &result(&callback["id"], selected.clone()));
        assert_eq!(
            receive(&mut input).await.unwrap(),
            result(&json!("inner"), selected)
        );
        turn.cancel.cancel();
        assert_eq!(
            receive(&mut input).await.unwrap(),
            json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"session"}})
        );
        send(
            &mut output,
            result(&json!(7), json!({"stopReason":"cancelled"})),
        )
        .await
        .unwrap();
        assert_eq!(task.await.unwrap().unwrap(), "cancelled");
    }
}
