// Copyright 2026 The Sashiko Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Plumbing common to the OpenAI transports: the pieces that depend on the
//! vendor rather than on the endpoint the request goes to.  Authentication,
//! error classification, retry timing, and token estimation are identical
//! whichever endpoint serves the request; only the request and response
//! bodies differ.

use crate::ai::sse::{Flow, ReadError, SseEvent, StreamEnd, is_event_stream, read_events};
use crate::ai::{AiErrorClass, ClassifyAiError, classify_status_code};
use crate::settings::ServiceTier;
use crate::utils::redact_secret;
use anyhow::{Context, Result};
use regex::Regex;
use reqwest::Client;
use reqwest::header::HeaderMap;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum OpenAiCompatError {
    #[error("Rate limit exceeded, retry after {0:?}")]
    RateLimitExceeded(Duration),
    /// A 429 the endpoint will keep returning until the account is funded.
    /// It shares a status with the rate limit but not a remedy.
    #[error("Quota exhausted: {0}")]
    QuotaExhausted(String),
    #[error("Transient error: {1}, retry after {0:?}")]
    TransientError(Duration, String),
    #[error("Authentication error: {0}")]
    AuthenticationError(String),
    #[error("API error {0}: {1}")]
    ApiError(reqwest::StatusCode, String),
    /// A failure the endpoint reports inside a 200 reply rather than as an
    /// HTTP status.  Only /v1/responses does this.
    #[error("Response failed: {0}")]
    ResponseFailed(String),
}

impl ClassifyAiError for OpenAiCompatError {
    fn ai_error_class(&self) -> AiErrorClass {
        match self {
            OpenAiCompatError::RateLimitExceeded(retry_after) => AiErrorClass::RateLimit {
                retry_after: *retry_after,
            },
            OpenAiCompatError::QuotaExhausted(_) => AiErrorClass::Fatal,
            OpenAiCompatError::TransientError(retry_after, _) => AiErrorClass::Transient {
                retry_after: *retry_after,
            },
            OpenAiCompatError::AuthenticationError(_) => AiErrorClass::Fatal,
            OpenAiCompatError::ApiError(status, _) => {
                classify_status_code(*status).unwrap_or(AiErrorClass::Fatal)
            }
            OpenAiCompatError::ResponseFailed(_) => AiErrorClass::Fatal,
        }
    }
}

/// Deserializes a usage sub-object, dropping it when it does not fit the
/// shape we model.  The counts are accounting, and losing them costs less
/// than losing a completion that arrived intact.
pub fn lenient_option<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let value = Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or(None))
}

/// Builds the HTTP client both transports use.  The key comes from the
/// environment rather than from settings, so an instance that has none
/// still builds a client and fails at the endpoint with a 401.  A builder
/// failure is returned rather than papered over with a bare client: that
/// one would carry neither the key nor the timeout, and its 401 would
/// point at the key.
pub fn build_http_client(api_timeout_secs: u64) -> Result<Client> {
    let api_key = std::env::var("OPENAI_API_KEY")
        .or_else(|_| std::env::var("LLM_API_KEY"))
        .unwrap_or_default();

    let mut headers = reqwest::header::HeaderMap::new();
    if !api_key.is_empty()
        && let Ok(value) = reqwest::header::HeaderValue::from_str(&format!("Bearer {}", api_key))
    {
        headers.insert("Authorization", value);
    }

    reqwest::Client::builder()
        .default_headers(headers)
        .timeout(Duration::from_secs(api_timeout_secs))
        .build()
        .context("Failed to build the OpenAI HTTP client")
}

/// Normalize a base URL so it always ends with `endpoint_path`.
///
/// LM Studio and other OpenAI-compatible servers document the base URL as
/// `http://localhost:1234/v1`, expecting the client to append the endpoint
/// path.  A client POSTs directly to the URL this returns, so the full path
/// has to be present.
pub fn normalize_base_url(url: &str, endpoint_path: &str) -> Result<String> {
    let trimmed = url.trim_end_matches('/');

    let (base, path) = match trimmed.split_once("://") {
        Some((scheme, rest)) => match rest.split_once('/') {
            Some((host, path)) => (format!("{scheme}://{host}"), format!("/{}", path)),
            None => (trimmed.to_string(), String::new()),
        },
        None => return Err(anyhow::anyhow!("Invalid url scheme in OpenAI url {}", url)),
    };

    // If the caller supplied a full URL that already targets the endpoint,
    // accept it verbatim. This allows any OpenAI-compatible provider to be
    // configured via `base_url` alone, including endpoints whose path is not
    // otherwise recognised such as z.ai's coding-plan gateway
    // (https://api.z.ai/api/coding/paas/v4/chat/completions).
    if path.ends_with(endpoint_path) {
        return Ok(format!("{base}{path}"));
    }

    let path = match path.as_str() {
        "" => endpoint_path.to_string(),
        "/v1" => format!("/v1{endpoint_path}"),
        "/api/v1" => format!("/api/v1{endpoint_path}"),
        _ => return Err(anyhow::anyhow!("Invalid OpenAI url {}", url)),
    };

    Ok(format!("{base}{path}"))
}

