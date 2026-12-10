//! Client-facing ACP frames, recorded in the order observed at the boundary.
use super::*;
use anyhow::Context;
use std::fs::OpenOptions;
use tokio::sync::Mutex;

pub(super) struct Trace {
    writer: Mutex<Box<dyn AsyncWrite + Send + Unpin>>,
    state: Mutex<Events>,
    id: uuid::Uuid,
    started: chrono::DateTime<chrono::Utc>,
    run_id: String,
    cladding_lock_sha384: parking_lot::Mutex<Option<String>>,
    role: String,
}

pub(super) const TRACE_BYTES: usize = 64 * 1024 * 1024;
pub(super) const TRACE_RECORDS: usize = 100_000;
#[derive(Default)]
struct Events {
    bytes: usize,
    events: Vec<Value>,
    overflow: bool,
    failed: bool,
    cancelled: bool,
}

fn valid_run_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

impl Trace {
    pub(super) fn open(
        path: &Path,
        role: &str,
        cladding_lock_sha384: Option<String>,
    ) -> Result<Self> {
        anyhow::ensure!(
            (1..=64).contains(&role.chars().count()),
            "invalid trace role"
        );
        anyhow::ensure!(
            cladding_lock_sha384
                .as_deref()
                .is_none_or(cladding::valid_digest),
            "invalid trace lock digest"
        );
        let id = uuid::Uuid::new_v4();
        let run_id = std::env::var("HEDDLE_RUN_ID").unwrap_or_else(|_| id.to_string());
        anyhow::ensure!(valid_run_id(&run_id), "invalid HEDDLE_RUN_ID");
        let writer: Box<dyn AsyncWrite + Send + Unpin> = if path == Path::new("-") {
            Box::new(tokio::io::stderr())
        } else {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let file = options
                .open(path)
                .with_context(|| format!("cannot create ACP trace {}", path.display()))?;
            Box::new(tokio::fs::File::from_std(file))
        };
        for variable in ["OPENROUTER_API_KEY", "STRAITLY_API_KEY"] {
            if let Ok(value) = std::env::var(variable) {
                crate::secret_io::register_credential(&value);
            }
        }
        Ok(Self {
            writer: Mutex::new(writer),
            state: Default::default(),
            id,
            started: chrono::Utc::now(),
            run_id,
            cladding_lock_sha384: parking_lot::Mutex::new(cladding_lock_sha384),
            role: redact(role.to_owned()),
        })
    }

    pub(super) fn bind_lock(&self, digest: Option<String>) -> Result<()> {
        cladding::bind(&mut self.cladding_lock_sha384.lock(), digest)
    }

    pub(super) async fn frame(&self, direction: &str, frame: &Value) -> Result<()> {
        self.record(json!({"direction":direction,"frame":safe_value(frame)?}))
            .await
    }

    pub(super) async fn parse_error(&self, error: &serde_json::Error) -> Result<()> {
        self.record(
            json!({"direction":"in","parseError":{"line":error.line(),"column":error.column()}}),
        )
        .await
    }

    async fn record(&self, record: Value) -> Result<()> {
        let mut state = self.state.lock().await;
        if record["direction"] == "out" {
            state.failed |= record["frame"].get("error").is_some();
            state.cancelled |= record["frame"]["result"]["stopReason"] == "cancelled";
        }
        state.failed |= record.get("parseError").is_some();
        let seq = state.events.len();
        if seq >= TRACE_RECORDS {
            state.overflow = true;
            bail!("ACP trace record budget exceeded");
        }
        let event = json!({"seq":seq,"kind":if record.get("parseError").is_some() {"error"} else {"acp_frame"}, "ts": chrono::Utc::now(),"payload":record});
        let bytes = serde_json::to_vec(&event)?.len() + 1;
        if state.bytes + bytes > TRACE_BYTES - 4096 {
            state.overflow = true;
            bail!("ACP trace byte budget exceeded");
        }
        state.bytes += bytes;
        state.events.push(event);
        Ok(())
    }

