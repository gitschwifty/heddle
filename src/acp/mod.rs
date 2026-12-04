//! Agent Client Protocol v1, newline-delimited JSON-RPC over stdio.
use std::{collections::HashMap, future::Future, path::PathBuf, sync::Arc};

use anyhow::{anyhow, bail, Result};
use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{mpsc, oneshot},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

use crate::{
    config::features::Mode,
    runtime::{
        RuntimeEvent, RuntimePermissionRequest, RuntimePermissionResolver,
        RuntimePermissionResponse, TurnOptions, TurnStatus,
    },
    secret_io::{redact, RedactedStream},
    HeddleRuntime, RuntimeConfig, SessionOptions, ToolCall,
};

#[cfg(test)]
mod tests;

type Output = mpsc::UnboundedSender<Value>;
type Callbacks = Arc<Mutex<HashMap<String, oneshot::Sender<RuntimePermissionResponse>>>>;

fn result(id: &Value, value: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":value})
}

fn error(id: &Value, code: i32, message: impl ToString) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":redact(message.to_string())}})
}

fn message_chunk(text: &str) -> Value {
    json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}})
}

fn tool_info(call: &ToolCall) -> Value {
    fn redact_input(value: Value) -> Value {
        match value {
            Value::String(text) => Value::String(redact(text)),
            Value::Array(items) => Value::Array(items.into_iter().map(redact_input).collect()),
            Value::Object(fields) => Value::Object(
                fields
                    .into_iter()
                    .map(|(key, value)| {
                        let name = key.to_ascii_lowercase();
                        let sensitive = [
                            "password",
                            "secret",
                            "token",
                            "api_key",
                            "apikey",
                            "authorization",
                        ]
                        .iter()
                        .any(|suffix| name.ends_with(*suffix));
                        let value = if sensitive {
                            json!("[REDACTED: credential]")
                        } else {
                            redact_input(value)
                        };
                        (redact(key), value)
                    })
                    .collect(),
            ),
            other => other,
        }
    }
    let input = serde_json::from_str(&call.function.arguments)
        .unwrap_or_else(|error| json!({"parseError":format!("invalid tool arguments at line {}, column {}",error.line(),error.column())}));
    json!({"toolCallId":redact(call.id.clone()),"title":redact(call.function.name.clone()),"rawInput":redact_input(input)})
}

fn resolve_callback(callbacks: &Callbacks, frame: &Value) {
    let Some(tx) = frame["id"]
        .as_str()
        .and_then(|id| callbacks.lock().remove(id))
    else {
        return;
    };
    let outcome = &frame["result"]["outcome"];
    let decision = if frame["jsonrpc"] == "2.0"
        && frame.get("error").is_none()
        && outcome["outcome"] == "selected"
        && outcome["optionId"] == "allow_once"
    {
        RuntimePermissionResponse::Allow
    } else {
        RuntimePermissionResponse::Deny { guidance: None }
    };
    if tx.send(decision).is_err() {
        tracing::debug!("ignoring an ACP permission reply after its turn ended");
    }
}

#[derive(Clone)]
struct Turn {
    session: String,
    id: Value,
    cancel: CancellationToken,
    callbacks: Callbacks,
    output: Output,
}

impl Turn {
    fn update(&self, update: Value) {
        if self
            .output
            .send(json!({"jsonrpc":"2.0","method":"session/update",
            "params":{"sessionId":self.session,"update":update}}))
            .is_err()
        {
            self.cancel.cancel();
        }
    }

