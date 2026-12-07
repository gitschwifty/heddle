//! OpenRouter chat-completions client (streaming + non-streaming).
//!

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{fs::OpenOptions, io::Write};

use crate::tools::registry::PreparedTools;
use anyhow::{anyhow, Result};
use async_stream::try_stream;
use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use rand::Rng;
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use serde::{ser::SerializeMap, Serializer};
use serde_json::{json, Map, Value};

use super::overrides::validate_overrides;
use super::types::{
    AppAttribution, ChunkStream, Provider, ProviderConfig, ProviderFailure, ProviderFailureKind,
    ProviderTelemetry, StreamInterruption, StreamPhase, TransportObservation, TransportObserver,
};
use crate::debug::debug;
use crate::types::{ChatCompletionResponse, Message, StreamChunk, ToolDefinition};

const DEFAULT_BASE_URL: &str = "https://openrouter.ai/api/v1";
const DEFAULT_MAX_RETRIES: u32 = 3;
const DEFAULT_BASE_DELAY_MS: u64 = 1000;
const DEFAULT_MAX_DELAY_MS: u64 = 15_000;
const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 45;
const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 10;
const DEFAULT_RESPONSE_HEADERS_TIMEOUT_SECS: u64 = 30;
const DEFAULT_STREAM_IDLE_TIMEOUT_SECS: u64 = 10 * 60;
const DEFAULT_REFERER: &str = "https://github.com/gitschwifty/heddle";
const DEFAULT_TITLE: &str = "Heddle";
const STRAITLY_DEBUG_LOG_ENV: &str = "HEDDLE_STRAITLY_DEBUG_LOG";

struct RequestBody {
    bytes: Bytes,
    model: Option<String>,
}

#[derive(Clone)]
pub struct OpenRouterProvider {
    config: ProviderConfig,
    /// Non-streaming requests have a bounded whole-response deadline.
    client: reqwest::Client,
    /// Streaming requests deliberately have no whole-response deadline. The
    /// stream loop applies an idle-byte deadline instead.
    streaming_client: reqwest::Client,
    openrouter_headers: bool,
}

pub fn create_openrouter_provider(config: ProviderConfig) -> Arc<dyn Provider> {
    create_openai_compatible_provider(config, true)
}

/// Straitly accepts OpenAI-compatible chat completions but does not use
/// OpenRouter's attribution or response-metadata headers.
pub fn create_straitly_provider(config: ProviderConfig) -> Arc<dyn Provider> {
    create_openai_compatible_provider(config, false)
}

fn create_openai_compatible_provider(
    config: ProviderConfig,
    openrouter_headers: bool,
) -> Arc<dyn Provider> {
    crate::secret_io::register_credential(&config.api_key);
    Arc::new(OpenRouterProvider {
        config,
        client: regular_client(),
        streaming_client: streaming_client(),
        openrouter_headers,
    })
}