    pub(super) async fn finish(&self, success: bool) -> Result<()> {
        let state = std::mem::take(&mut *self.state.lock().await);
        anyhow::ensure!(!state.overflow, "ACP trace overflow; capture is incomplete");
        let status = if !success || state.failed {
            "failed"
        } else if state.cancelled {
            "cancelled"
        } else {
            "succeeded"
        };
        let events = state.events;
        let digest = self.cladding_lock_sha384.lock().clone();
        let envelope = json!({"schema_version":"3.0","run_id":self.run_id,"trace_id":self.id,
            "cladding_lock_sha384":digest,
            "harness":"heddle-acp","role":self.role,"started_at":self.started,"ended_at":chrono::Utc::now(),
            "status":status, "spend_usd":null,"events":events,"truncated":false});
        validate_envelope(&envelope)?;
        let mut bytes = serde_json::to_vec(&envelope)?;
        bytes.push(b'\n');
        let mut writer = self.writer.lock().await;
        writer.write_all(&bytes).await.context("write ACP trace")?;
        writer.flush().await.context("flush ACP trace")
    }
}

fn validate_envelope(envelope: &Value) -> Result<()> {
    let allowed = [
        "schema_version",
        "run_id",
        "trace_id",
        "parent_run_id",
        "dag_node_id",
        "harness",
        "role",
        "cladding_lock_sha384",
        "started_at",
        "ended_at",
        "status",
        "spend_usd",
        "token_usage",
        "acp_trace_path",
        "approval_ids",
        "events",
        "truncated",
    ];
    anyhow::ensure!(
        envelope
            .as_object()
            .is_some_and(|o| o.keys().all(|k| allowed.contains(&k.as_str()))),
        "unknown trace envelope field"
    );
    for name in ["dag_node_id", "acp_trace_path"] {
        anyhow::ensure!(
            envelope[name].is_null() || envelope[name].is_string(),
            "invalid trace {name}"
        );
    }
    anyhow::ensure!(
        envelope["parent_run_id"].is_null()
            || envelope["parent_run_id"].as_str().is_some_and(valid_run_id),
        "invalid trace parent run ID"
    );
    anyhow::ensure!(
        envelope["cladding_lock_sha384"].is_null()
            || envelope["cladding_lock_sha384"]
                .as_str()
                .is_some_and(cladding::valid_digest),
        "invalid lock digest"
    );
    if let Some(ids) = envelope.get("approval_ids") {
        anyhow::ensure!(
            ids.as_array().is_some_and(|ids| ids.iter().all(|id| id
                .as_str()
                .is_some_and(|s| uuid::Uuid::parse_str(s).is_ok()))),
            "invalid trace approval IDs"
        );
    }
    if let Some(usage) = envelope.get("token_usage") {
        anyhow::ensure!(
            usage.is_object()
                && ["input_tokens", "output_tokens", "cache_read_tokens"]
                    .iter()
                    .all(|key| usage[*key].is_null() || usage[*key].is_u64()),
            "invalid trace token usage"
        );
    }
    let id = envelope["run_id"].as_str().unwrap_or_default();
    let valid_time = |v: &Value| {
        v.as_str()
            .is_some_and(|s| chrono::DateTime::parse_from_rfc3339(s).is_ok())
    };
    anyhow::ensure!(
        envelope["schema_version"] == "3.0"
            && envelope["harness"] == "heddle-acp"
            && envelope["truncated"] == false
            && valid_run_id(id)
            && envelope["role"]
                .as_str()
                .is_some_and(|s| (1..=64).contains(&s.chars().count()))
            && envelope["trace_id"]
                .as_str()
                .is_some_and(|s| uuid::Uuid::parse_str(s).is_ok())
            && valid_time(&envelope["started_at"])
            && (envelope["ended_at"].is_null() || valid_time(&envelope["ended_at"]))
            && matches!(
                envelope["status"].as_str(),
                Some(
                    "running"
                        | "awaiting_operator"
                        | "paused_budget"
                        | "succeeded"
                        | "failed"
                        | "cancelled"
                )
            )
            && envelope
                .get("spend_usd")
                .is_some_and(|v| v.is_null() || v.as_f64().is_some_and(|n| n >= 0.0)),
        "invalid ACP RunTraceEnvelope"
    );
    let events = envelope["events"]
        .as_array()
        .ok_or_else(|| anyhow!("expected trace events"))?;
    anyhow::ensure!(
        events.len() <= TRACE_RECORDS,
        "ACP trace record budget exceeded"
    );
    for (seq, event) in events.iter().enumerate() {
        anyhow::ensure!(
            event["seq"].as_u64() == Some(seq as u64)
                && valid_time(&event["ts"])
                && event["payload"].is_object()
                && matches!(
                    event["kind"].as_str(),
                    Some(
                        "acp_frame"
                            | "tool_call"
                            | "approval_requested"
                            | "approval_applied"
                            | "handoff"
                            | "budget_pause"
                            | "engram_recall"
                            | "error"
                    )
                ),
            "invalid trace event at sequence {seq}"
        );
    }
    Ok(())
}