/// The tier a response reports when it differs from the configured one.
///
/// OpenAI echoes the tier on every response.  A request sent as "flex"
/// that the account could not run there comes back "default" and is billed
/// at the standard rate, and the echo is the only place that shows.  "auto"
/// leaves the choice to the project, so any echo matches it.
pub fn service_tier_mismatch(requested: Option<ServiceTier>, echoed: Option<&str>) -> Option<&str> {
    match (requested, echoed) {
        (None | Some(ServiceTier::Auto), _) | (_, None) => None,
        (Some(requested), Some(echoed)) if echoed == requested.as_str() => None,
        (Some(_), Some(echoed)) => Some(echoed),
    }
}

/// Warns, once per process, that a request ran on a tier other than the
/// configured one.  Every response repeats the tier on the debug-level
/// "OpenAI response received" line, so the later ones stay visible there.
pub fn warn_on_service_tier_mismatch(requested: Option<ServiceTier>, echoed: Option<&str>) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    let (Some(requested), Some(ran)) = (requested, service_tier_mismatch(requested, echoed)) else {
        return;
    };
    if !WARNED.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            "OpenAI ran a request on service tier {ran}, not the configured {}",
            requested.as_str()
        );
    }
}

/// Whether an error is the OpenAI API, or a compatible endpoint, refusing
/// the temperature field for this model.  The API names the field in param
/// and sends type invalid_request_error; code is not consulted for that
/// shape, because /v1/chat/completions sends unsupported_value where
/// /v1/responses sends null for the same refusal.  Gateways that leave
/// param out are recognized by the message text instead.
pub fn rejects_temperature_parameter(error: &OpenAiCompatError) -> bool {
    let OpenAiCompatError::ApiError(status, body) = error else {
        return false;
    };
    if !matches!(
        *status,
        reqwest::StatusCode::BAD_REQUEST | reqwest::StatusCode::UNPROCESSABLE_ENTITY
    ) {
        return false;
    }

    let parsed = serde_json::from_str::<Value>(body).ok();
    let detail = parsed.as_ref().map(|value| &value["error"]);
    let param = detail.and_then(|value| value["param"].as_str());
    let kind = detail.and_then(|value| value["type"].as_str());
    let code = detail.and_then(|value| value["code"].as_str());
    if param == Some("temperature")
        && (kind == Some("invalid_request_error") || code == Some("unsupported_parameter"))
    {
        return true;
    }

    let message = detail
        .and_then(|value| value["message"].as_str())
        .unwrap_or(body)
        .to_ascii_lowercase();
    message.contains("unsupported parameter: 'temperature'")
        || message.contains("unsupported parameter: \"temperature\"")
        || message.contains("unsupported parameter: temperature")
        || message.contains("temperature is not supported")
        || message.contains("'temperature' is not supported")
        || message.contains("does not support temperature") // LiteLLM
}

fn strip_temperature(body: &mut Value) -> bool {
    body.as_object_mut()
        .and_then(|fields| fields.remove("temperature"))
        .is_some()
}

/// Whether a 429 body reports an exhausted account rather than a rate
/// limit.  Both arrive as 429; only the body separates them.  Match on
/// `error.type`, which has named this condition across several wordings
/// of the message and of `error.code`.  A body that will not parse falls
/// back to a substring search: mistaking a rate limit for exhaustion
/// ends one review, while the reverse retries forever.
fn is_insufficient_quota(error_text: &str) -> bool {
    match serde_json::from_str::<Value>(error_text) {
        Ok(body) => body["error"]["type"] == "insufficient_quota",
        Err(_) => error_text.contains("insufficient_quota"),
    }
}