    fn resolver(&self) -> RuntimePermissionResolver {
        let turn = self.clone();
        Arc::new(move |request: RuntimePermissionRequest| {
            let turn = turn.clone();
            Box::pin(async move {
                let deny = RuntimePermissionResponse::Deny { guidance: None };
                if turn.cancel.is_cancelled() {
                    return deny;
                }
                let id = uuid::Uuid::new_v4().to_string();
                let (tx, rx) = oneshot::channel();
                turn.callbacks.lock().insert(id.clone(), tx);
                // The runtime may drop a permission future when interrupted.
                struct Pending(Callbacks, String);
                impl Drop for Pending {
                    fn drop(&mut self) {
                        self.0.lock().remove(&self.1);
                    }
                }
                let _pending = Pending(turn.callbacks.clone(), id.clone());
                let mut tool = tool_info(&request.call);
                if let Some(reason) = request.reason {
                    tool["content"] =
                        json!([{"type":"content","content":{"type":"text","text":redact(reason)}}]);
                }
                if turn
                    .output
                    .send(
                        json!({"jsonrpc":"2.0","id":id,"method":"session/request_permission",
                    "params":{"sessionId":turn.session,"toolCall":tool,"options":[
                        {"optionId":"allow_once","name":"Allow once","kind":"allow_once"},
                        {"optionId":"reject_once","name":"Deny","kind":"reject_once"}]}}),
                    )
                    .is_err()
                {
                    turn.cancel.cancel();
                    return deny;
                }
                tokio::select! {
                    biased;
                    _ = turn.cancel.cancelled() => deny,
                    answer = rx => answer.unwrap_or(deny),
                }
            })
        })
    }
}

#[async_trait::async_trait]
trait Session: Send {
    async fn prompt(&mut self, text: String, turn: Turn) -> Result<&'static str>;
}

struct WorkspaceSession {
    runtime: HeddleRuntime,
    cwd: PathBuf,
    // Heddle session setup and some tools consult the process working directory.
    // Hold the same lease through setup and each turn, including its tools.
    workspace: Arc<tokio::sync::Mutex<()>>,
}

#[async_trait::async_trait]
impl Session for WorkspaceSession {
    async fn prompt(&mut self, text: String, turn: Turn) -> Result<&'static str> {
        let _workspace = tokio::select! {
            biased;
            _ = turn.cancel.cancelled() => return Ok("cancelled"),
            lease = self.workspace.lock() => lease,
        };
        std::env::set_current_dir(&self.cwd)?;
        let mut stream = RedactedStream::default();
        let mut streamed = false;
        let mut stop_reason = "end_turn";
        let outcome = self
            .runtime
            .send(
                text,
                TurnOptions {
                    id: turn.id.to_string(),
                    cancel: turn.cancel.clone(),
                    permission_resolver: Some(turn.resolver()),
                },
                |event| match event {
                    RuntimeEvent::ContentDelta { text } => {
                        streamed = true;
                        let safe = stream.push(&text);
                        if !safe.is_empty() {
                            turn.update(message_chunk(&safe));
                        }
                    }
                    RuntimeEvent::AssistantMessage {
                        message,
                        finish_reason,
                    } => {
                        let text = if streamed {
                            stream.finish()
                        } else {
                            redact(message.content.unwrap_or_default())
                        };
                        if !text.is_empty() {
                            turn.update(message_chunk(&text));
                        }
                        streamed = false;
                        stop_reason = match finish_reason.as_deref() {
                            Some("length") => "max_tokens",
                            Some("content_filter") => "refusal",
                            _ => "end_turn",
                        };
                    }
                    RuntimeEvent::ToolStarted { call, .. } => {
                        let mut update = tool_info(&call);
                        update["sessionUpdate"] = json!("tool_call");
                        update["status"] = json!("in_progress");
                        turn.update(update);
                    }
                    RuntimeEvent::PermissionDenied { call, reason, .. } => {
                        let mut update = tool_info(&call);
                        update["sessionUpdate"] = json!("tool_call");
                        update["status"] = json!("failed");
                        update["content"] =
                            json!([{"type":"content","content":{"type":"text","text":redact(reason)}}]);
                        turn.update(update);
                    }
                    RuntimeEvent::ToolFinished { call, result, .. } => {
                        let result = redact(result);
                        let status = if result.starts_with("Error:") {
                            "failed"
                        } else {
                            "completed"
                        };
                        turn.update(
                            json!({"sessionUpdate":"tool_call_update","toolCallId":redact(call.id.clone()),
                    "status":status,"rawOutput":result,
                    "content":[{"type":"content","content":{"type":"text","text":result}}]}),
                        );
                    }
                    _ => {}
                },
            )
            .await;
        // An interrupted provider stream may have no final AssistantMessage.
        let tail = stream.finish();
        if !tail.is_empty() {
            turn.update(message_chunk(&tail));
        }
        match outcome.status {
            TurnStatus::Ok => Ok(stop_reason),
            TurnStatus::Cancelled => Ok("cancelled"),
            TurnStatus::Error
                if outcome
                    .error
                    .as_ref()
                    .is_some_and(|e| e.code == "max_iterations") =>
            {
                Ok("max_turn_requests")
            }
            TurnStatus::Error => bail!(
                "{}",
                outcome
                    .error
                    .map(|e| e.message)
                    .unwrap_or_else(|| "Heddle turn failed".into())
            ),
        }
    }
}

