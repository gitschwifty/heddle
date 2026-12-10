//! Offline replay. Input IDs and payloads match the capture exactly.
use super::*;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    direction: Direction,
    frame: Value,
}
#[derive(serde::Deserialize, PartialEq, Eq, Copy, Clone, Hash)]
#[serde(rename_all = "lowercase")]
enum Direction {
    In,
    Out,
}

fn validate_frame(frame: &Value) -> Result<()> {
    let id = frame.get("id");
    anyhow::ensure!(
        frame["jsonrpc"] == "2.0"
            && id.is_none_or(|v| v.is_string() || v.is_i64() || v.is_u64() || v.is_null()),
        "invalid replay JSON-RPC envelope"
    );
    if let Some(method) = frame.get("method") {
        anyhow::ensure!(
            frame.get("result").is_none()
                && frame.get("error").is_none()
                && frame["params"].is_object(),
            "invalid replay request"
        );
        let p = &frame["params"];
        let notification = matches!(method.as_str(), Some("session/cancel" | "session/update"));
        anyhow::ensure!(
            if notification {
                id.is_none()
            } else {
                id.is_some_and(|i| !i.is_null())
            },
            "unexpected replay request ID"
        );
        let valid = match method.as_str() {
            Some("initialize") => p["protocolVersion"].is_u64(),
            Some("session/new" | "session/load") => {
                p["cwd"]
                    .as_str()
                    .is_some_and(|cwd| Path::new(cwd).is_absolute() || cwd.starts_with('/'))
                    && p["mcpServers"].as_array().is_some_and(Vec::is_empty)
                    && (method == "session/new" || p["sessionId"].is_string())
            }
            Some("session/prompt") => p["sessionId"].is_string() && prompt_text(p).is_ok(),
            Some("session/request_permission") => {
                p["sessionId"].is_string() && p["toolCall"].is_object() && p["options"].is_array()
            }
            Some("session/cancel" | "session/close") => p["sessionId"].is_string(),
            Some("session/update") => p["sessionId"].is_string() && p["update"].is_object(),
            _ => false,
        };
        anyhow::ensure!(valid, "unsupported or malformed replay request");
    } else {
        anyhow::ensure!(
            id.is_some()
                && frame.get("params").is_none()
                && (frame.get("result").is_some() ^ frame.get("error").is_some()),
            "invalid replay response"
        );
    }
    Ok(())
}

/// Requests initiated by either peer have independent JSON-RPC ID spaces.
#[derive(Default)]
struct Exchange {
    pending: HashMap<(Direction, String), String>,
    initialized: bool,
}

impl Exchange {
    fn observe(&mut self, record: &Record) -> Result<()> {
        let frame = &record.frame;
        validate_frame(frame)?;
        let id = frame["id"].to_string();
        if let Some(method) = frame["method"].as_str() {
            let server_method = matches!(method, "session/update" | "session/request_permission");
            anyhow::ensure!(
                server_method == (record.direction == Direction::Out),
                "unexpected ACP method direction"
            );
            anyhow::ensure!(
                method == "initialize" || self.initialized,
                "expected initialize before session traffic"
            );
            if frame.get("id").is_some() {
                anyhow::ensure!(
                    self.pending
                        .insert((record.direction, id), method.into())
                        .is_none(),
                    "duplicate outstanding request ID"
                );
            }
            return Ok(());
        }
        let peer = if record.direction == Direction::In {
            Direction::Out
        } else {
            Direction::In
        };
        let method = self
            .pending
            .remove(&(peer, id))
            .ok_or_else(|| anyhow!("uncorrelated replay response"))?;
        if let Some(error) = frame.get("error") {
            anyhow::ensure!(
                error["code"].is_i64() && error["message"].is_string(),
                "invalid replay error"
            );
            return Ok(());
        }
        let result = &frame["result"];
        anyhow::ensure!(result.is_object(), "expected ACP result object");
        let valid = match method.as_str() {
            "initialize" => {
                self.initialized =
                    result["protocolVersion"] == 1 && result["agentCapabilities"].is_object();
                self.initialized
            }
            "session/new" => result["sessionId"].as_str().is_some_and(|s| !s.is_empty()),
            "session/prompt" => matches!(
                result["stopReason"].as_str(),
                Some("end_turn" | "cancelled" | "max_tokens" | "max_turn_requests" | "refusal")
            ),
            "session/request_permission" => {
                let outcome = &result["outcome"];
                outcome["outcome"] == "cancelled"
                    || (outcome["outcome"] == "selected" && outcome["optionId"].is_string())
            }
            "session/load" | "session/close" => true,
            _ => false,
        };
        anyhow::ensure!(valid, "invalid replay result for {method}");
        Ok(())
    }
}