impl OpenRouterProvider {
    fn retry_policy(&self) -> (u32, u64, u64) {
        match &self.config.retry {
            None => (0, DEFAULT_BASE_DELAY_MS, DEFAULT_MAX_DELAY_MS),
            Some(config) => (
                if config.max_retries == 0 {
                    DEFAULT_MAX_RETRIES
                } else {
                    config.max_retries
                },
                if config.base_delay_ms == 0 {
                    DEFAULT_BASE_DELAY_MS
                } else {
                    config.base_delay_ms
                },
                if config.max_delay_ms == 0 {
                    DEFAULT_MAX_DELAY_MS
                } else {
                    config.max_delay_ms
                },
            ),
        }
    }
    fn router_name(&self) -> &'static str {
        if self.openrouter_headers {
            "openrouter"
        } else {
            "straitly"
        }
    }

    fn stream_idle_timeout(&self) -> Duration {
        Duration::from_secs(
            self.config
                .stream_idle_timeout_secs
                .filter(|seconds| *seconds > 0)
                .unwrap_or(DEFAULT_STREAM_IDLE_TIMEOUT_SECS),
        )
    }

    fn base_url(&self) -> &str {
        self.config.base_url.as_deref().unwrap_or(DEFAULT_BASE_URL)
    }

    fn stream_progress_timeout(&self) -> Duration {
        Duration::from_secs(
            self.config
                .stream_progress_timeout_secs
                .filter(|seconds| *seconds > 0)
                .unwrap_or(600),
        )
    }

    fn build_headers(&self) -> Result<HeaderMap> {
        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", self.config.api_key))?,
        );
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if self.openrouter_headers {
            let attribution = effective_attribution(self.config.app_attribution.as_ref());
            headers.insert("HTTP-Referer", HeaderValue::from_str(attribution.referer)?);
            headers.insert(
                "X-OpenRouter-Title",
                HeaderValue::from_str(attribution.title)?,
            );
            headers.insert("X-Title", HeaderValue::from_str(attribution.title)?);
            headers.insert("X-OpenRouter-Metadata", HeaderValue::from_static("enabled"));
            if let Some(categories) = attribution.categories {
                headers.insert(
                    "X-OpenRouter-Categories",
                    HeaderValue::from_str(categories)?,
                );
            }
        }
        Ok(headers)
    }

    fn build_body(
        &self,
        messages: &[Message],
        tools: &PreparedTools,
        stream: bool,
        overrides: &Value,
    ) -> Result<RequestBody> {
        let validated = validate_overrides(overrides);

        let mut body = Map::new();
        body.insert("model".into(), Value::String(self.config.model.clone()));
        // Reserve wire positions before applying request overrides.
        body.insert("messages".into(), Value::Null);
        body.insert("stream".into(), Value::Bool(stream));
        // OpenAI-compatible gateways generally omit the final usage chunk from
        // streams unless explicitly asked. OpenRouter has its own usage
        // behavior, while Straitly follows the OpenAI convention.
        if stream && !self.openrouter_headers {
            body.insert(
                "stream_options".into(),
                serde_json::json!({ "include_usage": true }),
            );
        }

        if let Some(extra) = self
            .config
            .request_params
            .as_ref()
            .and_then(Value::as_object)
        {
            for (k, v) in extra {
                body.insert(k.clone(), v.clone());
            }
        }
        if let Some(extra) = validated.as_object() {
            for (k, v) in extra {
                body.insert(k.clone(), v.clone());
            }
        }
        // Explicit model override (overrides.model > config.model)
        if let Some(model) = validated.get("model").and_then(Value::as_str) {
            body.insert("model".into(), Value::String(model.to_string()));
        }
        let explicit_tools = !tools.as_slice().is_empty();
        if explicit_tools {
            body.insert("tools".into(), Value::Null);
        }
        let override_messages = self
            .config
            .request_params
            .as_ref()
            .and_then(|p| p.get("messages"))
            .is_some()
            || validated.get("messages").is_some();
        let model = body.get("model").and_then(Value::as_str).map(str::to_owned);
        let mut buffer = Vec::new();
        let mut serializer = serde_json::Serializer::new(&mut buffer);
        let mut map = serializer.serialize_map(Some(body.len()))?;
        for (key, value) in &body {
            match key.as_str() {
                "messages" if !override_messages => map.serialize_entry(key, messages)?,
                "tools" if explicit_tools => map.serialize_entry(key, tools.json()?)?,
                _ => map.serialize_entry(key, value)?,
            }
        }
        map.end()?;
        debug("provider", "request ready");
        Ok(RequestBody {
            bytes: buffer.into(),
            model,
        })
    }

    async fn fetch_with_retry(
        &self,
        client: &reqwest::Client,
        url: &str,
        headers: HeaderMap,
        body: &RequestBody,
        observer: Option<&TransportObserver>,
        first_attempt: u32,
    ) -> Result<reqwest::Response> {
        let (max_retries, base_delay_ms, max_delay_ms) = self.retry_policy();

        for attempt in first_attempt..=max_retries {
            if let Some(observer) = observer {
                *observer.lock() = TransportObservation {
                    phase: Some(StreamPhase::Headers),
                    retry_count: Some(attempt),
                    ..Default::default()
                };
            }
            let request = client
                .post(url)
                .headers(headers.clone())
                .body(body.bytes.clone())
                .send();
            let response = tokio::time::timeout(
                Duration::from_secs(DEFAULT_RESPONSE_HEADERS_TIMEOUT_SECS),
                request,
            )
            .await;
            let resp = match response {
                Ok(Ok(response)) => response,
                Ok(Err(error)) => {
                    if let Some(observer) = observer {
                        observer.lock().phase = Some(if error.is_connect() {
                            StreamPhase::Connect
                        } else {
                            StreamPhase::Headers
                        });
                    }
                    if attempt < max_retries && retryable_request_error(&error) {
                        retry_transient_request(
                            attempt,
                            max_retries,
                            base_delay_ms,
                            max_delay_ms,
                            "transport",
                        )
                        .await;
                        continue;
                    }
                    let failure = request_transport_failure(self, error);
                    debug(
                        "provider",
                        failure.debug_detail.as_deref().unwrap_or_default(),
                    );
                    return Err(anyhow::Error::new(failure));
                }
                Err(_) => {
                    let failure = headers_timeout_failure(self);
                    if attempt < max_retries {
                        retry_transient_request(
                            attempt,
                            max_retries,
                            base_delay_ms,
                            max_delay_ms,
                            "response headers timeout",
                        )
                        .await;
                        continue;
                    }
                    debug(
                        "provider",
                        failure.debug_detail.as_deref().unwrap_or_default(),
                    );
                    return Err(anyhow::Error::new(failure));
                }
            };

            if let Some(observer) = observer {
                let observed = response_telemetry(resp.headers(), Some(resp.status().as_u16()));
                *observer.lock() = TransportObservation {
                    phase: Some(StreamPhase::StreamBody),
                    retry_count: Some(attempt),
                    status: observed.status,
                    request_id: observed.request_id,
                    generation_id: observed.generation_id,
                    ..Default::default()
                };
            }
            if resp.status().as_u16() != 429 || attempt == max_retries {
                return Ok(resp);
            }

            let headers = resp.headers().clone();
            let body = if observer.is_some() {
                String::from_utf8_lossy(&self.read_stream_error_body(resp).await?).into_owned()
            } else {
                resp.text().await.unwrap_or_default()
            };
            let exponential_delay_ms = base_delay_ms.saturating_mul(2u64.saturating_pow(attempt));
            let delay = retry_delay_ms(&headers, &body, exponential_delay_ms, max_delay_ms);
            debug(
                "provider",
                &format!(
                    "429 rate limited, retry {}/{max_retries} after {delay}ms",
                    attempt + 1
                ),
            );
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        Err(anyhow!("Retry loop exited unexpectedly"))
    }
}

