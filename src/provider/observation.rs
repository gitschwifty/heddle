//! Safe provider-call observations shared by the interactive frontends.

use serde::{Deserialize, Serialize};

use super::types::{ProviderFailureKind, StreamInterruption, TransportObservation};
use crate::types::Usage;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallOutcome {
    Success,
    Error,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderCall {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interruption: Option<StreamInterruption>,
    pub turn_id: String,
    pub call_index: usize,
    pub configured_provider: String,
    pub configured_model: Option<String>,
    pub total_duration_ms: u64,
    pub time_to_first_chunk_ms: Option<u64>,
    pub time_to_first_output_ms: Option<u64>,
    pub retry_count: Option<u32>,
    pub http_status: Option<u16>,
    pub outcome: CallOutcome,
    pub failure_kind: Option<ProviderFailureKind>,
    pub request_id: Option<String>,
    pub generation_id: Option<String>,
    pub upstream_provider: Option<String>,
    pub routed_model: Option<String>,
    pub prompt_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
    pub uncached_tokens: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProviderTurn {
    pub turn_id: String,
    pub call_count: usize,
    pub provider_total_ms: u64,
    pub tool_phase_ms: u64,
}

#[derive(Debug, Clone, Default)]
pub struct ProviderCallStatus {
    pub latest: Option<ProviderCall>,
    pub turn: Option<ProviderTurn>,
}

/// Construct observations from typed metadata only. No error text or response
/// content crosses this boundary. Reject unsafe labels whole to preserve exact
/// correlation identifiers when they are suitable for display.
pub(crate) fn safe_label(value: Option<&str>, allow_space: bool) -> Option<String> {
    let value = value?;
    if value.trim().is_empty()
        || !value.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || b"-_.".contains(&b)
                || (allow_space && b" :/+()".contains(&b))
        })
    {
        return None;
    }
    let original = value.to_owned();
    (crate::secret_io::redact(original.clone()) == original).then_some(original)
}

pub(crate) fn cache_tokens(usage: Option<&Usage>) -> (Option<u64>, Option<u64>, Option<u64>) {
    let prompt = usage.map(|usage| usage.prompt_tokens);
    let cached = usage.and_then(Usage::cached_tokens);
    (
        prompt,
        cached,
        prompt
            .zip(cached)
            .and_then(|(total, cached)| total.checked_sub(cached)),
    )
}

impl ProviderCall {
    pub(crate) fn record_transport(&mut self, transport: &TransportObservation) {
        self.retry_count = transport.retry_count;
        self.http_status = transport.status;
        self.request_id = safe_label(transport.request_id.as_deref(), false);
        self.generation_id = safe_label(transport.generation_id.as_deref(), false);
    }

    fn summary_text(&self) -> String {
        let outcome = match self.outcome {
            CallOutcome::Success => "completed",
            CallOutcome::Error => "failed",
            CallOutcome::Cancelled => "cancelled",
        };
        format!(
            "{outcome} | {} ms | TTFT {} | retries {}",
            self.total_duration_ms,
            self.time_to_first_output_ms
                .map_or_else(|| "n/a".into(), |ms| format!("{ms} ms")),
            self.retry_count
                .map_or_else(|| "n/a".into(), |count| count.to_string()),
        )
    }

    fn detail_text(&self) -> String {
        let label =
            |value: Option<u64>| value.map_or_else(|| "n/a".into(), |value| value.to_string());
        let mut detail = format!(
            "Turn {} / call {}\n{}\nConfigured: {} / {}",
            self.turn_id,
            self.call_index,
            self.summary_text(),
            self.configured_provider,
            self.configured_model.as_deref().unwrap_or("n/a")
        );
        if let Some(status) = self.http_status {
            detail.push_str(&format!("\nHTTP {status}"));
        }
        if let Some(ms) = self.time_to_first_chunk_ms {
            detail.push_str(&format!("\nFirst chunk: {ms} ms"));
        }
        if let Some(kind) = self.failure_kind {
            detail.push_str(&format!("\nError class: {}", kind.as_str()));
        }
        if let Some(interruption) = &self.interruption {
            detail.push_str(&format!(
                "\nInterrupted in {} | partial output: {}",
                interruption.phase.as_str(),
                if interruption.progress_escaped {
                    "yes"
                } else {
                    "no"
                }
            ));
        }
        for (name, value) in [
            ("Upstream", &self.upstream_provider),
            ("Routed model", &self.routed_model),
            ("Request ID", &self.request_id),
            ("Generation ID", &self.generation_id),
        ] {
            if let Some(value) = value {
                detail.push_str(&format!("\n{name}: {value}"));
            }
        }
        detail.push_str(&format!(
            "\nPrompt {} | cached {} | uncached {}",
            label(self.prompt_tokens),
            label(self.cached_tokens),
            label(self.uncached_tokens)
        ));
        detail
    }
}

impl ProviderCallStatus {
    pub fn text(&self) -> String {
        let Some(latest) = &self.latest else {
            return "No provider calls recorded.".into();
        };
        let mut text = format!("Latest provider call: {}", latest.summary_text());
        if let Some(status) = latest
            .http_status
            .filter(|_| latest.outcome == CallOutcome::Error)
        {
            text.push_str(&format!(" | HTTP {status}"));
        }
        if let Some(turn) = &self.turn {
            let unit = if turn.call_count == 1 {
                "call"
            } else {
                "calls"
            };
            text.push_str(&format!(
                "\nLast turn: {} provider {unit} | provider {} ms | tool phase {} ms",
                turn.call_count, turn.provider_total_ms, turn.tool_phase_ms
            ));
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_count_distinguishes_unknown_zero_and_inconsistent_values() {
        assert_eq!(cache_tokens(None), (None, None, None));
        let mut usage = Usage::default();
        assert_eq!(cache_tokens(Some(&usage)), (Some(0), None, None));
        usage.cache_read_input_tokens = Some(0);
        assert_eq!(cache_tokens(Some(&usage)), (Some(0), Some(0), Some(0)));
        usage.cache_read_input_tokens = Some(1);
        assert_eq!(cache_tokens(Some(&usage)), (Some(0), Some(1), None));
    }

    #[test]
    fn labels_reject_registered_secrets_and_control_characters_without_cutting_ids() {
        let secret = "private-observation-fixture-credential";
        crate::secret_io::register_credential(secret);
        assert_eq!(safe_label(Some(secret), false), None);
        assert_eq!(safe_label(Some("req-123\nmore"), false), None);
        assert_eq!(
            safe_label(Some("URL:https://example.com/path"), false),
            None
        );
        let long_id = format!("req-{}", "9".repeat(600));
        assert_eq!(safe_label(Some(&long_id), false), Some(long_id));
        assert_eq!(
            safe_label(Some("Amazon Bedrock"), true).as_deref(),
            Some("Amazon Bedrock")
        );
    }
}

pub fn history_text(calls: &[ProviderCall]) -> String {
    if calls.is_empty() {
        return "No provider calls recorded.".into();
    }
    calls
        .iter()
        .map(ProviderCall::detail_text)
        .collect::<Vec<_>>()
        .join("\n\n")
}