/// Parse a `Retry-After` value.
///
/// The header takes either form: delta-seconds, or an HTTP-date. Parsing only
/// the integer silently discards the date form, and the caller then falls back
/// to a default that is usually far too short. A date already in the past
/// yields no delay rather than an error, since the wait is over.
fn parse_retry_after(value: &str) -> Option<Duration> {
    let value = value.trim();

    if let Ok(secs) = value.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    // Fractional seconds are not in the spec, but some gateways send them.
    if let Ok(secs) = value.parse::<f64>()
        && secs.is_finite()
        && secs >= 0.0
    {
        return Some(Duration::from_secs_f64(secs));
    }

    // IMF-fixdate, e.g. "Wed, 21 Oct 2015 07:28:00 GMT".
    let parsed = chrono::DateTime::parse_from_rfc2822(value)
        .map(|dt| dt.with_timezone(&chrono::Utc))
        .or_else(|_| {
            chrono::NaiveDateTime::parse_from_str(value, "%a, %d %b %Y %H:%M:%S GMT")
                .map(|naive| naive.and_utc())
        })
        .ok()?;

    // A past date means the window has already elapsed.
    Some(
        (parsed - chrono::Utc::now())
            .to_std()
            .unwrap_or(Duration::ZERO),
    )
}

/// How much of an undecodable response body reaches the log.
const BODY_SNIPPET_LIMIT: usize = 2000;

/// Pulls the message out of an error envelope returned in place of a normal
/// completion.
///
/// Several OpenAI-compatible gateways answer 200 with `{"error": ...}` rather
/// than a status code, so the decode failure is the first sign anything is
/// wrong. Reporting what the endpoint objected to beats reporting which field
/// serde could not find.
fn gateway_error_message(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let error = value.get("error")?;
    if let Some(message) = error.get("message").and_then(|m| m.as_str()) {
        return Some(message.to_string());
    }
    error.as_str().map(|s| s.to_string())
}

/// POSTs `body` to `url` and decodes the reply, mapping every failure to the
/// class the retry path acts on.  The endpoint decides the shape of `T`; the
/// status handling above it does not depend on which endpoint answered.
///
/// A reasoning model samples at a fixed temperature of 1 and answers any
/// other value with a 400 or a 422.  The planning phases ask for 0.0, so that
/// status, which classifies as fatal, would end the review before the
/// model sees the patch.  On such a reply the field is dropped and the
/// request sent once more, and `temperature_unsupported` records the
/// refusal so later requests through the same client omit the field up
/// front.  The refusal is learned from the reply rather than the model
/// name, so a new model or a compatible endpoint needs no list to
/// maintain.
///
/// With `stream` set, the request is expected to carry `"stream": true`,
/// and an event-stream reply is folded back into the document a
/// non-streamed request returns before it is decoded.  A reply that comes
/// back as a plain document anyway is decoded as one.
pub async fn post_json<T: DeserializeOwned>(
    client: &Client,
    url: &str,
    headers: &HeaderMap,
    body: &mut Value,
    temperature_unsupported: &AtomicBool,
    stream: Option<NewAssembler>,
    api_timeout_secs: u64,
) -> Result<T, OpenAiCompatError> {
    if temperature_unsupported.load(Ordering::Relaxed) {
        strip_temperature(body);
    }
    match post_json_once(client, url, headers, body, stream, api_timeout_secs).await {
        Err(ref error) if rejects_temperature_parameter(error) && strip_temperature(body) => {
            tracing::debug!(
                "{url} takes only the default temperature; resending without the field"
            );
            temperature_unsupported.store(true, Ordering::Relaxed);
            post_json_once(client, url, headers, body, stream, api_timeout_secs).await
        }
        other => other,
    }
}

/// Folds the events of one streamed reply back into the document the
/// endpoint returns for the same request without streaming.
pub trait StreamAssembler: Send {
    /// The event that ends a complete stream, named in the error for a
    /// stream that ends without it.
    fn terminal_event(&self) -> &'static str;

    /// Whether a stream that ended without its terminal event still holds
    /// the whole generation.
    fn complete_at_eof(&self) -> bool {
        false
    }

    /// Takes one event, returning `Flow::Done` once the document is
    /// complete.  An event that breaks the format is an error.
    fn on_event(&mut self, event: SseEvent) -> Result<Flow, OpenAiCompatError>;

    /// The rebuilt document.  Called only after `on_event` returned
    /// `Flow::Done`, or the stream ended and `complete_at_eof` held.
    fn into_document(self: Box<Self>) -> Value;
}

/// Makes the assembler for one request.  A function rather than a value,
/// because the temperature fallback sends a request twice.
pub type NewAssembler = fn() -> Box<dyn StreamAssembler>;

/// An event that breaks the stream's format.  It fails the way a body that
/// does not parse fails: the endpoint would send the same again.
pub fn stream_protocol_error(detail: impl std::fmt::Display) -> OpenAiCompatError {
    let detail = redact_secret(&detail.to_string());
    tracing::error!("Malformed OpenAI event stream: {}", detail);
    OpenAiCompatError::ApiError(reqwest::StatusCode::OK, format!("Stream error: {detail}"))
}