impl OpenRouterProvider {
    async fn read_stream_error_body(&self, resp: reqwest::Response) -> Result<Vec<u8>> {
        let headers = resp.headers().clone();
        let status = resp.status().as_u16();
        let mut chunks = resp.bytes_stream();
        let mut body = Vec::new();
        loop {
            match tokio::time::timeout(self.stream_idle_timeout(), chunks.next()).await {
                Ok(Some(Ok(chunk))) => body.extend_from_slice(&chunk),
                Ok(Some(Err(error))) => {
                    return Err(anyhow::Error::new(stream_body_failure(
                        &headers,
                        status,
                        self,
                        ProviderFailureKind::StreamBodyDecode,
                        "provider HTTP error body read failed",
                        error,
                    )))
                }
                Ok(None) => return Ok(body),
                Err(_) => {
                    return Err(anyhow::Error::new(stream_idle_timeout_failure(
                        &headers, status, self,
                    )))
                }
            }
        }
    }

    fn stream_body(
        &self,
        resp: reqwest::Response,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = Result<(StreamChunk, bool)>> + Send + '_>>
    {
        let provider = self;
        Box::pin(try_stream! {
            let status = resp.status();
            let response_headers = resp.headers().clone();
            let mut byte_stream = if status.is_success() {
                resp.bytes_stream()
            } else {
                let response_headers = resp.headers().clone();
                let response_body = provider.read_stream_error_body(resp).await?;
                let mut failure = provider_failure(
                    &response_headers,
                    Some(status.as_u16()),
                    &response_body,
                    format!("OpenRouter API error ({status})"),
                );
                if let Some(detail) = failure.telemetry.detail.clone() {
                    failure.message = detail;
                }
                Err::<reqwest::Response, _>(anyhow::Error::new(failure))?
                    .bytes_stream()
            };
            let mut buffer = Vec::new();
            let progress_timeout = provider.stream_progress_timeout();
            let mut last_progress = tokio::time::Instant::now();
            loop {
                let progress_deadline = last_progress + progress_timeout;
                let idle_deadline = tokio::time::Instant::now() + provider.stream_idle_timeout();
                let chunk = match tokio::time::timeout_at(idle_deadline.min(progress_deadline), byte_stream.next()).await {
                    Ok(Some(Ok(chunk))) => chunk,
                    Ok(Some(Err(error))) => {
                        let failure = stream_body_failure(
                            &response_headers,
                            status.as_u16(),
                            provider,
                            ProviderFailureKind::StreamBodyDecode,
                            "provider stream body read failed",
                            error,
                        );
                        Err::<(), _>(anyhow::Error::new(failure))?;
                        unreachable!()
                    }
                    Ok(None) => break,
                    Err(_) => {
                        let failure = if progress_deadline < idle_deadline {
                            let elapsed = last_progress.elapsed().as_secs_f64();
                            let mut failure = provider_failure(&response_headers, Some(status.as_u16()), &[],
                                format!("provider stream progress timeout after {}s without meaningful model progress", progress_timeout.as_secs()));
                            failure.telemetry.failure_kind = Some(ProviderFailureKind::StreamProgressTimeout);
                            let detail = format!("phase=stream_body progress_timeout_secs={} elapsed_secs={elapsed:.3}", progress_timeout.as_secs());
                            failure.telemetry.detail = Some(detail.clone());
                            failure.debug_detail = Some(detail);
                            failure
                        } else { stream_idle_timeout_failure(
                            &response_headers,
                            status.as_u16(),
                            provider,
                        ) };
                        Err::<(), _>(anyhow::Error::new(failure))?;
                        unreachable!()
                    }
                };
                buffer.extend_from_slice(&chunk);

                while let Some(nl_idx) = buffer.iter().position(|byte| *byte == b'\n') {
                    let line = std::str::from_utf8(&buffer[..nl_idx]).map_err(|error| invalid_stream_encoding(&response_headers, status.as_u16(), error))?.trim().to_string();
                    buffer.drain(..=nl_idx);

                    if line.is_empty() || !line.starts_with("data: ") {
                        continue;
                    }
                    let data = &line[6..];
                    if !provider.openrouter_headers {
                        log_straitly_response("stream", data);
                    }
                    if data == "[DONE]" {
                        return;
                    }
                    let parsed = parse_stream_chunk(&response_headers, status.as_u16(), data)?;
                    let progress = stream_has_progress(&parsed, data);
                    if progress || parsed.choices.iter().any(|choice| choice.finish_reason.is_some()) {
                        last_progress = tokio::time::Instant::now();
                    }
                    yield (parsed, progress);
                }
            }
            let trimmed = std::str::from_utf8(&buffer).map_err(|error| invalid_stream_encoding(&response_headers, status.as_u16(), error))?.trim();
            if let Some(data) = trimmed.strip_prefix("data: ") {
                if data == "[DONE]" {
                    return;
                } else {
                    if !provider.openrouter_headers {
                        log_straitly_response("stream", data);
                    }
                    let parsed = parse_stream_chunk(&response_headers, status.as_u16(), data)?;
                    let progress = stream_has_progress(&parsed, data);
                    yield (parsed, progress);
                }
            }
            let mut failure = provider_failure(
                &response_headers,
                Some(status.as_u16()),
                &[],
                "provider stream ended before [DONE] (unexpected EOF)",
            );
            failure.telemetry.failure_kind = Some(ProviderFailureKind::StreamBodyDecode);
            failure.debug_detail = Some("phase=stream_body unexpected EOF before terminal marker".into());
            Err::<(), _>(anyhow::Error::new(failure))?;
        })
    }

    fn interrupted(
        &self,
        error: anyhow::Error,
        observer: &TransportObserver,
        body: &RequestBody,
    ) -> anyhow::Error {
        use super::observation::safe_label;
        let mut failure = match error.downcast::<ProviderFailure>() {
            Ok(failure)
                if failure
                    .telemetry
                    .failure_kind
                    .is_some_and(ProviderFailureKind::is_stream_interruption) =>
            {
                failure
            }
            Ok(failure) => return anyhow::Error::new(failure),
            Err(error) => return error,
        };
        let facts = observer.lock();
        let phase = facts.phase.unwrap_or(StreamPhase::Headers);
        let model = safe_label(body.model.as_deref(), true);
        let request_id = safe_label(failure.telemetry.request_id.as_deref(), false)
            .or_else(|| safe_label(facts.request_id.as_deref(), false));
        let generation_id = safe_label(failure.telemetry.generation_id.as_deref(), false)
            .or_else(|| safe_label(facts.generation_id.as_deref(), false));
        let detail = failure.debug_detail.take().unwrap_or_default();
        failure.debug_detail = Some(format!(
            "phase={} router={} model={model:?} status={:?} request_id={request_id:?} generation_id={generation_id:?} retry_count={:?} progress_escaped={} {detail}",
            phase.as_str(), self.router_name(), failure.telemetry.status, facts.retry_count, facts.progress_escaped,
        ));
        debug(
            "provider",
            failure.debug_detail.as_deref().unwrap_or_default(),
        );
        failure.telemetry.request_id = request_id.clone();
        failure.telemetry.generation_id = generation_id;
        failure.telemetry.interruption = Some(StreamInterruption {
            phase,
            router: Some(self.router_name().into()),
            model,
            request_id,
            retry_count: facts.retry_count,
            progress_escaped: facts.progress_escaped,
        });
        anyhow::Error::new(failure)
    }
}

fn retryable_request_error(error: &reqwest::Error) -> bool {
    // The request has not produced response headers, so retrying cannot replay
    // assistant output or a tool call. Invalid local request construction is
    // excluded; this covers connection, TLS, timeout, and peer-reset errors.
    error.is_connect() || error.is_timeout() || error.is_request()
}

async fn retry_transient_request(
    attempt: u32,
    max_retries: u32,
    base_delay_ms: u64,
    max_delay_ms: u64,
    reason: &str,
) {
    let exponential_delay_ms = base_delay_ms.saturating_mul(2u64.saturating_pow(attempt));
    let delay = retry_delay_ms(&HeaderMap::new(), "", exponential_delay_ms, max_delay_ms);
    debug(
        "provider",
        &format!(
            "{reason}, retry {}/{} after {delay}ms",
            attempt + 1,
            max_retries
        ),
    );
    tokio::time::sleep(Duration::from_millis(delay)).await;
}

fn regular_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(DEFAULT_CONNECT_TIMEOUT_SECS))
        .timeout(Duration::from_secs(DEFAULT_REQUEST_TIMEOUT_SECS))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

