//! Failure classification shared by execution and protocol adapters.
use crate::provider::types::{ProviderFailure, ProviderTelemetry};
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::Value;

#[derive(Debug, thiserror::Error)]
pub enum TurnFailure {
    #[error(transparent)]
    Upstream(Box<ProviderFailure>),
    #[error("{0}")]
    Provider(String),
    #[error("Max iterations ({0}) reached — possible infinite loop")]
    IterationLimit(u32),
    #[error("Could not persist turn history: {0}")]
    Journal(#[from] anyhow::Error),
}

impl TurnFailure {
    pub(crate) fn from_provider(error: anyhow::Error) -> Self {
        match error.downcast::<ProviderFailure>() {
            Ok(failure) => Self::Upstream(Box::new(failure)),
            Err(error) => Self::Provider(error.to_string()),
        }
    }

    pub(crate) fn normalized(&self) -> NormalizedError {
        match self {
            Self::Upstream(failure) => {
                normalized_provider_error(&failure.message, &failure.telemetry)
            }
            Self::Provider(message) => normalize_error(message, "provider_error"),
            Self::IterationLimit(_) => normalize_error(&self.to_string(), "max_iterations"),
            Self::Journal(_) => NormalizedError {
                code: "session_error".into(),
                message: self.to_string(),
                retryable: false,
                provider: None,
                details: None,
            },
        }
    }
}

#[derive(Debug, Clone)]
pub struct NormalizedError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
    pub provider: Option<String>,
    pub details: Option<Value>,
}

fn error_code_label(code: &str) -> &'static str {
    match code {
        "provider_error" => "Provider error",
        "tool_error" => "Tool error",
        "protocol_error" => "Protocol error",
        "loop_detected" => "Doom loop detected",
        "max_iterations" => "Max iterations reached",
        "permission_denied" => "Permission denied",
        "malformed_tool_call" => "Malformed tool call",
        "cancelled" => "Cancelled",
        "timeout" => "Timeout",
        _ => "Unknown error",
    }
}

static PROVIDER_ERROR_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^(.+?)\s+API error\s+\((\d+[^)]*)\):\s*([\s\S]*)$").unwrap());

pub fn normalize_error(err: &str, code: &str) -> NormalizedError {
    let retryable = code == "provider_error";
    let raw = err.to_string();
    let caps = PROVIDER_ERROR_RE.captures(&raw);

    if caps.is_none() {
        if raw.contains("API error") {
            return NormalizedError {
                code: code.to_string(),
                message: error_code_label(code).to_string(),
                retryable,
                provider: None,
                details: Some(Value::String(raw)),
            };
        }
        return NormalizedError {
            code: code.to_string(),
            message: raw,
            retryable,
            provider: None,
            details: None,
        };
    }

    let caps = caps.unwrap();
    let provider = caps
        .get(1)
        .map(|m| m.as_str().to_lowercase())
        .unwrap_or_else(|| "unknown".to_string());
    let raw_details = caps.get(3).map(|m| m.as_str()).unwrap_or("").to_string();

    let details: Value = match serde_json::from_str(&raw_details) {
        Ok(v) => v,
        Err(_) => Value::String(raw_details.clone()),
    };

    let mut inner_msg: Option<String> = None;
    if let Value::String(s) = &details {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            inner_msg = Some(trimmed.to_string());
        }
    }
    if let Some(obj) = details.as_object() {
        if let Some(inner) = obj.get("error") {
            if let Some(m) = inner.get("message").and_then(Value::as_str) {
                inner_msg = Some(m.to_string());
            } else if let Some(s) = inner.as_str() {
                inner_msg = Some(s.to_string());
            }
        }
    }

    let message = inner_msg.unwrap_or_else(|| error_code_label(code).to_string());
    NormalizedError {
        code: code.to_string(),
        message,
        retryable,
        provider: Some(provider),
        details: Some(details),
    }
}

pub(crate) fn normalized_provider_error(
    message: &str,
    telemetry: &ProviderTelemetry,
) -> NormalizedError {
    NormalizedError {
        code: "provider_error".into(),
        message: message.to_owned(),
        // The provider owns the per-call retry budget. A caller replaying the
        // entire turn could repeat tool effects from earlier successful calls.
        retryable: telemetry.interruption.is_none()
            && (telemetry.retry_after_ms.is_some()
                || matches!(
                    telemetry.status,
                    Some(408 | 429 | 500 | 502 | 503 | 504 | 529)
                )),
        provider: telemetry
            .provider
            .clone()
            .or_else(|| Some("openrouter".into())),
        details: Some(provider_error_details(message, telemetry)),
    }
}

fn provider_error_details(
    message: &str,
    telemetry: &crate::provider::types::ProviderTelemetry,
) -> Value {
    // Keep the headless error-details contract stable. Eval artifacts retain
    // the richer telemetry; headless continues to expose its legacy envelope.
    let status_category = telemetry.status.map(|status| format!("{}xx", status / 100));
    let mut details = serde_json::json!({
        "error": {
            "message": telemetry.detail.as_deref().unwrap_or(message),
            "type": "error",
            "code": telemetry.status,
        },
        "provider": {
            "name": telemetry.provider,
            "status": telemetry.status,
            "status_category": status_category,
            "retry_after_ms": telemetry.retry_after_ms,
            "error_type": telemetry.error_type,
            "provider_code": telemetry.provider_code,
        },
    });
    if let Some(interruption) = &telemetry.interruption {
        details["interruption"] = serde_json::json!(interruption);
    }
    details
}