/// Parses an event's data as the JSON object every OpenAI event carries.
pub fn event_json(event: &SseEvent) -> Result<Value, OpenAiCompatError> {
    match serde_json::from_str::<Value>(&event.data) {
        Ok(value) if value.is_object() => Ok(value),
        Ok(_) => Err(stream_protocol_error("event data is not a JSON object")),
        Err(e) => Err(stream_protocol_error(format_args!(
            "event data is not JSON: {e}"
        ))),
    }
}

/// A failure to read the rest of a reply, which another attempt may not
/// meet.
fn body_read_error(detail: &str) -> OpenAiCompatError {
    tracing::error!("Failed to read OpenAI response body: {}", detail);
    OpenAiCompatError::TransientError(Duration::from_secs(30), detail.to_string())
}

/// Reads an event-stream reply and returns the document it rebuilds, as
/// JSON text for the same decoding a plain reply goes through.
async fn collect_stream(
    res: reqwest::Response,
    new_assembler: NewAssembler,
    api_timeout_secs: u64,
) -> Result<String, OpenAiCompatError> {
    let mut assembler = new_assembler();
    match read_events(res, |event| assembler.on_event(event)).await {
        Ok(StreamEnd::Terminal) => {}
        Ok(StreamEnd::Eof) if assembler.complete_at_eof() => {
            tracing::debug!(
                "OpenAI stream ended without {}; every choice had finished",
                assembler.terminal_event()
            );
        }
        Ok(StreamEnd::Eof) => {
            return Err(body_read_error(&format!(
                "stream ended before {}",
                assembler.terminal_event()
            )));
        }
        Err(ReadError::Transport(e)) => {
            return Err(body_read_error(&crate::ai::describe_transport_error(
                e,
                api_timeout_secs,
            )));
        }
        Err(ReadError::Framing(e)) => return Err(stream_protocol_error(e)),
        Err(ReadError::Handler(e)) => return Err(e),
    }
    serde_json::to_string(&assembler.into_document())
        .map_err(|e| stream_protocol_error(format_args!("rebuilt document: {e}")))
}

/// The pattern a 429 body states its retry hint in, compiled once for the
/// process rather than on every request.  The literal is fixed, so the
/// compile cannot fail.
fn retry_in_regex() -> &'static Regex {
    static RETRY_IN: OnceLock<Regex> = OnceLock::new();
    RETRY_IN.get_or_init(|| {
        Regex::new(r"Please retry in ([0-9.]+)s").expect("the retry hint pattern is a valid regex")
    })
}

async fn post_json_once<T: DeserializeOwned>(
    client: &Client,
    url: &str,
    headers: &HeaderMap,
    body: &Value,
    stream: Option<NewAssembler>,
    api_timeout_secs: u64,
) -> Result<T, OpenAiCompatError> {
    // Request headers replace default headers of the same name, so an extra
    // authorization header overrides the bearer token.
    let request = client.post(url).headers(headers.clone()).json(body);
    let res = match request.send().await {
        Ok(res) => res,
        Err(e) => {
            let err_str = crate::ai::describe_transport_error(e, api_timeout_secs);
            tracing::error!("OpenAI request failed (transport): {}", err_str);
            return Err(OpenAiCompatError::TransientError(
                Duration::from_secs(30),
                err_str,
            ));
        }
    };

    if res.status().is_success() {
        let body_text = match stream {
            Some(new_assembler) if is_event_stream(&res) => {
                collect_stream(res, new_assembler, api_timeout_secs).await?
            }
            _ => res.text().await.map_err(|e| {
                body_read_error(&crate::ai::describe_transport_error(e, api_timeout_secs))
            })?,
        };
        return match serde_json::from_str::<T>(&body_text) {
            Ok(response) => Ok(response),
            Err(e) => {
                // Log what actually came back. "missing field `choices`"
                // names the field but not the payload, and an endpoint that
                // answers 200 with something else is the case worth seeing.
                let body = redact_secret(&body_text).trim().to_owned();
                let snippet: String = body.chars().take(BODY_SNIPPET_LIMIT).collect();
                let elided = if body.chars().count() > BODY_SNIPPET_LIMIT {
                    " [truncated]"
                } else {
                    ""
                };
                tracing::error!(
                    "Failed to decode OpenAI response: {e}; body was: {snippet}{elided}"
                );

                // A 2xx body we cannot decode says nothing about the status
                // code, so classifying it by that code is wrong: it lands on
                // Fatal, which skips the session's own bounded retry and
                // fails the review, restarting it from the first stage. Retry
                // the one call instead.
                let detail = gateway_error_message(&body_text)
                    .map(|m| format!("endpoint returned an error body: {m}"))
                    .unwrap_or_else(|| format!("Parse error: {e}"));
                Err(OpenAiCompatError::TransientError(
                    Duration::from_secs(30),
                    detail,
                ))
            }
        };
    }

    let status = res.status();

    let retry_after_hint = res
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|h| h.to_str().ok())
        .and_then(parse_retry_after)
        .map(|d| d.min(crate::ai::quota::MAX_RETRY_AFTER));

    let error_text = redact_secret(&res.text().await.unwrap_or_default());

    Err(status_error(status, retry_after_hint, error_text))
}