fn streaming_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(DEFAULT_CONNECT_TIMEOUT_SECS))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

const MAX_PROVIDER_DETAIL_CHARS: usize = 500;

fn header_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

fn response_telemetry(headers: &HeaderMap, status: Option<u16>) -> ProviderTelemetry {
    ProviderTelemetry {
        request_id: header_value(headers, "x-request-id")
            .or_else(|| header_value(headers, "x-openrouter-request-id")),
        generation_id: header_value(headers, "x-generation-id"),
        status,
        content_type: header_value(headers, "content-type"),
        retry_after_ms: retry_after_ms(headers),
        ..ProviderTelemetry::default()
    }
}

fn transport_failure(
    failure_kind: ProviderFailureKind,
    message: impl Into<String>,
    debug_detail: String,
) -> ProviderFailure {
    ProviderFailure {
        message: message.into(),
        telemetry: ProviderTelemetry {
            failure_kind: Some(failure_kind),
            ..ProviderTelemetry::default()
        },
        debug_detail: Some(debug_detail),
    }
}

fn headers_timeout_failure(provider: &OpenRouterProvider) -> ProviderFailure {
    transport_failure(
        ProviderFailureKind::ResponseHeadersTimeout,
        format!(
            "provider response headers timed out after {}s",
            DEFAULT_RESPONSE_HEADERS_TIMEOUT_SECS
        ),
        format!(
            "phase=headers router={} timeout_secs={}",
            provider.router_name(),
            DEFAULT_RESPONSE_HEADERS_TIMEOUT_SECS
        ),
    )
}

fn request_transport_failure(
    provider: &OpenRouterProvider,
    error: reqwest::Error,
) -> ProviderFailure {
    let (phase, message) = if error.is_connect() {
        (
            "connect",
            "provider connection failed (connect timeout: 10s)",
        )
    } else {
        (
            "headers",
            "provider transport failed while awaiting response headers",
        )
    };
    let detail = safe_reqwest_chain(error);
    transport_failure(
        ProviderFailureKind::TransportError,
        message,
        format!(
            "phase={phase} router={} error_chain={detail}",
            provider.router_name()
        ),
    )
}

fn safe_reqwest_chain(error: reqwest::Error) -> String {
    static URL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"https?://[^\s"'<>]+"#).expect("URL pattern")
    });
    let error = anyhow::Error::new(error.without_url());
    let chain = format!("{error:#}");
    crate::secret_io::redact(URL.replace_all(&chain, "[URL omitted]").into_owned())
}

fn invalid_stream_encoding(
    headers: &HeaderMap,
    status: u16,
    error: std::str::Utf8Error,
) -> anyhow::Error {
    let mut failure = provider_failure(
        headers,
        Some(status),
        &[],
        "invalid UTF-8 in provider stream",
    );
    failure.telemetry.failure_kind = Some(ProviderFailureKind::StreamBodyDecode);
    failure.debug_detail = Some(format!("invalid UTF-8: {error}"));
    anyhow::Error::new(failure)
}

