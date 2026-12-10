//! Agent Client Protocol v1, newline-delimited JSON-RPC over stdio.
use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
};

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
    HeddleRuntime, Message, SessionOptions, ToolCall,
};

pub(crate) mod framing;
use framing::{FrameReader, Output, FRAME_BYTES};
mod cladding;
mod replay;
mod trace;
mod worker;

#[cfg(test)]
mod tests;

#[derive(Clone, clap::Parser)]
#[command(
    name = "heddle acp",
    about = "Serve Agent Client Protocol v1 over standard I/O"
)]
pub(crate) struct Launch {
    #[arg(long, required = true)]
    stdio: bool,
    /// Write a v3 run trace to a new file on shutdown (use - for stderr).
    #[arg(long, value_name = "PATH")]
    trace_acp: Option<PathBuf>,
    /// Replay a recorded exchange without opening a provider or workspace.
    #[arg(long)]
    replay: Option<PathBuf>,
    #[arg(long, hide = true)]
    session_worker: bool,
    /// Compatibility flag. Sessions always use separate workers.
    #[arg(long)]
    process_per_session: bool,
    /// Enforce the strict sandbox profile.
    #[arg(long)]
    pub sandbox: bool,
    /// Grant an additional workspace directory. May be repeated.
    #[arg(long)]
    pub add_dir: Vec<PathBuf>,
    /// Use a discovered Heddle persona.
    #[arg(long)]
    agent: Option<String>,
    /// Automatically approve requests that local policy would ask about.
    #[arg(long = "dangerously-skip-permissions")]
    pub skip_permissions: bool,
}

fn capabilities() -> Value {
    json!({"loadSession":true,"promptCapabilities":{"embeddedContext":true}})
}

pub(crate) fn doctor() -> Result<()> {
    let cwd = std::env::current_dir()?.canonicalize()?;
    let config = crate::config::loader::load_acp_config()?;
    config
        .sandbox_runtimes
        .as_ref()
        .map_err(|e| anyhow!("{e}"))?;
    anyhow::ensure!(
        config
            .sandbox_deny_paths
            .iter()
            .all(|path| Path::new(path).is_absolute()),
        "sandbox.deny_paths entries must be absolute"
    );
    for root in config.workspace_additional_roots.iter().flatten() {
        anyhow::ensure!(
            Path::new(root).is_dir(),
            "configured additional workspace root is unavailable"
        );
    }
    let checker = crate::permissions::PermissionChecker::new(
        config
            .approval_mode
            .unwrap_or(crate::config::ApprovalMode::Suggest),
        config.permissions_layers.as_deref(),
        Some(cwd),
    );
    if let Some(error) = checker.validation_error() {
        bail!("{}", redact(error.to_owned()));
    }
    crate::provider::create_providers(crate::provider::settings::ProviderSettings::from(&config))
        .map_err(|_| anyhow!("ACP provider setup failed; check the selected router credential"))?;
    println!(
        "{}",
        json!({"ok":true,"transport":"stdio","protocolVersion":1,"agentCapabilities":capabilities(),"router":config.provider.as_str()})
    );
    Ok(())
}

type Callbacks = Arc<Mutex<HashMap<String, oneshot::Sender<RuntimePermissionResponse>>>>;

fn result(id: &Value, value: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":value})
}

fn error(id: &Value, code: i32, message: impl ToString) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":redact(message.to_string())}})
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
struct WorkerError {
    code: i32,
    message: String,
}

fn session_error(id: &Value, fallback: i32, cause: anyhow::Error) -> Value {
    let code = if cause.is::<crate::session::jsonl::MissingSession>() {
        -32602
    } else {
        cause
            .downcast_ref::<WorkerError>()
            .map_or(fallback, |e| e.code)
    };
    error(id, code, cause)
}

fn message_chunk(text: &str) -> Value {
    json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}})
}