/// Types an error status by what retrying can do about it.  `error_text`
/// is the redacted body that came with it.
pub fn status_error(
    status: reqwest::StatusCode,
    retry_after_hint: Option<Duration>,
    error_text: String,
) -> OpenAiCompatError {
    match status.as_u16() {
        429 if is_insufficient_quota(&error_text) => {
            tracing::error!("OpenAI quota exhausted: {}", error_text);
            OpenAiCompatError::QuotaExhausted(error_text)
        }
        429 => {
            // Some gateways state the wait in the body rather than the
            // header; prefer whichever is longer.
            let body_hint = retry_in_regex()
                .captures(&error_text)
                .and_then(|caps| caps[1].parse::<f64>().ok())
                .and_then(|secs| Duration::try_from_secs_f64(secs).ok())
                .map(|d| d.min(crate::ai::quota::MAX_RETRY_AFTER));
            let hint = match (retry_after_hint, body_hint) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            let delay = hint.unwrap_or(Duration::from_secs(60));
            tracing::warn!(
                "OpenAI 429 Rate Limit. Retry in {:.1}s",
                delay.as_secs_f64()
            );
            OpenAiCompatError::RateLimitExceeded(delay)
        }
        401 | 403 => OpenAiCompatError::AuthenticationError(error_text),
        500..=599 => {
            tracing::warn!("OpenAI Server Error {}: {}", status, error_text);
            OpenAiCompatError::TransientError(
                retry_after_hint.unwrap_or(Duration::from_secs(0)),
                error_text,
            )
        }
        _ => OpenAiCompatError::ApiError(status, error_text),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::ai::DEFAULT_RETRY_AFTER;

    const CHAT: &str = "/chat/completions";

    #[test]
    fn service_tier_mismatch_reports_only_a_different_tier() {
        use ServiceTier::{Auto, Flex};
        assert_eq!(service_tier_mismatch(None, Some("default")), None);
        assert_eq!(service_tier_mismatch(Some(Auto), Some("default")), None);
        assert_eq!(service_tier_mismatch(Some(Flex), Some("flex")), None);
        assert_eq!(service_tier_mismatch(Some(Flex), None), None);
        assert_eq!(
            service_tier_mismatch(Some(Flex), Some("default")),
            Some("default")
        );
    }

    /// The bodies gpt-6-luna and gpt-5.6-sol returned for temperature 0.0
    /// on 2026-09-24, from /v1/chat/completions and from /v1/responses.
    pub(crate) const TEMPERATURE_REFUSED: &str = r#"{
  "error": {
    "message": "Unsupported value: 'temperature' does not support 0.0 with this model. Only the default (1) value is supported.",
    "type": "invalid_request_error",
    "param": "temperature",
    "code": "unsupported_value"
  }
}"#;
    pub(crate) const TEMPERATURE_REFUSED_RESPONSES: &str = r#"{
  "error": {
    "message": "Unsupported parameter: 'temperature' is not supported with this model.",
    "type": "invalid_request_error",
    "param": "temperature",
    "code": null
  }
}"#;

    fn refused(body: &str) -> OpenAiCompatError {
        OpenAiCompatError::ApiError(reqwest::StatusCode::BAD_REQUEST, body.to_string())
    }

    #[test]
    fn rejects_temperature_parameter_reads_type_and_param() {
        assert!(rejects_temperature_parameter(&refused(TEMPERATURE_REFUSED)));
        assert!(rejects_temperature_parameter(&refused(
            TEMPERATURE_REFUSED_RESPONSES
        )));

        // Another unsupported field, and another kind of error naming the
        // temperature field, both keep the value in the request.
        let other_param =
            TEMPERATURE_REFUSED.replace(r#""param": "temperature""#, r#""param": "top_p""#);
        assert!(!rejects_temperature_parameter(&refused(&other_param)));
        let other_type = TEMPERATURE_REFUSED.replace(
            r#""type": "invalid_request_error""#,
            r#""type": "server_error""#,
        );
        assert!(!rejects_temperature_parameter(&refused(&other_type)));

        assert!(!rejects_temperature_parameter(&refused("")));
    }

    #[test]
    fn rejects_temperature_parameter_matches_only_explicit_unsupported_errors() {
        let error = |status, message: &str| {
            OpenAiCompatError::ApiError(
                status,
                serde_json::json!({"error": {"message": message}}).to_string(),
            )
        };
        assert!(rejects_temperature_parameter(&error(
            reqwest::StatusCode::BAD_REQUEST,
            "Unsupported parameter: 'temperature' is not supported with this model."
        )));
        assert!(rejects_temperature_parameter(&OpenAiCompatError::ApiError(
            reqwest::StatusCode::UNPROCESSABLE_ENTITY,
            serde_json::json!({"error": {"param": "temperature", "code": "unsupported_parameter"}})
                .to_string(),
        )));
        assert!(!rejects_temperature_parameter(&error(
            reqwest::StatusCode::BAD_REQUEST,
            "Temperature must be between 0 and 1"
        )));
        assert!(!rejects_temperature_parameter(&error(
            reqwest::StatusCode::BAD_REQUEST,
            "Unsupported parameter: 'max_tokens'"
        )));
        assert!(!rejects_temperature_parameter(&error(
            reqwest::StatusCode::UNAUTHORIZED,
            "Unsupported parameter: 'temperature'"
        )));
    }

    /// Serve one canned reply per connection, in order, and record each
    /// request body.
    pub(crate) async fn serve_replies(
        replies: Vec<(u16, String)>,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
        serve_typed_replies(
            replies
                .into_iter()
                .map(|(status, body)| (status, "application/json", body))
                .collect(),
        )
        .await
    }

    /// As serve_replies, with each reply's content type given.
    pub(crate) async fn serve_typed_replies(
        replies: Vec<(u16, &'static str, String)>,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorder = seen.clone();
        tokio::spawn(async move {
            for (status, content_type, body) in replies {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 65536];
                let mut n = 0;
                let request = loop {
                    n += sock.read(&mut buf[n..]).await.unwrap();
                    let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                    if let Some((head, tail)) = text.split_once("\r\n\r\n") {
                        let len: usize = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length: "))
                            .and_then(|v| v.trim().parse().ok())
                            .unwrap_or(0);
                        if tail.len() >= len {
                            break tail.to_string();
                        }
                    }
                };
                recorder
                    .lock()
                    .unwrap()
                    .push(serde_json::from_str(&request).unwrap());
                let reply = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(reply.as_bytes()).await.unwrap();
                sock.shutdown().await.unwrap();
            }
        });
        (format!("http://{addr}/v1"), seen)
    }

    #[test]
    fn strip_temperature_reports_whether_the_field_was_present() {
        let mut body = serde_json::json!({"model": "m", "temperature": 0.0});
        assert!(strip_temperature(&mut body));
        assert!(body.get("temperature").is_none());
        assert!(!strip_temperature(&mut body));
        assert_eq!(body["model"], "m");
    }

    #[test]
    fn test_openai_compat_error_classification() {
        let cases = [
            (
                OpenAiCompatError::RateLimitExceeded(Duration::from_secs(7)),
                AiErrorClass::RateLimit {
                    retry_after: Duration::from_secs(7),
                },
            ),
            (
                OpenAiCompatError::TransientError(Duration::from_secs(11), "busy".to_string()),
                AiErrorClass::Transient {
                    retry_after: Duration::from_secs(11),
                },
            ),
            (
                OpenAiCompatError::AuthenticationError("bad key".to_string()),
                AiErrorClass::Fatal,
            ),
            (
                OpenAiCompatError::QuotaExhausted("no credits".to_string()),
                AiErrorClass::Fatal,
            ),
            (
                OpenAiCompatError::ApiError(
                    reqwest::StatusCode::SERVICE_UNAVAILABLE,
                    "unavailable".to_string(),
                ),
                AiErrorClass::Transient {
                    retry_after: DEFAULT_RETRY_AFTER,
                },
            ),
            (
                OpenAiCompatError::ApiError(
                    reqwest::StatusCode::BAD_REQUEST,
                    "bad request".to_string(),
                ),
                AiErrorClass::Fatal,
            ),
        ];

        for (err, expected) in cases {
            assert_eq!(err.ai_error_class(), expected);
        }
    }

    #[test]
    fn test_gateway_error_message_is_extracted_from_an_error_envelope() {
        let body = r#"{"error": {"message": "upstream model unavailable", "code": 502}}"#;
        assert_eq!(
            gateway_error_message(body).as_deref(),
            Some("upstream model unavailable")
        );
    }

    #[test]
    fn test_gateway_error_message_handles_a_bare_string_error() {
        let body = r#"{"error": "quota exhausted"}"#;
        assert_eq!(
            gateway_error_message(body).as_deref(),
            Some("quota exhausted")
        );
    }

    #[test]
    fn test_gateway_error_message_is_none_for_a_normal_response() {
        let body = r#"{"choices": [], "usage": {}}"#;
        assert_eq!(gateway_error_message(body), None);
    }

    /// A 200 whose body will not decode must not be classified by its status
    /// code. classify_status_code(200) is None, which falls through to Fatal,
    /// and Fatal skips the session's bounded retry and restarts the review from
    /// its first stage over a single bad response.
    #[test]
    fn test_an_undecodable_success_body_is_transient_not_fatal() {
        // What the old code produced for this case.
        let as_api_error = OpenAiCompatError::ApiError(
            reqwest::StatusCode::OK,
            "Parse error: missing field `choices`".to_string(),
        );
        assert_eq!(
            as_api_error.ai_error_class(),
            AiErrorClass::Fatal,
            "a 200 ApiError still classifies Fatal, which is why it is no longer used here"
        );

        // What it produces now.
        let retry_after = Duration::from_secs(30);
        let err = OpenAiCompatError::TransientError(
            retry_after,
            "endpoint returned an error body: upstream model unavailable".to_string(),
        );
        assert_eq!(
            err.ai_error_class(),
            AiErrorClass::Transient { retry_after }
        );
    }

    #[test]
    fn test_api_error_capacity_exceeded_classifies_as_transient() {
        // A 498 (a non-standard capacity-exceeded signal) falls into the
        // ApiError catch-all, which defers to classify_status_code and retries.
        let err = OpenAiCompatError::ApiError(
            reqwest::StatusCode::from_u16(498).unwrap(),
            "capacity_exceeded".to_string(),
        );

        assert_eq!(
            err.ai_error_class(),
            AiErrorClass::Transient {
                retry_after: DEFAULT_RETRY_AFTER
            }
        );
    }

    /// The live body an exhausted account returns, and the one a genuine
    /// rate limit returns.  Both are 429; only `error.type` separates them.
    #[test]
    fn test_insufficient_quota_is_told_from_a_rate_limit() {
        let exhausted = r#"{"error":{"message":"You have no credits remaining.",
            "type":"insufficient_quota","param":null,
            "code":"credit_balance_exhausted"}}"#;
        let throttled = r#"{"error":{"message":"Rate limit reached. Please retry in 1.2s",
            "type":"requests","param":null,"code":"rate_limit_exceeded"}}"#;

        assert!(is_insufficient_quota(exhausted));
        assert!(!is_insufficient_quota(throttled));
        // An unparseable body still has to be told apart.
        assert!(is_insufficient_quota("502 Bad Gateway: insufficient_quota"));
        assert!(!is_insufficient_quota("502 Bad Gateway"));
    }

    #[test]
    fn test_normalize_base_url_appends_chat_completions() {
        // LM Studio style: just /v1
        assert_eq!(
            normalize_base_url("http://localhost:1234/v1", CHAT).unwrap(),
            "http://localhost:1234/v1/chat/completions"
        );
        // Trailing slash
        assert_eq!(
            normalize_base_url("http://localhost:1234/v1/", CHAT).unwrap(),
            "http://localhost:1234/v1/chat/completions"
        );
        // Already has full path
        assert_eq!(
            normalize_base_url("https://api.openai.com/v1/chat/completions", CHAT).unwrap(),
            "https://api.openai.com/v1/chat/completions"
        );
        // Full path with trailing slash
        assert_eq!(
            normalize_base_url("http://localhost:1234/v1/chat/completions/", CHAT).unwrap(),
            "http://localhost:1234/v1/chat/completions"
        );
        // Bare host
        assert_eq!(
            normalize_base_url("http://localhost:1234", CHAT).unwrap(),
            "http://localhost:1234/chat/completions"
        );
        // Test the specific nested bogus path scenario we analyzed
        assert!(normalize_base_url("http://localhost:1234/v1/text/completions", CHAT).is_err());
        // Bare host with different host
        assert_eq!(
            normalize_base_url("https://openai.com", CHAT).unwrap(),
            "https://openai.com/chat/completions"
        );
        // OpenRouter /api/v1 style paths
        assert_eq!(
            normalize_base_url("https://openrouter.ai/api/v1", CHAT).unwrap(),
            "https://openrouter.ai/api/v1/chat/completions"
        );
        assert_eq!(
            normalize_base_url("https://openrouter.ai/api/v1/", CHAT).unwrap(),
            "https://openrouter.ai/api/v1/chat/completions"
        );
        assert_eq!(
            normalize_base_url("https://openrouter.ai/api/v1/chat/completions", CHAT).unwrap(),
            "https://openrouter.ai/api/v1/chat/completions"
        );
        // z.ai / Zhipu endpoints: full URLs ending in /chat/completions are
        // accepted verbatim, so providers with otherwise-unrecognised paths
        // (direct API and coding-plan gateway) can be used via base_url only.
        assert_eq!(
            normalize_base_url("https://api.z.ai/api/paas/v4/chat/completions", CHAT).unwrap(),
            "https://api.z.ai/api/paas/v4/chat/completions"
        );
        let coding = "https://api.z.ai/api/coding/paas/v4/chat/completions";
        assert_eq!(normalize_base_url(coding, CHAT).unwrap(), coding);
        // Trailing slash on a full endpoint URL is trimmed
        let coding_slash = format!("{coding}/");
        assert_eq!(normalize_base_url(&coding_slash, CHAT).unwrap(), coding);
        // Paths that are not full chat/completions URLs and are not a known
        // shorthand are still rejected.
        assert!(normalize_base_url("https://api.z.ai/api/paas/v4", CHAT).is_err());
        // Test arbitrary deep nested paths that shouldn't be accepted
        let nested = "http://localhost:1234/v1/v1v1/text/completions";
        assert!(normalize_base_url(nested, CHAT).is_err());
        // Test strings completely lacking a valid protocol scheme format
        assert!(normalize_base_url("completely-broken-input-string", CHAT).is_err());
    }

    #[test]
    fn test_lenient_option_drops_a_shape_it_cannot_read() -> Result<()> {
        #[derive(Debug, Default, Deserialize)]
        struct Details {
            #[serde(default)]
            cached_tokens: Option<u32>,
        }

        #[derive(Debug, Deserialize)]
        struct Usage {
            #[serde(default, deserialize_with = "lenient_option")]
            details: Option<Details>,
        }

        let usage: Usage = serde_json::from_str(r#"{"details": {"cached_tokens": 12}}"#)?;
        assert_eq!(usage.details.and_then(|d| d.cached_tokens), Some(12));

        for details in [r#"{"cached_tokens": 1920.5}"#, r#""1920""#, "null"] {
            let usage: Usage = serde_json::from_str(&format!(r#"{{"details": {details}}}"#))?;
            assert!(usage.details.is_none(), "{details}");
        }

        Ok(())
    }

    #[test]
    fn test_parse_retry_after_delta_seconds() {
        assert_eq!(parse_retry_after("30"), Some(Duration::from_secs(30)));
        assert_eq!(parse_retry_after("  30  "), Some(Duration::from_secs(30)));
        assert_eq!(parse_retry_after("0"), Some(Duration::ZERO));
    }

    #[test]
    fn test_parse_retry_after_fractional_seconds() {
        // Not in the spec, but gateways send it.
        let d = parse_retry_after("1.5").expect("fractional accepted");
        assert!((d.as_secs_f64() - 1.5).abs() < 1e-9, "{d:?}");
    }

    #[test]
    fn test_parse_retry_after_http_date_is_not_dropped() {
        // The form an integer-only parser silently discards.
        let future = chrono::Utc::now() + chrono::Duration::seconds(120);
        let header = future.format("%a, %d %b %Y %H:%M:%S GMT").to_string();
        let d = parse_retry_after(&header).expect("HTTP-date must parse");
        // Allow slack for the clock moving between formatting and parsing.
        assert!(
            d.as_secs() >= 110 && d.as_secs() <= 121,
            "expected ~120s, got {d:?} from {header:?}"
        );
    }

    #[test]
    fn test_parse_retry_after_past_date_is_zero() {
        let past = chrono::Utc::now() - chrono::Duration::seconds(600);
        let header = past.format("%a, %d %b %Y %H:%M:%S GMT").to_string();
        assert_eq!(parse_retry_after(&header), Some(Duration::ZERO));
    }

    #[test]
    fn test_parse_retry_after_rejects_garbage() {
        assert_eq!(parse_retry_after(""), None);
        assert_eq!(parse_retry_after("soon"), None);
        assert_eq!(parse_retry_after("-5"), None);
    }
}