struct Entry {
    session: Option<Box<dyn Session>>,
    cancel: Option<CancellationToken>,
}

fn prompt_text(params: &Value) -> Result<String> {
    let blocks = params["prompt"]
        .as_array()
        .ok_or_else(|| anyhow!("expected prompt array"))?;
    let mut text = String::new();
    for block in blocks {
        if block["type"] != "text" {
            bail!("only text prompt blocks are supported");
        }
        text.push_str(
            block["text"]
                .as_str()
                .ok_or_else(|| anyhow!("expected text string"))?,
        );
    }
    Ok(text)
}

pub(crate) async fn run_stdio() -> Result<()> {
    crate::debug::set_headless(true);
    let workspace = Arc::new(tokio::sync::Mutex::new(()));
    serve(
        BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
        move |cwd: PathBuf| {
            let workspace = workspace.clone();
            async move {
                let lease = workspace.lock().await;
                let runtime = HeddleRuntime::init(RuntimeConfig {
                    session: SessionOptions {
                        mode: Some(Mode::Headless),
                        cwd: Some(cwd.clone()),
                        ..Default::default()
                    },
                })
                .await?;
                drop(lease);
                let id = runtime.session().session_id.clone();
                Ok((
                    id,
                    Box::new(WorkspaceSession {
                        runtime,
                        cwd,
                        workspace,
                    }) as Box<dyn Session>,
                ))
            }
        },
    )
    .await
}