fn credential_field(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    [
        "password",
        "secret",
        "token",
        "api_key",
        "apikey",
        "authorization",
        "private_key",
        "cookie",
    ]
    .iter()
    .any(|suffix| key.ends_with(*suffix))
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
                        let value = if credential_field(&key) {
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
    let name = redact(call.function.name.clone());
    let kind = match name.as_str() {
        "read_file" => "read",
        "write_file" | "edit_file" => "edit",
        "glob" | "grep" => "search",
        "bash" => "execute",
        "web_fetch" => "fetch",
        _ => "other",
    };
    json!({"toolCallId":redact(call.id.clone()),"name":name,"title":name,"kind":kind,"rawInput":redact_input(input)})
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
        && frame.get("params").is_none()
        && frame.get("error").is_none()
        && outcome["outcome"] == "selected"
    {
        match outcome["optionId"].as_str() {
            Some("allow_once") => RuntimePermissionResponse::Allow,
            Some("allow_always") => RuntimePermissionResponse::Always,
            _ => RuntimePermissionResponse::Deny { guidance: None },
        }
    } else {
        RuntimePermissionResponse::Deny { guidance: None }
    };
    if tx.send(decision).is_err() {
        tracing::debug!("ignoring an ACP permission reply after its turn ended");
    }
}

fn update_frame(sid: &str, update: Value) -> Value {
    json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":sid,"update":update}})
}

fn tool_result(id: String, text: String) -> Value {
    let status = if text.starts_with("Error:") {
        "failed"
    } else {
        "completed"
    };
    let text = redact(text);
    json!({"sessionUpdate":"tool_call_update","toolCallId":redact(id),"status":status,"rawOutput":text,"content":[{"type":"content","content":{"type":"text","text":text}}]})
}

#[derive(Clone)]
struct Turn {
    session: String,
    id: Value,
    cancel: CancellationToken,
    callbacks: Callbacks,
    output: Output,
    failure: Arc<Mutex<Option<String>>>,
}

impl Turn {
    fn update(&self, update: Value) {
        self.forward(update_frame(&self.session, update));
    }

    fn forward(&self, frame: Value) {
        let mut failure = self.failure.lock();
        if failure.is_none() {
            if let Err(error) = self.output.send(frame) {
                *failure = Some(error.to_string());
                self.cancel.cancel();
            }
        }
    }

    fn resolver(&self) -> RuntimePermissionResolver {
        let turn = self.clone();
        Arc::new(move |request: RuntimePermissionRequest| {
            let turn = turn.clone();
            Box::pin(async move {
                let mut tool = tool_info(&request.call);
                if let Some(reason) = request.reason {
                    tool["content"] =
                        json!([{"type":"content","content":{"type":"text","text":redact(reason)}}]);
                }
                turn.permission(tool).await
            })
        })
    }

    async fn permission(&self, tool: Value) -> RuntimePermissionResponse {
        let deny = RuntimePermissionResponse::Deny { guidance: None };
        if self.cancel.is_cancelled() {
            return deny;
        }
        let id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        self.callbacks.lock().insert(id.clone(), tx);
        // The runtime may drop a permission future when interrupted.
        struct Pending(Callbacks, String);
        impl Drop for Pending {
            fn drop(&mut self) {
                self.0.lock().remove(&self.1);
            }
        }
        let _pending = Pending(self.callbacks.clone(), id.clone());
        let callback = json!({
            "jsonrpc":"2.0", "id":id, "method":"session/request_permission",
            "params":{"sessionId":self.session, "toolCall":tool, "options":[
                {"optionId":"allow_once","name":"Allow once","kind":"allow_once"},
                {"optionId":"allow_always","name":"Allow this tool for this session","kind":"allow_always"},
                {"optionId":"reject_once","name":"Deny","kind":"reject_once"}
            ]}
        });
        self.forward(callback);
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => deny,
            answer = rx => answer.unwrap_or(deny),
        }
    }
}

#[async_trait::async_trait]
trait Session: Send {
    fn info(&self) -> Option<Value> {
        None
    }
    async fn close(self: Box<Self>) -> Result<()> {
        Ok(())
    }
    async fn replay(&mut self, cwd: &Path, sid: &str, output: &Output) -> Result<()>;
    async fn prompt(&mut self, text: String, turn: Turn) -> Result<&'static str>;
}

struct WorkspaceSession {
    runtime: HeddleRuntime,
    skip_permissions: bool,
    cwd: PathBuf,
}