pub(super) fn records(mut envelope: Value) -> Result<(Option<String>, Vec<Value>)> {
    validate_envelope(&envelope)?;
    let digest = envelope["cladding_lock_sha384"].as_str().map(str::to_owned);
    let events = envelope["events"]
        .as_array_mut()
        .ok_or_else(|| anyhow!("expected trace events"))?;
    let records = events
        .drain(..)
        .map(|mut event| {
            anyhow::ensure!(
                event["kind"] == "acp_frame",
                "offline replay requires wire frames at every sequence"
            );
            Ok(event["payload"].take())
        })
        .collect::<Result<_>>()?;
    Ok((digest, records))
}

fn safe_value(value: &Value) -> Result<Value> {
    match value {
        Value::Object(fields) => {
            let mut safe = serde_json::Map::new();
            let named_credential = fields
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(credential_field);
            for (key, value) in fields {
                let value = if credential_field(key) || (key == "value" && named_credential) {
                    json!("[REDACTED: credential]")
                } else {
                    safe_value(value)?
                };
                anyhow::ensure!(
                    safe.insert(redact(key.clone()), value).is_none(),
                    "redaction would merge ACP trace fields"
                );
            }
            Ok(Value::Object(safe))
        }
        Value::Array(items) => Ok(Value::Array(
            items.iter().map(safe_value).collect::<Result<_>>()?,
        )),
        Value::String(s) => Ok(Value::String(redact(s.clone()))),
        other => Ok(other.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn missing_lock_digest_serializes_as_null_and_invalid_digest_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("trace.jsonl");
        for digest in [
            "f".repeat(95),
            "f".repeat(97),
            "g".repeat(96),
            "F".repeat(96),
        ] {
            assert!(Trace::open(&path, "assistant", Some(digest)).is_err());
        }
        let trace = Trace::open(&path, "assistant", None).unwrap();
        trace.finish(true).await.unwrap();
        let envelope: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(envelope.get("cladding_lock_sha384"), Some(&Value::Null));
    }

    #[tokio::test]
    async fn trace_masks_credentials_and_keeps_every_ordinary_byte() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("trace.jsonl");
        let trace = Trace::open(&path, "assistant", None).unwrap();
        let text = "🧶\n".repeat(50_000) + "tail";
        let frame = json!({"jsonrpc":"2.0","params":{"text":text,"nested":[{"authorization":"sensitive-header"}],"env":[{"name":"API_KEY","value":"named-secret"}],"command":"TOKEN=private run"}});
        trace.frame("in", &frame).await.unwrap();
        trace.finish(true).await.unwrap();
        drop(trace);
        assert!(Trace::open(&path, "assistant", None).is_err());
        let bytes = std::fs::read_to_string(path).unwrap();
        assert_eq!(bytes.lines().count(), 1);
        assert!(!bytes.contains("sensitive-header"));
        assert!(!bytes.contains("named-secret"));
        assert!(!bytes.contains("TOKEN=private"));
        let saved: Value = serde_json::from_str(&bytes).unwrap();
        assert_eq!(
            saved["events"][0]["payload"]["frame"]["params"]["text"],
            text
        );
        assert_eq!(
            frame["params"]["nested"][0]["authorization"],
            "sensitive-header"
        );
    }
}