fn stream_body_failure(
    headers: &HeaderMap,
    status: u16,
    provider: &OpenRouterProvider,
    failure_kind: ProviderFailureKind,
    message: &str,
    error: reqwest::Error,
) -> ProviderFailure {
    let detail = safe_reqwest_chain(error);
    let mut failure = provider_failure(headers, Some(status), &[], message);
    failure.telemetry.failure_kind = Some(failure_kind);
    failure.debug_detail = Some(format!(
        "phase=stream_body router={} error_chain={detail}",
        provider.router_name()
    ));
    failure
}

fn stream_idle_timeout_failure(
    headers: &HeaderMap,
    status: u16,
    provider: &OpenRouterProvider,
) -> ProviderFailure {
    let timeout_secs = provider.stream_idle_timeout().as_secs();
    let message =
        format!("provider stream idle timeout after {timeout_secs}s without response bytes");
    let mut failure = provider_failure(headers, Some(status), &[], message);
    failure.telemetry.failure_kind = Some(ProviderFailureKind::StreamIdleTimeout);
    failure.telemetry.detail = Some(format!("idle timeout after {timeout_secs}s"));
    failure.debug_detail = Some(format!("idle_timeout_secs={timeout_secs}"));
    failure
}

fn bounded_preview(body: &[u8]) -> String {
    String::from_utf8_lossy(body)
        .chars()
        .take(MAX_PROVIDER_DETAIL_CHARS)
        .collect()
}

/// Opt-in raw response capture for diagnosing an OpenAI-compatible gateway.
/// It never records request headers or bodies (and therefore never an API key).
fn log_straitly_response(kind: &str, body: &str) {
    if std::env::var_os(STRAITLY_DEBUG_LOG_ENV).is_none() {
        return;
    }
    let path = std::env::current_dir()
        .unwrap_or_else(|_| std::path::PathBuf::from("."))
        .join(".heddle/straitly-api-debug.jsonl");
    let Some(parent) = path.parent() else { return };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) else {
        return;
    };
    let record = serde_json::json!({ "kind": kind, "response": body });
    let _ = writeln!(file, "{record}");
}

fn provider_failure(
    headers: &HeaderMap,
    status: Option<u16>,
    body: &[u8],
    message: impl Into<String>,
) -> ProviderFailure {
    let mut telemetry = response_telemetry(headers, status);
    if let Ok(value) = serde_json::from_slice::<Value>(body) {
        telemetry.generation_id = telemetry.generation_id.or_else(|| {
            value
                .get("id")
                .or_else(|| value.get("generation_id"))
                .and_then(Value::as_str)
                .map(str::to_string)
        });
        telemetry.provider = value
            .pointer("/openrouter_metadata/endpoints/available")
            .and_then(Value::as_array)
            .and_then(|endpoints| {
                endpoints.iter().find_map(|endpoint| {
                    endpoint
                        .get("selected")
                        .and_then(Value::as_bool)
                        .filter(|selected| *selected)
                        .and_then(|_| endpoint.get("provider"))
                        .and_then(Value::as_str)
                })
            })
            .map(str::to_string);
        telemetry.error_type = value
            .pointer("/error/metadata/error_type")
            .or_else(|| value.get("error_type"))
            .and_then(Value::as_str)
            .map(str::to_string);
        telemetry.provider_code = value
            .pointer("/error/metadata/provider_code")
            .and_then(Value::as_str)
            .map(str::to_string);
        telemetry.detail = value
            .pointer("/error/message")
            .or_else(|| value.get("message"))
            .and_then(Value::as_str)
            .map(|value| value.chars().take(MAX_PROVIDER_DETAIL_CHARS).collect());
    }
    ProviderFailure {
        message: message.into(),
        telemetry,
        debug_detail: None,
    }
}

fn stream_has_progress(chunk: &StreamChunk, data: &str) -> bool {
    let nonempty = |value: Option<&str>| value.is_some_and(|s| !s.is_empty());
    if chunk.choices.iter().any(|choice| {
        nonempty(choice.finish_reason.as_deref())
            || nonempty(choice.delta.content.as_deref())
            || choice.delta.tool_calls.as_ref().is_some_and(|calls| {
                calls.iter().any(|call| {
                    nonempty(call.id.as_deref())
                        || call.function.as_ref().is_some_and(|f| {
                            nonempty(f.name.as_deref()) || nonempty(f.arguments.as_deref())
                        })
                })
            })
    }) {
        return true;
    }
    // Reasoning is progress even though it is not emitted as assistant content.
    // Inspect only known reasoning payloads; metadata and empty objects do not count.
    let Ok(value) = serde_json::from_str::<Value>(data) else {
        return false;
    };
    value
        .get("choices")
        .and_then(Value::as_array)
        .is_some_and(|choices| {
            choices.iter().any(|choice| {
                let delta = &choice["delta"];
                nonempty(delta["reasoning"].as_str())
                    || nonempty(delta["reasoning_content"].as_str())
                    || delta["reasoning_details"]
                        .as_array()
                        .is_some_and(|details| {
                            details.iter().any(|detail| {
                                ["text", "summary", "data"]
                                    .iter()
                                    .any(|key| nonempty(detail[key].as_str()))
                            })
                        })
            })
        })
}