async fn replay_message(message: Message, sid: &str, output: &Output) -> Result<()> {
    let emit = |update| output.send_reliable(update_frame(sid, update));
    match message {
        Message::System(_) => {}
        Message::User(user) => {
            emit(
                    json!({"sessionUpdate":"user_message_chunk","content":{"type":"text","text":redact(user.content)}}),
                ).await?;
        }
        Message::Assistant(assistant) => {
            if let Some(text) = assistant.content {
                emit(message_chunk(&redact(text))).await?;
            }
            for call in assistant.tool_calls.unwrap_or_default() {
                let mut update = tool_info(&call);
                update["sessionUpdate"] = json!("tool_call");
                update["status"] = json!("pending");
                emit(update).await?;
            }
        }
        Message::Tool(tool) => {
            emit(tool_result(tool.tool_call_id, tool.content)).await?;
        }
    }
    Ok(())
}

#[async_trait::async_trait]
impl Session for WorkspaceSession {
    fn info(&self) -> Option<Value> {
        let status = self.runtime.status(false);
        Some(
            json!({"switchboard":{"requestedModel":redact(status.model),"routedModel":status.last_routed_model.map(redact),"upstreamProvider":status.last_upstream_provider.map(redact)}}),
        )
    }
    async fn replay(&mut self, cwd: &Path, sid: &str, output: &Output) -> Result<()> {
        anyhow::ensure!(cwd == self.cwd, "session workspace mismatch");
        let path = self.runtime.session().session_file.clone();
        let cwd = cwd.to_path_buf();
        let session_id = sid.to_owned();
        let (tx, mut rx) = mpsc::channel(1);
        let reader = tokio::task::spawn_blocking(move || {
            crate::session::jsonl::visit_acp_history(&path, &session_id, &cwd, |message| {
                if let Some(message) = message {
                    tx.blocking_send(message)
                        .map_err(|_| anyhow!("ACP replay closed"))?;
                }
                Ok(())
            })
        });
        while let Some(message) = rx.recv().await {
            replay_message(message, sid, output).await?;
        }
        reader.await??;
        Ok(())
    }