pub(super) async fn run(
    capture: impl AsyncBufRead + Unpin,
    input: impl AsyncBufRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
    local_digest: Option<&str>,
    trace: Option<&trace::Trace>,
) -> Result<()> {
    let mut capture = FrameReader::new(capture, trace::TRACE_BYTES);
    let mut input = FrameReader::new(input, FRAME_BYTES);
    let mut exchange = Exchange::default();
    let mut index = 0usize;
    let mut total = 0usize;
    let mut bound_digest = local_digest.map(str::to_owned);
    while let Some(line) = capture.next_line().await? {
        total = total.saturating_add(line.len() + 1);
        anyhow::ensure!(
            total <= trace::TRACE_BYTES,
            "ACP replay byte budget exceeded"
        );
        let value: Value = serde_json::from_str(&line)?;
        let records = if value.get("schema_version").is_some() {
            let (recorded_digest, records) = trace::records(value)?;
            cladding::bind(&mut bound_digest, recorded_digest)?;
            if let Some(trace) = trace {
                trace.bind_lock(bound_digest.clone())?;
            }
            records
        } else {
            vec![value]
        };
        for value in records {
            index += 1;
            anyhow::ensure!(
                index <= trace::TRACE_RECORDS,
                "ACP replay record budget exceeded"
            );
            let record: Record = serde_json::from_value(value)
                .map_err(|_| anyhow!("invalid directional record {index}"))?;
            exchange
                .observe(&record)
                .map_err(|e| anyhow!("invalid replay record {index}: {e}"))?;
            let bytes = serde_json::to_vec(&record.frame)?;
            anyhow::ensure!(
                bytes.len() <= FRAME_BYTES,
                "ACP replay frame byte budget exceeded"
            );
            match record.direction {
                Direction::In => {
                    let line = input
                        .next_line()
                        .await?
                        .ok_or_else(|| anyhow!("replay ended before record {index}"))?;
                    let frame: Value = serde_json::from_str(&line)
                        .map_err(|_| anyhow!("invalid client JSON at replay record {index}"))?;
                    if let Some(trace) = trace {
                        trace.frame("in", &frame).await?;
                    }
                    if frame != record.frame {
                        let mismatch = error(
                            &frame["id"],
                            -32012,
                            format!("replay mismatch at record {index}"),
                        );
                        if let Some(trace) = trace {
                            trace.frame("out", &mismatch).await?;
                        }
                        output.write_all(mismatch.to_string().as_bytes()).await?;
                        output.write_all(b"\n").await?;
                        output.flush().await?;
                        bail!("replay mismatch at record {index}");
                    }
                }
                Direction::Out => {
                    if let Some(trace) = trace {
                        trace.frame("out", &record.frame).await?;
                    }
                    output.write_all(&bytes).await?;
                    output.write_all(b"\n").await?;
                    output.flush().await?;
                }
            }
        }
    }
    anyhow::ensure!(
        exchange.pending.is_empty(),
        "incomplete replay with outstanding requests"
    );
    anyhow::ensure!(index > 0, "empty ACP replay");
    Ok(())
}
