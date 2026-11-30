//! The brain's HTTP call helpers: bearer-authenticated JSON `POST` and `GET`
//! to in-cluster services, with bounded answers and redacted URLs in errors.

use std::time::Duration;

use reqwest::StatusCode;
use serde::Serialize;
use serde_json::Value;

/// What a service answered.
pub(crate) enum Reply {
    /// A 2xx answer and its JSON body.
    Ok(Value),
    /// Any other status, with the body's error message.
    Status(StatusCode, String),
}

/// How a call reads in errors, and how much of an answer it accepts.
pub(crate) struct Service {
    /// Names the service in messages, e.g. "Code Mode".
    pub name: &'static str,
    pub max_response_bytes: usize,
    /// Why a too-large answer was refused, for the model.
    pub too_large: &'static str,
}

/// `POST` `body` as JSON with `token` as the bearer.
pub(crate) async fn post_json(
    client: &reqwest::Client,
    service: &Service,
    url: &str,
    token: &str,
    body: &impl Serialize,
    timeout: Duration,
) -> Result<Reply, String> {
    let request = client
        .post(url)
        .bearer_auth(token)
        .json(body)
        .timeout(timeout);
    send_json(request, service, timeout).await
}

/// `GET` JSON with `token` as the bearer.
pub(crate) async fn get_json(
    client: &reqwest::Client,
    service: &Service,
    url: &str,
    token: &str,
    timeout: Duration,
) -> Result<Reply, String> {
    let request = client.get(url).bearer_auth(token).timeout(timeout);
    send_json(request, service, timeout).await
}

async fn send_json(
    request: reqwest::RequestBuilder,
    service: &Service,
    timeout: Duration,
) -> Result<Reply, String> {
    let unreachable = |error: reqwest::Error| {
        if error.is_timeout() {
            format!(
                "{} did not answer within {} s.",
                service.name,
                timeout.as_secs()
            )
        } else {
            format!("{} is unreachable: {}", service.name, without_url(&error))
        }
    };
    let mut response = request.send().await.map_err(unreachable)?;
    let status = response.status();
    let max = service.max_response_bytes;
    if response
        .content_length()
        .is_some_and(|length| length > max as u64)
    {
        return Err(service.too_large.to_owned());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(unreachable)? {
        if bytes.len() + chunk.len() > max {
            return Err(service.too_large.to_owned());
        }
        bytes.extend_from_slice(&chunk);
    }
    if !status.is_success() {
        return Ok(Reply::Status(status, error_message(&bytes)));
    }
    serde_json::from_slice(&bytes)
        .map(Reply::Ok)
        .map_err(|error| format!("{} answered unreadable JSON: {error}", service.name))
}

/// The `error` of a JSON error body, or its text, shortened.
pub(crate) fn error_message(bytes: &[u8]) -> String {
    let text = serde_json::from_slice::<Value>(bytes)
        .ok()
        .and_then(|body| body.get("error").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| String::from_utf8_lossy(bytes).into_owned());
    let text = text.trim();
    match text.char_indices().nth(500) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.to_owned(),
    }
}

/// A transport error without its URL, which names in-cluster hosts.
pub(crate) fn without_url(error: &reqwest::Error) -> String {
    use std::error::Error as _;
    let mut message = String::new();
    let mut source = error.source();
    while let Some(cause) = source {
        if !message.is_empty() {
            message.push_str(": ");
        }
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    if message.is_empty() {
        "request failed".to_owned()
    } else {
        message
    }
}