async fn serve<F, Fut>(
    input: impl AsyncBufRead + Unpin,
    mut writer: impl AsyncWrite + Unpin,
    create: F,
) -> Result<()>
where
    F: Fn(PathBuf) -> Fut,
    Fut: Future<Output = Result<(String, Box<dyn Session>)>> + Send + 'static,
{
    let (output, mut frames) = mpsc::unbounded_channel::<Value>();
    let shutdown = CancellationToken::new();
    let writer_guard = shutdown.clone().drop_guard();
    let write = async move {
        let _guard = writer_guard;
        while let Some(frame) = frames.recv().await {
            writer.write_all(frame.to_string().as_bytes()).await?;
            writer.write_all(b"\n").await?;
            writer.flush().await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let read = async move {
        let mut lines = input.lines();
        let mut initialized = false;
        let sessions = Arc::new(Mutex::new(HashMap::<String, Entry>::new()));
        let callbacks = Callbacks::default();
        let _guard = shutdown.clone().drop_guard();
        let mut jobs = JoinSet::new();
        let input_result: Result<()> = async {
            loop {
                let line = tokio::select! {
                    _ = shutdown.cancelled() => break,
                    done = jobs.join_next(), if !jobs.is_empty() => { if let Some(done) = done { done??; } continue; }
                    line = lines.next_line() => match line? { Some(line) => line, None => break },
                };
                let frame: Value = match serde_json::from_str(&line) {
                    Ok(frame) => frame,
                    Err(e) => {
                        output.send(error(&Value::Null, -32700, e))?;
                        continue;
                    }
                };
                let id = &frame["id"];
                // A malformed reply with a live callback ID must release the
                // waiting tool, even if it omitted both result and error.
                if frame.get("method").is_none()
                    && id.as_str().is_some_and(|id| callbacks.lock().contains_key(id))
                {
                    resolve_callback(&callbacks, &frame);
                    continue;
                }
                if frame["jsonrpc"] != "2.0"
                    || (frame.get("id").is_some() && !(id.is_string() || id.is_i64() || id.is_u64()))
                {
                    output.send(error(&Value::Null, -32600, "invalid JSON-RPC envelope"))?;
                    continue;
                }
                if frame.get("method").is_none()
                    && (frame.get("result").is_some() || frame.get("error").is_some())
                {
                    // Late or duplicate reply to a callback that already ended.
                    continue;
                }
                let Some(method) = frame["method"].as_str() else {
                    output.send(error(id, -32600, "missing method"))?;
                    continue;
                };
                let params = &frame["params"];
                let sid = params["sessionId"].as_str().unwrap_or_default();
                if id.is_null() {
                    if method == "session/cancel" {
                        if let Some(cancel) = sessions
                            .lock()
                            .get(sid)
                            .and_then(|entry| entry.cancel.as_ref())
                        {
                            cancel.cancel();
                        }
                    }
                    continue;
                }
                let reply = match method {
                    "initialize" if params["protocolVersion"].as_u64().is_some() => {
                        initialized = true;
                        result(
                            id,
                            json!({"protocolVersion":1,"agentCapabilities":{},"authMethods":[],
                            "agentInfo":{"name":"heddle","version":env!("CARGO_PKG_VERSION")}}),
                        )
                    }
                    "initialize" => error(id, -32602, "expected numeric protocolVersion"),
                    _ if !initialized => error(id, -32002, "initialize first"),
                    "session/new" => {
                        let cwd = params["cwd"].as_str().map(PathBuf::from);
                        if let Some(cwd) = cwd.filter(|cwd| cwd.is_absolute() && cwd.is_dir()) {
                            if params
                                .get("mcpServers")
                                .is_some_and(|v| v.as_array().is_none_or(|servers| !servers.is_empty()))
                            {
                                output.send(error(
                                    id,
                                    -32602,
                                    "external MCP servers are unsupported",
                                ))?;
                                continue;
                            }
                            let opening = create(cwd);
                            let stopping = shutdown.clone();
                            let (sessions, output, id) = (sessions.clone(), output.clone(), id.clone());
                            jobs.spawn(async move {
                                let opened = tokio::select! {
                                    opened = opening => opened,
                                    _ = stopping.cancelled() => Err(anyhow!("ACP connection closed during session setup")),
                                };
                                let reply = match opened {
                                    Ok((sid, session)) => {
                                        sessions.lock().insert(
                                            sid.clone(),
                                            Entry {
                                                session: Some(session),
                                                cancel: None,
                                            },
                                        );
                                        result(&id, json!({"sessionId":sid}))
                                    }
                                    Err(e) => error(&id, -32603, e),
                                };
                                output.send(reply).map_err(|_| anyhow!("ACP output closed"))
                            });
                            continue;
                        } else {
                            error(id, -32602, "cwd must be an existing absolute directory")
                        }
                    }
                    "session/prompt" => {
                        let text = match prompt_text(params) {
                            Ok(text) => text,
                            Err(e) => {
                                output.send(error(id, -32602, e))?;
                                continue;
                            }
                        };
                        let mut entries = sessions.lock();
                        let Some(entry) = entries.get_mut(sid) else {
                            output.send(error(id, -32602, "unknown sessionId"))?;
                            continue;
                        };
                        if let Some(mut session) = entry.session.take() {
                            let cancel = shutdown.child_token();
                            entry.cancel = Some(cancel.clone());
                            let turn = Turn {
                                session: sid.into(),
                                id: id.clone(),
                                cancel,
                                callbacks: callbacks.clone(),
                                output: output.clone(),
                            };
                            let (sessions, output, sid, id) =
                                (sessions.clone(), output.clone(), sid.to_owned(), id.clone());
                            jobs.spawn(async move {
                                let reply = match session.prompt(text, turn).await {
                                    Ok(reason) => result(&id, json!({"stopReason":reason})),
                                    Err(e) => error(&id, -32603, e),
                                };
                                let mut entries = sessions.lock();
                                entries.insert(
                                    sid,
                                    Entry {
                                        session: Some(session),
                                        cancel: None,
                                    },
                                );
                                output.send(reply).map_err(|_| anyhow!("ACP output closed"))
                            });
                            continue;
                        } else {
                            error(id, -32000, "session already has an active prompt")
                        }
                    }
                    _ => error(id, -32601, "method not found"),
                };
                output.send(reply)?;
            }
            Ok(())
        }.await;
        shutdown.cancel();
        let mut result = input_result;
        while let Some(done) = jobs.join_next().await {
            result = result.and(done.map_err(anyhow::Error::from).and_then(|sent| sent));
        }
        result
    };
    let (read_result, write_result) = tokio::join!(read, write);
    write_result?;
    read_result
}