fn parse_stream_chunk(headers: &HeaderMap, status: u16, data: &str) -> Result<StreamChunk> {
    serde_json::from_str(data).map_err(|error| {
        let mut failure = provider_failure(
            headers,
            Some(status),
            data.as_bytes(),
            if serde_json::from_str::<Value>(data)
                .ok()
                .is_some_and(|value| value.get("error").is_some())
            {
                "OpenRouter streaming provider error".to_string()
            } else {
                "error decoding streaming response chunk".to_string()
            },
        );
        if serde_json::from_str::<Value>(data)
            .ok()
            .is_none_or(|value| value.get("error").is_none())
        {
            failure.telemetry.failure_kind = Some(ProviderFailureKind::StreamBodyDecode);
            failure.telemetry.detail = None;
            failure.debug_detail = Some(format!(
                "stream chunk decode failed at line {}, column {}",
                error.line(),
                error.column()
            ));
        }
        anyhow::Error::new(failure)
    })
}

fn retry_delay_ms(
    headers: &HeaderMap,
    body: &str,
    exponential_delay_ms: u64,
    max_delay_ms: u64,
) -> u64 {
    let requested_delay_ms = retry_after_ms(headers)
        .or_else(|| rate_limit_reset_delay_ms(headers, body))
        .unwrap_or(exponential_delay_ms);
    let capped_delay_ms = requested_delay_ms.min(max_delay_ms);
    if capped_delay_ms == 0 {
        return 0;
    }

    // Spread callers within the configured cap to avoid a thundering herd at
    // the rate-limit boundary.
    let jitter_max_ms = (capped_delay_ms / 10).max(1);
    let jitter_ms = rand::thread_rng().gen_range(0..=jitter_max_ms);
    capped_delay_ms.saturating_add(jitter_ms).min(max_delay_ms)
}

fn retry_after_ms(headers: &HeaderMap) -> Option<u64> {
    headers
        .get("Retry-After")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .map(|seconds| seconds.saturating_mul(1000))
}

fn rate_limit_reset_delay_ms(headers: &HeaderMap, body: &str) -> Option<u64> {
    let reset = headers
        .get("X-RateLimit-Reset")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
        .or_else(|| {
            let body: Value = serde_json::from_str(body).ok()?;
            let reset = body.pointer("/error/metadata/headers/X-RateLimit-Reset")?;
            reset
                .as_str()
                .map(str::to_string)
                .or_else(|| reset.as_u64().map(|value| value.to_string()))
        })?;
    let epoch_ms = reset.parse::<u64>().ok()?;
    let epoch_ms = if epoch_ms < 10_000_000_000 {
        epoch_ms.saturating_mul(1000)
    } else {
        epoch_ms
    };
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis() as u64;
    Some(epoch_ms.saturating_sub(now_ms))
}

#[async_trait]
impl Provider for OpenRouterProvider {
    async fn send(
        &self,
        messages: &[Message],
        tools: Option<&[ToolDefinition]>,
        overrides: &Value,
    ) -> Result<ChatCompletionResponse> {
        let tools = PreparedTools::new(tools.unwrap_or_default().to_vec());
        self.send_prepared(messages, &tools, overrides).await
    }

    async fn send_prepared(
        &self,
        messages: &[Message],
        tools: &PreparedTools,
        overrides: &Value,
    ) -> Result<ChatCompletionResponse> {
        let body = self.build_body(messages, tools, false, overrides)?;
        let url = format!("{}/chat/completions", self.base_url());
        let headers = self.build_headers()?;
        let resp = self
            .fetch_with_retry(&self.client, &url, headers, &body, None, 0)
            .await?;
        let status = resp.status();
        let response_headers = resp.headers().clone();
        let response_body = resp.bytes().await.unwrap_or_default();
        if !self.openrouter_headers {
            log_straitly_response("response", &String::from_utf8_lossy(&response_body));
        }
        if !status.is_success() {
            let failure = provider_failure(
                &response_headers,
                Some(status.as_u16()),
                &response_body,
                format!("OpenRouter API error ({status})"),
            );
            let mut failure = failure;
            if let Some(detail) = failure.telemetry.detail.clone() {
                failure.message = detail;
            }
            debug(
                "provider",
                &format!("{}: {:?}", failure.message, failure.telemetry),
            );
            return Err(anyhow::Error::new(failure));
        }
        // A 2xx response with an empty JSON body is a provider-side malformed
        // success, not an arbitrary response decode error. Preserve only the
        // status/header correlation data so evals can safely retry it once.
        if response_body.iter().all(u8::is_ascii_whitespace) {
            let mut failure = provider_failure(
                &response_headers,
                Some(status.as_u16()),
                &response_body,
                "provider returned an empty HTTP-success JSON body",
            );
            failure.telemetry.failure_kind = Some(ProviderFailureKind::EmptySuccessBody);
            return Err(anyhow::Error::new(failure));
        }
        let parsed: ChatCompletionResponse =
            serde_json::from_slice(&response_body).map_err(|e| {
                let preview = bounded_preview(&response_body);
                debug(
                    "provider",
                    &format!("response decode failed: {e}; preview={preview}"),
                );
                let mut failure = provider_failure(
                    &response_headers,
                    Some(status.as_u16()),
                    &response_body,
                    format!("error decoding provider JSON response: {e}"),
                );
                failure.debug_detail = Some(format!(
                    "response decode failed: {e}; preview={}",
                    bounded_preview(&response_body)
                ));
                anyhow::Error::new(failure)
            })?;
        Ok(parsed)
    }

