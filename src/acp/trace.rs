//! Client-facing ACP frames, recorded in the order observed at the boundary.
use super::*;
use anyhow::Context;
use std::fs::OpenOptions;
use tokio::sync::Mutex;

pub(super) struct Trace {
    writer: Mutex<Box<dyn AsyncWrite + Send + Unpin>>,
}

impl Trace {
    pub(super) fn open(path: &Path) -> Result<Self> {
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
        })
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
        let mut bytes = serde_json::to_vec(&record)?;
        bytes.push(b'\n');
        let mut writer = self.writer.lock().await;
        writer.write_all(&bytes).await.context("write ACP trace")?;
        writer.flush().await.context("flush ACP trace")
    }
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
    async fn trace_masks_credentials_and_keeps_every_ordinary_byte() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("trace.jsonl");
        let trace = Trace::open(&path).unwrap();
        let text = "🧶\n".repeat(50_000) + "tail";
        let frame = json!({"jsonrpc":"2.0","params":{"text":text,"nested":[{"authorization":"sensitive-header"}],"env":[{"name":"API_KEY","value":"named-secret"}],"command":"TOKEN=private run"}});
        trace.frame("in", &frame).await.unwrap();
        drop(trace);
        assert!(Trace::open(&path).is_err());
        let bytes = std::fs::read_to_string(path).unwrap();
        assert_eq!(bytes.lines().count(), 1);
        assert!(!bytes.contains("sensitive-header"));
        assert!(!bytes.contains("named-secret"));
        assert!(!bytes.contains("TOKEN=private"));
        let saved: Value = serde_json::from_str(&bytes).unwrap();
        assert_eq!(saved["frame"]["params"]["text"], text);
        assert_eq!(
            frame["params"]["nested"][0]["authorization"],
            "sensitive-header"
        );
    }
}
