//! Provider trait. Streaming `stream()` returns a heap-allocated `Stream` so
//! impls can be swapped freely.

use crate::tools::registry::PreparedTools;
use std::pin::Pin;

use anyhow::Result;
use async_trait::async_trait;
use futures::Stream;
use serde_json::Value;

use crate::types::{ChatCompletionResponse, Message, StreamChunk, ToolDefinition};

/// A narrowly scoped classification for HTTP and provider transport failures,
/// including HTTP successes that could not be used by the agent.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProviderFailureKind {
    HttpError,
    Unknown,
    EmptySuccessBody,
    TransportError,
    ResponseHeadersTimeout,
    StreamIdleTimeout,
    StreamProgressTimeout,
    StreamBodyDecode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamPhase {
    Connect,
    Headers,
    StreamBody,
}

impl StreamPhase {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Connect => "connect",
            Self::Headers => "headers",
            Self::StreamBody => "stream_body",
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct StreamInterruption {
    pub phase: StreamPhase,
    pub router: Option<String>,
    pub model: Option<String>,
    pub request_id: Option<String>,
    pub retry_count: Option<u32>,
    pub progress_escaped: bool,
}

impl ProviderFailureKind {
    pub(crate) fn is_stream_interruption(self) -> bool {
        matches!(
            self,
            Self::TransportError
                | Self::ResponseHeadersTimeout
                | Self::StreamBodyDecode
                | Self::StreamIdleTimeout
                | Self::StreamProgressTimeout
        )
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::HttpError => "http_error",
            Self::Unknown => "unknown",
            Self::EmptySuccessBody => "empty_success_body",
            Self::TransportError => "transport_error",
            Self::ResponseHeadersTimeout => "response_headers_timeout",
            Self::StreamIdleTimeout => "stream_idle_timeout",
            Self::StreamProgressTimeout => "stream_progress_timeout",
            Self::StreamBodyDecode => "stream_body_decode",
        }
    }
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct AppAttribution {
    pub referer: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub categories: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct RetryConfig {
    /// Default 3.
    pub max_retries: u32,
    /// Default 1000ms.
    pub base_delay_ms: u64,
    /// Maximum delay for a single retry. Defaults to 15 seconds for normal
    /// interactive/headless clients; batch callers can opt into a longer wait.
    pub max_delay_ms: u64,
}

#[derive(Debug, Clone)]
pub struct ProviderConfig {
    pub api_key: String,
    pub model: String,
    pub base_url: Option<String>,
    /// Extra fields merged into every request body.
    pub request_params: Option<Value>,
    /// Optional app attribution headers for provider dashboards.
    pub app_attribution: Option<AppAttribution>,
    /// `None` ⇒ retry disabled; `Some(_)` ⇒ retry on 429.
    pub retry: Option<RetryConfig>,
    /// Maximum time a streaming response may go without receiving response
    /// bytes. `None` uses the 10-minute transport default.
    pub stream_idle_timeout_secs: Option<u64>,
    /// Deadline between meaningful deltas. None or zero uses 10 minutes.
    pub stream_progress_timeout_secs: Option<u64>,
}

/// Safe, bounded provider-side correlation data. It intentionally excludes
/// request bodies, authorization, and arbitrary response payloads.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ProviderTelemetry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interruption: Option<StreamInterruption>,
    /// Safe classification of a malformed HTTP-success response. This is
    /// separate from the provider's own error type because there may be no
    /// provider error envelope at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_kind: Option<ProviderFailureKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ProviderFailure {
    pub message: String,
    pub telemetry: ProviderTelemetry,
    /// Bounded sanitized diagnostic for the dedicated debug-error artifact.
    /// Never serialize this into normal eval evidence.
    pub debug_detail: Option<String>,
}

impl std::fmt::Display for ProviderFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for ProviderFailure {}

pub type StreamItem = Result<StreamChunk>;
pub type ChunkStream = Pin<Box<dyn Stream<Item = StreamItem> + Send>>;

/// Transport facts for one logical call, including any HTTP attempts.
#[derive(Debug, Clone, Default)]
pub struct TransportObservation {
    pub phase: Option<StreamPhase>,
    pub progress_escaped: bool,
    pub retry_count: Option<u32>,
    pub status: Option<u16>,
    pub request_id: Option<String>,
    pub generation_id: Option<String>,
}

pub type TransportObserver = std::sync::Arc<parking_lot::Mutex<TransportObservation>>;

#[async_trait]
pub trait Provider: Send + Sync {
    async fn send(
        &self,
        messages: &[Message],
        tools: Option<&[ToolDefinition]>,
        overrides: &Value,
    ) -> Result<ChatCompletionResponse>;

    fn stream(
        &self,
        messages: Vec<Message>,
        tools: Option<Vec<ToolDefinition>>,
        overrides: Value,
    ) -> ChunkStream;

    fn stream_observed(
        &self,
        messages: Vec<Message>,
        tools: Option<Vec<ToolDefinition>>,
        overrides: Value,
        _observer: TransportObserver,
    ) -> ChunkStream {
        self.stream(messages, tools, overrides)
    }

    /// Cached-schema entry points. Providers implementing the original slice
    /// and vector interfaces retain their existing dispatch and observation.
    async fn send_prepared(
        &self,
        messages: &[Message],
        tools: &PreparedTools,
        overrides: &Value,
    ) -> Result<ChatCompletionResponse> {
        let defs = tools.as_slice();
        self.send(messages, (!defs.is_empty()).then_some(defs), overrides)
            .await
    }

    fn stream_prepared(
        &self,
        messages: &[Message],
        tools: &PreparedTools,
        overrides: &Value,
        observer: Option<TransportObserver>,
    ) -> ChunkStream {
        let defs = tools.as_slice();
        let tools = (!defs.is_empty()).then(|| defs.to_vec());
        match observer {
            Some(observer) => {
                self.stream_observed(messages.to_vec(), tools, overrides.clone(), observer)
            }
            None => self.stream(messages.to_vec(), tools, overrides.clone()),
        }
    }

    /// Return a provider that merges the given overrides into every call.
    fn with(&self, overrides: Value) -> std::sync::Arc<dyn Provider>;
}