    fn stream(
        &self,
        messages: Vec<Message>,
        tools: Option<Vec<ToolDefinition>>,
        overrides: Value,
    ) -> ChunkStream {
        self.stream_observed(messages, tools, overrides, Default::default())
    }

    fn stream_observed(
        &self,
        messages: Vec<Message>,
        tools: Option<Vec<ToolDefinition>>,
        overrides: Value,
        observer: TransportObserver,
    ) -> ChunkStream {
        self.stream_prepared(
            &messages,
            &PreparedTools::new(tools.unwrap_or_default()),
            &overrides,
            Some(observer),
        )
    }

    fn stream_prepared(
        &self,
        messages: &[Message],
        tools: &PreparedTools,
        overrides: &Value,
        observer: Option<TransportObserver>,
    ) -> ChunkStream {
        let observer = observer.unwrap_or_default();
        let url = format!("{}/chat/completions", self.base_url());
        let provider = self.clone();
        let body = self.build_body(messages, tools, true, overrides);
        let stream = try_stream! {
            let body = body?;
            let headers = provider.build_headers().map_err(|e| anyhow!(e))?;
            let (max_retries, base_delay, max_delay) = provider.retry_policy();
            let mut attempt = 0;
            'request: loop {
                let resp = match provider.fetch_with_retry(
                    &provider.streaming_client, &url, headers.clone(), &body, Some(&observer), attempt,
                ).await {
                    Ok(response) => response,
                    Err(error) => Err::<reqwest::Response, _>(provider.interrupted(error, &observer, &body))?,
                };
                let mut stream = provider.stream_body(resp);
                // Do not expose metadata/usage from attempts that will be replayed.
                let mut pending = Vec::new();
                while let Some(item) = stream.next().await {
                    match item {
                        Ok((chunk, progress)) => {
                            let escaped = {
                                let mut facts = observer.lock();
                                if facts.generation_id.is_none() {
                                    facts.generation_id = super::observation::safe_label(Some(&chunk.id), false);
                                }
                                facts.progress_escaped
                            };
                            if !escaped && !progress {
                                pending.push(chunk);
                                continue;
                            }
                            for previous in pending.drain(..) {
                                yield previous;
                            }
                            observer.lock().progress_escaped = true;
                            yield chunk;
                        }
                        Err(error) => {
                            let snapshot = observer.lock().clone();
                            let retried = snapshot.retry_count.unwrap_or(attempt);
                            let interrupted = error.downcast_ref::<ProviderFailure>()
                                .and_then(|failure| failure.telemetry.failure_kind)
                                .is_some_and(ProviderFailureKind::is_stream_interruption);
                            if interrupted && !snapshot.progress_escaped
                                && snapshot.status.is_some_and(|status| (200..300).contains(&status))
                                && retried < max_retries {
                                let _diagnostic = provider.interrupted(error, &observer, &body);
                                drop(stream);
                                retry_transient_request(retried, max_retries, base_delay, max_delay, "stream body").await;
                                attempt = retried + 1;
                                continue 'request;
                            }
                            Err::<(), _>(provider.interrupted(error, &observer, &body))?;
                        }
                    }
                }
                for previous in pending {
                    yield previous;
                }
                break;
            }
        };
        Box::pin(stream)
    }

    fn with(&self, overrides: Value) -> Arc<dyn Provider> {
        let validated = validate_overrides(&overrides);
        let mut new_config = self.config.clone();
        if let Some(model) = validated.get("model").and_then(Value::as_str) {
            new_config.model = model.to_string();
        }
        // Merge into request_params
        let mut merged = self
            .config
            .request_params
            .clone()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        if let Some(extra) = validated.as_object() {
            for (k, v) in extra {
                merged.insert(k.clone(), v.clone());
            }
        }
        new_config.request_params = Some(Value::Object(merged));
        create_openai_compatible_provider(new_config, self.openrouter_headers)
    }
}

struct EffectiveAttribution<'a> {
    referer: &'a str,
    title: &'a str,
    categories: Option<&'a str>,
}

fn effective_attribution(attribution: Option<&AppAttribution>) -> EffectiveAttribution<'_> {
    match attribution {
        Some(attr) if !attr.referer.trim().is_empty() && !attr.title.trim().is_empty() => {
            EffectiveAttribution {
                referer: attr.referer.trim(),
                title: attr.title.trim(),
                categories: attr
                    .categories
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
            }
        }
        _ => EffectiveAttribution {
            referer: DEFAULT_REFERER,
            title: DEFAULT_TITLE,
            categories: None,
        },
    }
}

/// Construct a JSON `Value` from key-value pairs (small ergonomics helper for
/// tests/callers that need to build overrides inline).
#[doc(hidden)]
pub fn empty_overrides() -> Value {
    json!({})
}

#[cfg(test)]
mod retry_tests {
    use super::*;