    async fn prompt(&mut self, text: String, turn: Turn) -> Result<&'static str> {
        let mut stream = RedactedStream::default();
        let mut streamed = false;
        let mut stop_reason = "end_turn";
        let resolver: RuntimePermissionResolver = if self.skip_permissions {
            Arc::new(|_| Box::pin(async { RuntimePermissionResponse::Allow }))
        } else {
            turn.resolver()
        };
        let active_tools = Mutex::new(BTreeMap::<String, tokio::time::Instant>::new());
        let outcome = {
            let send = self
            .runtime
            .send(
                text,
                TurnOptions {
                    id: turn.id.to_string(),
                    cancel: turn.cancel.clone(),
                    permission_resolver: Some(resolver),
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
                        active_tools.lock().insert(call.id.clone(),tokio::time::Instant::now());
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
                    RuntimeEvent::FileMutated { call_id, change } => {
                        turn.update(json!({"sessionUpdate":"tool_call_update","toolCallId":redact(call_id),"status":"in_progress","_meta":{"phase":"file_mutated","path":redact(change.path)}}));
                    }
                    RuntimeEvent::ProviderCallObserved { call } => {
                        turn.update(json!({"sessionUpdate":"session_info_update","_meta":{"switchboard":{"requestedModel":call.configured_model,"routedModel":call.routed_model,"upstreamProvider":call.upstream_provider}}}));
                    }
                    RuntimeEvent::ToolFinished { call, result, .. } => {
                        active_tools.lock().remove(&call.id);
                        turn.update(tool_result(call.id, result));
                    }
                    _ => {}
                },
            );
            // Emit elapsed time only while a tool is executing. The send future owns
            // the stream callback, so drop it before flushing the redactor below.
            let mut ticks = tokio::time::interval(std::time::Duration::from_secs(1));
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            tokio::pin!(send);
            loop {
                tokio::select! {
                    outcome = &mut send => break outcome,
                    _ = ticks.tick(), if !turn.cancel.is_cancelled() => {
                        for (id,started) in active_tools.lock().iter() {
                            let elapsed = started.elapsed();
                            if elapsed >= ticks.period() {
                                turn.update(json!({"sessionUpdate":"tool_call_update","toolCallId":redact(id.clone()),"status":"in_progress","_meta":{"elapsedMs":elapsed.as_millis() as u64}}));
                            }
                        }
                    }
                }
            }
        };
        // An interrupted provider stream may have no final AssistantMessage.
        let tail = stream.finish();
        if !tail.is_empty() {
            turn.update(message_chunk(&tail));
        }
        for (id, _) in active_tools.into_inner() {
            turn.update(
                json!({"sessionUpdate":"tool_call_update","toolCallId":redact(id),
                "status":"failed","_meta":{"phase":"interrupted","outcome":"unknown"}}),
            );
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

fn session_workspace(params: &Value) -> Result<PathBuf> {
    let cwd = Path::new(
        params["cwd"]
            .as_str()
            .ok_or_else(|| anyhow!("expected cwd"))?,
    );
    anyhow::ensure!(cwd.is_absolute(), "cwd must be absolute");
    let cwd = cwd.canonicalize()?;
    anyhow::ensure!(cwd.is_dir(), "cwd must be a directory");
    anyhow::ensure!(
        params["mcpServers"].as_array().is_some_and(Vec::is_empty),
        "expected an empty mcpServers array; external MCP servers are unsupported"
    );
    Ok(cwd)
}

fn prompt_text(params: &Value) -> Result<String> {
    let blocks = params["prompt"]
        .as_array()
        .ok_or_else(|| anyhow!("expected prompt array"))?;
    let mut text = String::new();
    for block in blocks {
        if block["type"] == "resource" {
            let resource = &block["resource"];
            anyhow::ensure!(
                resource["uri"]
                    .as_str()
                    .is_some_and(|u| u.starts_with("spindle://")),
                "expected inline Spindle resource"
            );
            let context = resource["text"]
                .as_str()
                .ok_or_else(|| anyhow!("expected Spindle resource text"))?;
            text.push('\n');
            text.push_str(context);
            text.push('\n');
            continue;
        }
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

// Reserve a private writer before starting any session. Diagnostics and child
// processes inheriting ordinary stdout go to stderr for the process lifetime.
fn protocol_output() -> std::io::Result<tokio::fs::File> {
    #[cfg(unix)]
    let file = {
        use std::os::fd::AsFd;
        let protocol = std::io::stdout().as_fd().try_clone_to_owned()?;
        rustix::stdio::dup2_stdout(std::io::stderr())?;
        std::fs::File::from(protocol)
    };
    #[cfg(windows)]
    let file = {
        use std::os::windows::io::{AsHandle, AsRawHandle};
        use windows_sys::Win32::System::Console::{SetStdHandle, STD_OUTPUT_HANDLE};
        let protocol = std::io::stdout().as_handle().try_clone_to_owned()?;
        // SAFETY: stderr's standard handle stays live for this CLI process.
        if unsafe { SetStdHandle(STD_OUTPUT_HANDLE, std::io::stderr().as_raw_handle()) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        std::fs::File::from(protocol)
    };
    Ok(tokio::fs::File::from_std(file))
}

pub(crate) async fn run_stdio(launch: Launch) -> Result<()> {
    anyhow::ensure!(launch.stdio, "acp requires --stdio");
    anyhow::ensure!(
        launch.add_dir.iter().all(|p| p.is_absolute() && p.is_dir()),
        "--add-dir requires an existing absolute directory"
    );
    crate::debug::set_headless(true);
    let digest = cladding::load(&std::env::current_dir()?)?;
    let capture = match &launch.replay {
        Some(path) => Some(BufReader::new(tokio::fs::File::open(path).await?)),
        None => None,
    };
    let trace = launch
        .trace_acp
        .as_deref()
        .map(|path| {
            trace::Trace::open(
                path,
                launch.agent.as_deref().unwrap_or("assistant"),
                digest.clone(),
            )
        })
        .transpose()?;
    if let Some(capture) = capture {
        let outcome = replay::run(
            capture,
            BufReader::new(tokio::io::stdin()),
            protocol_output()?,
            digest.as_deref(),
            trace.as_ref(),
        )
        .await;
        if let Some(trace) = &trace {
            trace.finish(outcome.is_ok()).await?;
        }
        return outcome;
    }
    let session_limit = if launch.session_worker { 1 } else { 32 };
    serve(
        BufReader::new(tokio::io::stdin()),
        protocol_output()?,
        trace,
        session_limit,
        move |cwd: PathBuf, resume| {
            let launch = launch.clone();

            async move {
                if !launch.session_worker {
                    return worker::open(&launch, cwd, resume).await;
                }

                let session = crate::session::setup::create_acp_session(
                    SessionOptions {
                        mode: Some(Mode::Headless),
                        cwd: Some(cwd.clone()),
                        resume,
                        agent: launch.agent.clone(),
                        ..Default::default()
                    },
                    &launch,
                )
                .await?;
                let runtime = HeddleRuntime::from_session(session);

                let id = runtime.session().session_id.clone();
                Ok((
                    id,
                    Box::new(WorkspaceSession {
                        runtime,
                        skip_permissions: launch.skip_permissions,
                        cwd,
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
    trace: Option<trace::Trace>,
    session_limit: usize,
    create: F,
) -> Result<()>
where
    F: Fn(PathBuf, Option<String>) -> Fut,
    Fut: Future<Output = Result<(String, Box<dyn Session>)>> + Send + 'static,
{
    let (output, mut frames) = Output::channel();
    let shutdown = CancellationToken::new();
    let writer_guard = shutdown.clone().drop_guard();
    let trace = trace.as_ref();
    let write = async move {
        let _guard = writer_guard;
        while let Some(frame) = frames.recv().await {
            if let Some(trace) = trace {
                trace.frame("out", &frame).await?;
            }
            writer.write_all(frame.to_string().as_bytes()).await?;
            writer.write_all(b"\n").await?;
            writer.flush().await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let read = async move {
        let mut lines = FrameReader::new(input, FRAME_BYTES);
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
                    line = lines.next_line() => match line {
                        Ok(Some(line)) => line,
                        Ok(None) => break,
                        Err(e) if e.is::<framing::FrameOverflow>() => {
                            output.send(error(&Value::Null, -32010, e))?;
                            continue;
                        }
                        Err(e) if e.is::<std::string::FromUtf8Error>() => {
                            output.send(error(&Value::Null, -32700, "invalid UTF-8 frame"))?;
                            continue;
                        }
                        Err(e) => return Err(e),
                    },
                };
                let frame: Value = match serde_json::from_str(&line) {
                    Ok(frame) => frame,
                    Err(e) => {
                        if let Some(trace) = trace { trace.parse_error(&e).await?; }
                        output.send(error(&Value::Null, -32700, e))?;
                        continue;
                    }
                };
                if let Some(trace) = trace { trace.frame("in", &frame).await?; }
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
                if !id.is_null() && frame.get("method").is_none()
                    && (frame.get("result").is_some() != frame.get("error").is_some())
                {
                    // Late or duplicate reply to a callback that already ended.
                    continue;
                }
                let Some(method) = frame["method"].as_str() else {
                    output.send(error(id, -32600, "missing method"))?;
                    continue;
                };
                if frame.get("result").is_some() || frame.get("error").is_some() {
                    output.send(error(id, -32600, "request contains response fields"))?;
                    continue;
                }
                let params = &frame["params"];
                if frame.get("params").is_some() && !params.is_object() {
                    if !id.is_null() { output.send(error(id, -32602, "expected named parameters"))?; }
                    continue;
                }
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
                    "initialize" if params["protocolVersion"].as_u64().is_some()
                        && params.get("clientCapabilities").is_none_or(Value::is_object)
                        && params.get("clientInfo").is_none_or(Value::is_object) => {
                        initialized = true;
                        result(
                            id,
                            json!({"protocolVersion":1,"agentCapabilities":capabilities(),"authMethods":[],
                            "agentInfo":{"name":"heddle","version":env!("CARGO_PKG_VERSION")}}),
                        )
                    }
                    "initialize" => error(id, -32602, "expected numeric protocolVersion and object client metadata"),
                    _ if !initialized => error(id, -32002, "initialize first"),
                    "session/close" => {
                        let mut entries = sessions.lock();
                        match entries.get_mut(sid).and_then(|entry|entry.session.take()) {
                            Some(session) => {
                                let (sessions, output, sid, id) = (sessions.clone(), output.clone(), sid.to_owned(), id.clone());
                                jobs.spawn(async move {
                                    let closed = session.close().await;
                                    sessions.lock().remove(&sid);
                                    let reply = match closed { Ok(()) => result(&id,json!({})), Err(e) => session_error(&id,-32603,e) };
                                    output.send(reply)
                                });
                                continue;
                            }
                            None if entries.contains_key(sid) => error(id,-32000,"session is busy"),
                            None => error(id,-32602,"unknown sessionId"),
                        }
                    }
                    "session/new" | "session/load" => {
                        let full = { let entries = sessions.lock(); entries.len() >= session_limit && !(method == "session/load" && entries.contains_key(sid)) };
                        if full {
                            output.send(error(id,-32011,"ACP session budget exceeded"))?;
                            continue;
                        }
                        let cwd = match session_workspace(params) {
                            Ok(cwd) => cwd,
                            Err(e) => {
                                output.send(error(id, -32602, e))?;
                                continue;
                            }
                        };
                        let lock = cladding::load(&cwd).and_then(|digest| {
                            trace.map_or(Ok(()), |trace| trace.bind_lock(digest))
                        });
                        if let Err(e) = lock {
                            output.send(error(id, -32602, format!("{e:#}")))?;
                            continue;
                        }
                        let resume = if method == "session/load" {
                            if !uuid::Uuid::parse_str(sid).is_ok_and(|id| id.to_string() == sid) {
                                output.send(error(id, -32602, "expected canonical sessionId"))?;
                                continue;
                            }
                            let mut entries = sessions.lock();
                            if let Some(entry) = entries.get_mut(sid) {
                                let Some(mut session) = entry.session.take() else {
                                    output.send(error(id, -32000, "session is busy"))?;
                                    continue;
                                };
                                let (sessions, output, sid, id) =
                                    (sessions.clone(), output.clone(), sid.to_owned(), id.clone());
                                jobs.spawn(async move {
                                    let reply = match session.replay(&cwd, &sid, &output).await {
                                        Ok(()) => result(&id, json!({})),
                                        Err(e) => session_error(&id, -32602, e),
                                    };
                                    sessions.lock().insert(sid, Entry { session: Some(session), cancel: None });
                                    output.send(reply)
                                });
                                continue;
                            }
                            entries.insert(sid.to_owned(), Entry { session: None, cancel: None });
                            Some(sid.to_owned())
                        } else {
                            None
                        };
                        let reservation = resume.clone().unwrap_or_else(|| format!("opening:{}", uuid::Uuid::new_v4()));
                        if resume.is_none() {
                            sessions.lock().insert(reservation.clone(), Entry {session:None,cancel:None});
                        }
                        let opening = create(cwd.clone(), resume.clone());
                        let stopping = shutdown.clone();
                        let (sessions, output, id) = (sessions.clone(), output.clone(), id.clone());
                        jobs.spawn(async move {
                            let opened = tokio::select! {
                                opened = opening => opened,
                                _ = stopping.cancelled() => Err(anyhow!("ACP connection closed during session setup")),
                            };
                            let reply = async {
                                let (sid, mut session) = opened?;
                                let body = if let Some(expected) = &resume {
                                    anyhow::ensure!(&sid == expected, "loaded session identity mismatch");
                                    session.replay(&cwd, &sid, &output).await?;
                                    json!({})
                                } else {
                                    let mut info = json!({"sessionId":sid});
                                    if let Some(meta) = session.info() { info["_meta"]=meta; }
                                    info
                                };
                                let mut entries = sessions.lock();
                                anyhow::ensure!(resume.is_some() || !entries.contains_key(&sid), "duplicate session identity");
                                entries.remove(&reservation);
                                entries.insert(sid, Entry { session: Some(session), cancel: None });
                                Ok::<_, anyhow::Error>(result(&id, body))
                            }.await.unwrap_or_else(|e| {
                                sessions.lock().remove(&reservation);
                                session_error(&id, -32603, e)
                            });
                            output.send(reply)
                        });
                        continue;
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
                                failure: Default::default(),
                            };
                            let (sessions, output, sid, id) =
                                (sessions.clone(), output.clone(), sid.to_owned(), id.clone());
                            jobs.spawn(async move {
                                let failure = turn.failure.clone();
                                let reply = match session.prompt(text, turn).await {
                                    Ok(reason) => result(&id, json!({"stopReason":reason})),
                                    Err(e) => session_error(&id, -32603, e),
                                };
                                let overflow = failure.lock().take();
                                let reply = overflow.map_or(reply, |e| error(&id, -32010, e));
                                output.send_reliable_with(reply, || {
                                    sessions.lock().insert(sid, Entry { session: Some(session), cancel: None });
                                }).await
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
        let entries = std::mem::take(&mut *sessions.lock());
        for session in entries.into_values().filter_map(|entry| entry.session) {
            result = result.and(session.close().await);
        }
        result
    };
    let (read_result, write_result) = tokio::join!(read, write);
    if let Some(trace) = trace {
        trace
            .finish(read_result.is_ok() && write_result.is_ok())
            .await?;
    }
    write_result?;
    read_result
}
