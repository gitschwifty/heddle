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
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message.to_string()}})
}

fn message_chunk(text: &str) -> Value {
    json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}})
}

fn tool_info(call: &ToolCall) -> Value {
    let input = serde_json::from_str::<Value>(&call.function.arguments)
        .unwrap_or_else(|_| json!(call.function.arguments));
    json!({"toolCallId":call.id,"title":call.function.name,"rawInput":input})
}

fn resolve_callback(callbacks: &Callbacks, frame: &Value) {
    let Some(tx) = frame["id"]
        .as_str()
        .and_then(|id| callbacks.lock().remove(id))
    else {
        return;
    };
    let outcome = &frame["result"]["outcome"];
    let decision = if frame.get("error").is_none()
        && outcome["outcome"] == "selected"
        && outcome["optionId"] == "allow_once"
    {
        RuntimePermissionResponse::Allow
    } else {
        RuntimePermissionResponse::Deny { guidance: None }
    };
    let _ = tx.send(decision);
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
        let _ = self
            .output
            .send(json!({"jsonrpc":"2.0","method":"session/update",
            "params":{"sessionId":self.session,"update":update}}));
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
                        json!([{"type":"content","content":{"type":"text","text":reason}}]);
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
                        turn.update(message_chunk(&text));
                    }
                    RuntimeEvent::AssistantMessage {
                        message,
                        finish_reason,
                    } => {
                        if !streamed {
                            if let Some(text) = message.content {
                                turn.update(message_chunk(&text));
                            }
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
                            json!([{"type":"content","content":{"type":"text","text":reason}}]);
                        turn.update(update);
                    }
                    RuntimeEvent::ToolFinished { call, result, .. } => {
                        let status = if result.starts_with("Error:") {
                            "failed"
                        } else {
                            "completed"
                        };
                        turn.update(
                            json!({"sessionUpdate":"tool_call_update","toolCallId":call.id,
                    "status":status,"rawOutput":result,
                    "content":[{"type":"content","content":{"type":"text","text":result}}]}),
                        );
                    }
                    _ => {}
                },
            )
            .await;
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
    let write = async move {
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
        let shutdown = CancellationToken::new();
        let _guard = shutdown.clone().drop_guard();
        let mut jobs = JoinSet::new();
        loop {
            let line = tokio::select! {
                done = jobs.join_next(), if !jobs.is_empty() => { if let Some(done) = done { done?; } continue; }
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
            if frame["jsonrpc"] != "2.0"
                || (frame.get("id").is_some() && !(id.is_string() || id.is_i64() || id.is_u64()))
            {
                output.send(error(&Value::Null, -32600, "invalid JSON-RPC envelope"))?;
                continue;
            }
            if frame.get("method").is_none()
                && (frame.get("result").is_some() || frame.get("error").is_some())
            {
                resolve_callback(&callbacks, &frame);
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
                        let (sessions, output, id) = (sessions.clone(), output.clone(), id.clone());
                        jobs.spawn(async move {
                            let reply = match opening.await {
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
                            let _ = output.send(reply);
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
                            let _ = output.send(reply);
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
        shutdown.cancel();
        while let Some(done) = jobs.join_next().await {
            done?;
        }
        Ok(())
    };
    tokio::try_join!(read, write)?;
    Ok(())
}