    #[test]
    fn cached_request_bytes_preserve_message_order_schema_and_override_precedence() {
        let mut provider = OpenRouterProvider {
            config: ProviderConfig {
                model: "configured".into(),
                api_key: String::new(),
                base_url: None,
                request_params: Some(json!({"tools": ["fallback"], "temperature": 0.2})),
                app_attribution: None,
                retry: None,
                stream_idle_timeout_secs: None,
                stream_progress_timeout_secs: None,
            },
            client: regular_client(),
            streaming_client: streaming_client(),
            openrouter_headers: false,
        };
        let mut registry = crate::tools::ToolRegistry::new();
        registry.register(crate::tools::create_read_tool()).unwrap();
        let tools = registry.prepared_definitions();
        let messages = [Message::System(crate::types::SystemMessage {
            content: "α\n\"policy\"".into(),
        })];
        let overrides = json!({"model":"override"});
        let body = provider
            .build_body(&messages, &tools, true, &overrides)
            .unwrap();
        let expected = json!({"model":"override","messages":messages,"stream":true,
            "stream_options":{"include_usage":true},"tools":registry.definitions(),"temperature":0.2});
        assert_eq!(
            body.bytes.as_ref(),
            serde_json::to_vec(&expected).unwrap().as_slice()
        );
        assert_eq!(body.model.as_deref(), Some("override"));

        let empty = PreparedTools::new(vec![]);
        let body = provider
            .build_body(&messages, &empty, false, &overrides)
            .unwrap();
        let decoded: Value = serde_json::from_slice(&body.bytes).unwrap();
        assert_eq!(decoded["tools"], json!(["fallback"]));
        provider.config.request_params = Some(json!({"messages":null}));
        let body = provider
            .build_body(&messages, &empty, false, &overrides)
            .unwrap();
        let decoded: Value = serde_json::from_slice(&body.bytes).unwrap();
        assert!(decoded["messages"].is_null());
        assert!(decoded.get("tools").is_none());
    }

    #[test]
    fn stream_progress_ignores_metadata_and_empty_payloads() {
        for delta in [
            json!({}),
            json!({"role":"assistant"}),
            json!({"content":"", "reasoning":"", "reasoning_details":[{"type":"reasoning.text", "text":""}]}),
            json!({"tool_calls":[{"index":0,"function":{"arguments":""}}]}),
        ] {
            let data = json!({"id":"test","choices":[{"index":0,"delta":delta}]}).to_string();
            let chunk = serde_json::from_str(&data).unwrap();
            assert!(!stream_has_progress(&chunk, &data));
        }
        let data = json!({"id":"test","choices":[{"index":0,"delta":{}, "finish_reason":"stop"}]})
            .to_string();
        assert!(stream_has_progress(
            &serde_json::from_str(&data).unwrap(),
            &data
        ));
    }

    #[test]
    fn retry_after_header_uses_seconds() {
        let mut headers = HeaderMap::new();
        headers.insert("Retry-After", HeaderValue::from_static("12"));
        assert_eq!(retry_after_ms(&headers), Some(12_000));
    }

    #[test]
    fn reset_is_read_from_openrouter_error_metadata() {
        let headers = HeaderMap::new();
        let future_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            + 60_000;
        let body = format!(
            r#"{{"error":{{"metadata":{{"headers":{{"X-RateLimit-Reset":"{future_ms}"}}}}}}}}"#
        );
        let delay = rate_limit_reset_delay_ms(&headers, &body).unwrap();
        assert!((59_000..=60_000).contains(&delay), "delay was {delay}");
    }

    #[test]
    fn provider_failure_keeps_only_safe_typed_correlation_fields() {
        let mut headers = HeaderMap::new();
        headers.insert("x-request-id", HeaderValue::from_static("req-123"));
        headers.insert("x-generation-id", HeaderValue::from_static("gen-456"));
        headers.insert("content-type", HeaderValue::from_static("application/json"));
        headers.insert("retry-after", HeaderValue::from_static("3"));
        let failure = provider_failure(
            &headers,
            Some(429),
            br#"{"error":{"message":"slow down","metadata":{"error_type":"rate_limit_exceeded","provider_code":"rate_limited"}}}"#,
            "OpenRouter API error (429)",
        );
        assert_eq!(failure.telemetry.request_id.as_deref(), Some("req-123"));
        assert_eq!(failure.telemetry.generation_id.as_deref(), Some("gen-456"));
        assert_eq!(failure.telemetry.status, Some(429));
        assert_eq!(failure.telemetry.retry_after_ms, Some(3_000));
        assert_eq!(
            failure.telemetry.error_type.as_deref(),
            Some("rate_limit_exceeded")
        );
        assert_eq!(
            failure.telemetry.provider_code.as_deref(),
            Some("rate_limited")
        );
        assert_eq!(failure.telemetry.detail.as_deref(), Some("slow down"));
    }

    #[test]
    fn malformed_body_does_not_become_normal_telemetry_detail() {
        let headers = HeaderMap::new();
        let failure = provider_failure(
            &headers,
            Some(200),
            b"not valid json; Authorization: secret",
            "error decoding provider JSON response",
        );
        assert!(failure.telemetry.detail.is_none());
        assert_eq!(failure.telemetry.status, Some(200));
    }

    #[test]
    fn stream_error_envelope_becomes_typed_provider_failure() {
        let mut headers = HeaderMap::new();
        headers.insert("x-request-id", HeaderValue::from_static("req-stream"));
        let error = parse_stream_chunk(
            &headers,
            503,
            r#"{"error":{"message":"provider overloaded","metadata":{"error_type":"provider_overloaded","provider_code":"overloaded"}}}"#,
        )
        .unwrap_err();
        let failure = error.downcast_ref::<ProviderFailure>().unwrap();
        assert_eq!(failure.message, "OpenRouter streaming provider error");
        assert_eq!(failure.telemetry.request_id.as_deref(), Some("req-stream"));
        assert_eq!(failure.telemetry.status, Some(503));
        assert_eq!(
            failure.telemetry.error_type.as_deref(),
            Some("provider_overloaded")
        );
    }

    #[test]
    fn retry_delay_is_capped() {
        let headers = HeaderMap::new();
        assert_eq!(retry_delay_ms(&headers, "", 60_000, 0), 0);
    }
}
