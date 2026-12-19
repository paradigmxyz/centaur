//! Token endpoint requests and their outcome classification.
//!
//! SECURITY: nothing here logs or returns form values, tokens, or response
//! bodies. Errors carry only a stage, an OAuth error code, and an HTTP status.

use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::{
    header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap},
    multipart, redirect,
};
use serde_json::{Value, json};
use url::Url;

use crate::telemetry;

const MAX_BODY_BYTES: usize = 64 * 1024;
/// Caps a credential's `refresh_timeout_seconds`, so a refresh, which makes at
/// most two requests, fits in the shutdown grace period (see the chart's
/// `tokenBroker.terminationGracePeriodSeconds`).
pub(crate) const MAX_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
pub(crate) const DEFAULT_GCP_METADATA_TOKEN_URL: &str =
    "http://169.254.169.254/computeMetadata/v1/instance/service-accounts/default/token";
pub(crate) const DEFAULT_GCP_STS_URL: &str = "https://sts.googleapis.com/v1/token";
pub(crate) const DEFAULT_GCP_IAM_CREDENTIALS_URL: &str = "https://iamcredentials.googleapis.com";
pub(crate) const DEFAULT_GCP_WORKLOAD_IDENTITY_TOKEN_PATH: &str =
    "/var/run/secrets/gcp-workload-identity/token";
const GCP_CLOUD_PLATFORM_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";

#[derive(Clone, Debug)]
pub(crate) struct GcpWorkloadIdentityConfig {
    /// Workload Identity Federation audience (`//iam.googleapis.com/...`).
    /// When set, the broker reads a projected Kubernetes ServiceAccount JWT
    /// from `token_path` and exchanges it at `sts_url` instead of calling the
    /// GKE metadata server.
    pub audience: Option<String>,
    pub token_path: String,
    pub sts_url: String,
    pub metadata_token_url: String,
    /// Pinned base URL for Google IAM Credentials impersonation requests.
    /// Never taken from a credential row's `token_endpoint`.
    pub iam_credentials_base_url: String,
}

impl Default for GcpWorkloadIdentityConfig {
    fn default() -> Self {
        Self {
            audience: None,
            token_path: DEFAULT_GCP_WORKLOAD_IDENTITY_TOKEN_PATH.to_owned(),
            sts_url: DEFAULT_GCP_STS_URL.to_owned(),
            metadata_token_url: DEFAULT_GCP_METADATA_TOKEN_URL.to_owned(),
            iam_credentials_base_url: DEFAULT_GCP_IAM_CREDENTIALS_URL.to_owned(),
        }
    }
}

pub(crate) enum RequestBody {
    Form(Vec<(&'static str, String)>),
    Multipart(Vec<(&'static str, String)>),
    Empty,
}

#[derive(Clone, Copy)]
pub(crate) enum ResponseFormat {
    OAuth,
    GitHubApp,
}

pub(crate) struct TokenRequest<'a> {
    /// The `provider` metrics label.
    pub provider: &'a str,
    pub url: &'a str,
    pub body: RequestBody,
    pub headers: HeaderMap,
    /// Treat a 4xx without an OAuth error body as unrecoverable.
    pub strict_4xx: bool,
    pub response_format: ResponseFormat,
    pub timeout: Duration,
}

#[derive(Debug, PartialEq)]
pub(crate) struct TokenResponse {
    pub access_token: String,
    /// `None` when the endpoint did not rotate the refresh token.
    pub refresh_token: Option<String>,
    /// `None` when the endpoint omitted `expires_in`.
    pub expires_in: Option<i64>,
}

/// A failed token request. Retryable failures are transient (network, 5xx,
/// 429, gateway-shaped 4xx, malformed 2xx, configuration); the rest mean the
/// credential is dead until a person re-authorizes it.
#[derive(Debug, PartialEq)]
pub(crate) struct RefreshError {
    pub stage: &'static str,
    /// The OAuth error code, or for network failures, what failed.
    pub code: Option<String>,
    pub status: Option<u16>,
    pub retryable: bool,
}

impl RefreshError {
    fn retryable(stage: &'static str, status: Option<u16>) -> Self {
        Self {
            stage,
            code: None,
            status,
            retryable: true,
        }
    }

    /// A request that failed before a complete response arrived.
    fn network(error: &reqwest::Error, status: Option<u16>) -> Self {
        let failure = if error.is_timeout() {
            "timeout"
        } else if error.is_connect() {
            "connect"
        } else if error.is_body() || error.is_decode() {
            "body"
        } else {
            "request"
        };
        Self {
            code: Some(failure.to_owned()),
            ..Self::retryable("network", status)
        }
    }

    fn dead(stage: &'static str, code: String, status: u16) -> Self {
        Self {
            stage,
            code: Some(code),
            status: Some(status),
            retryable: false,
        }
    }

    /// A credential or OAuth app that cannot build a request, such as a missing
    /// client secret. Retried with backoff so fixing the app revives it.
    pub fn config(code: &str) -> Self {
        Self {
            stage: "config",
            code: Some(code.to_owned()),
            status: None,
            retryable: true,
        }
    }

    /// The label recorded as `dead_reason`: the OAuth error code, else the stage.
    pub fn reason(&self) -> &str {
        self.code.as_deref().unwrap_or(self.stage)
    }
}

#[derive(Clone)]
pub(crate) struct TokenClient {
    http: reqwest::Client,
    gcp_workload_identity: GcpWorkloadIdentityConfig,
}

impl TokenClient {
    #[cfg(test)]
    pub fn new() -> Result<Self, reqwest::Error> {
        Self::with_gcp_workload_identity(GcpWorkloadIdentityConfig::default())
    }

    pub fn with_gcp_workload_identity(
        gcp_workload_identity: GcpWorkloadIdentityConfig,
    ) -> Result<Self, reqwest::Error> {
        Ok(Self {
            http: reqwest::Client::builder()
                .redirect(redirect::Policy::none())
                .user_agent("centaur-token-broker")
                .build()?,
            gcp_workload_identity,
        })
    }

    pub async fn post(&self, request: TokenRequest<'_>) -> Result<TokenResponse, RefreshError> {
        let provider = request.provider;
        let result = self.send(request).await;
        telemetry::record_token_request(provider, request_result(&result));
        result
    }

    /// Mints a GCP OAuth2 access token by impersonating `target_service_account`
    /// via the pinned IAM Credentials endpoint using the broker's Workload
    /// Identity. The base Workload Identity token is never returned directly.
    pub async fn gcp_workload_identity_token(
        &self,
        provider: &str,
        target_service_account: &str,
        scopes: &[String],
        timeout: Duration,
    ) -> Result<TokenResponse, RefreshError> {
        let result = self
            .send_gcp_workload_identity(target_service_account, scopes, timeout)
            .await;
        telemetry::record_token_request(provider, request_result(&result));
        result
    }

    async fn send(&self, request: TokenRequest<'_>) -> Result<TokenResponse, RefreshError> {
        let builder = self
            .http
            .post(request.url)
            .timeout(request.timeout)
            .header(ACCEPT, "application/json");
        let builder = match request.body {
            RequestBody::Multipart(fields) => {
                let form = fields
                    .into_iter()
                    .fold(multipart::Form::new(), |form, (name, value)| {
                        form.text(name, value)
                    });
                builder.multipart(form)
            }
            RequestBody::Form(fields) => builder.form(&fields),
            RequestBody::Empty => builder,
        };
        // Credential headers go last so they override the defaults.
        let response = builder
            .headers(request.headers)
            .send()
            .await
            .map_err(|error| RefreshError::network(&error, None))?;
        let status = response.status().as_u16();
        let rate_limited = is_rate_limited(status, response.headers());
        let (_, body) = read_body(response).await?;
        interpret(
            status,
            &body,
            request.strict_4xx,
            request.response_format,
            rate_limited,
        )
    }

    async fn send_gcp_workload_identity(
        &self,
        target_service_account: &str,
        scopes: &[String],
        timeout: Duration,
    ) -> Result<TokenResponse, RefreshError> {
        // Validate the target and build the pinned impersonation URL before
        // minting a base token so invalid targets never trigger metadata/STS
        // calls and the base token can never be sent to an arbitrary host.
        let endpoint = pinned_impersonate_url(
            &self.gcp_workload_identity.iam_credentials_base_url,
            target_service_account,
        )?;
        let base_scopes = [GCP_CLOUD_PLATFORM_SCOPE.to_owned()];
        let base = if let Some(audience) = self
            .gcp_workload_identity
            .audience
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            self.gcp_sts_token(audience, &base_scopes, timeout).await?
        } else {
            self.gcp_metadata_token(&base_scopes, timeout).await?
        };
        self.gcp_impersonate_access_token(endpoint, &base.access_token, scopes, timeout)
            .await
    }

    async fn gcp_metadata_token(
        &self,
        scopes: &[String],
        timeout: Duration,
    ) -> Result<TokenResponse, RefreshError> {
        let mut url = Url::parse(&self.gcp_workload_identity.metadata_token_url)
            .map_err(|_| RefreshError::config("invalid_gcp_metadata_url"))?;
        if !scopes.is_empty() {
            url.query_pairs_mut()
                .append_pair("scopes", &scopes.join(","));
        }
        let response = self
            .http
            .get(url)
            .timeout(timeout)
            .header(ACCEPT, "application/json")
            .header("Metadata-Flavor", "Google")
            .send()
            .await
            .map_err(|error| RefreshError::network(&error, None))?;
        let (status, body) = read_body(response).await?;
        interpret_gcp_token(status, &body)
    }

    async fn gcp_sts_token(
        &self,
        audience: &str,
        scopes: &[String],
        timeout: Duration,
    ) -> Result<TokenResponse, RefreshError> {
        let subject_token = tokio::fs::read_to_string(&self.gcp_workload_identity.token_path)
            .await
            .ok()
            .map(|token| token.trim().to_owned())
            .filter(|token| !token.is_empty())
            .ok_or_else(|| RefreshError::config("gcp_workload_identity_token_missing"))?;
        let payload = serde_json::to_vec(&json!({
            "grantType": "urn:ietf:params:oauth:grant-type:token-exchange",
            "audience": audience,
            "scope": scopes.join(" "),
            "requestedTokenType": "urn:ietf:params:oauth:token-type:access_token",
            "subjectTokenType": "urn:ietf:params:oauth:token-type:jwt",
            "subjectToken": subject_token,
        }))
        .map_err(|_| RefreshError::config("invalid_gcp_sts_payload"))?;
        let response = self
            .http
            .post(&self.gcp_workload_identity.sts_url)
            .timeout(timeout)
            .header(ACCEPT, "application/json")
            .header(CONTENT_TYPE, "application/json")
            .body(payload)
            .send()
            .await
            .map_err(|error| RefreshError::network(&error, None))?;
        let (status, body) = read_body(response).await?;
        interpret_gcp_token(status, &body)
    }

    async fn gcp_impersonate_access_token(
        &self,
        endpoint: Url,
        base_token: &str,
        scopes: &[String],
        timeout: Duration,
    ) -> Result<TokenResponse, RefreshError> {
        let payload = serde_json::to_vec(&json!({ "scope": scopes }))
            .map_err(|_| RefreshError::config("invalid_gcp_impersonation_payload"))?;
        let response = self
            .http
            .post(endpoint)
            .timeout(timeout)
            .header(ACCEPT, "application/json")
            .header(CONTENT_TYPE, "application/json")
            .header(AUTHORIZATION, format!("Bearer {base_token}"))
            .body(payload)
            .send()
            .await
            .map_err(|error| RefreshError::network(&error, None))?;
        let (status, body) = read_body(response).await?;
        interpret_gcp_impersonation(status, &body, Utc::now())
    }
}

/// Builds the pinned IAM Credentials `:generateAccessToken` URL from the
/// broker's configured base URL and a validated service account identifier.
const MAX_GCP_SERVICE_ACCOUNT_LEN: usize = 256;

fn is_valid_gcp_service_account(value: &str) -> bool {
    let sa = value.trim();
    if sa.is_empty() || sa.len() > MAX_GCP_SERVICE_ACCOUNT_LEN {
        return false;
    }
    let Some((local, domain)) = sa.split_once('@') else {
        return false;
    };
    if domain.contains('@') || local.is_empty() || local.starts_with('.') || local.ends_with('.') {
        return false;
    }
    if !local
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return false;
    }
    if !domain.ends_with(".gserviceaccount.com") || domain == ".gserviceaccount.com" {
        return false;
    }
    domain.split('.').all(|label| {
        !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    })
}

/// Builds the pinned IAM Credentials `:generateAccessToken` URL from the
/// broker's configured base URL and a validated GCP service account email.
fn pinned_impersonate_url(base_url: &str, service_account: &str) -> Result<Url, RefreshError> {
    let sa = service_account.trim();
    if !is_valid_gcp_service_account(sa) {
        return Err(RefreshError::config("invalid_gcp_service_account"));
    }
    let mut url = Url::parse(base_url)
        .map_err(|_| RefreshError::config("invalid_gcp_iam_credentials_url"))?;
    let expected_host = url.host_str().map(str::to_owned);
    let expected_port = url.port_or_known_default();
    let expected_scheme = url.scheme().to_owned();
    url.set_path(&format!(
        "/v1/projects/-/serviceAccounts/{sa}:generateAccessToken"
    ));
    url.set_query(None);
    url.set_fragment(None);
    if url.scheme() != expected_scheme
        || url.host_str() != expected_host.as_deref()
        || url.port_or_known_default() != expected_port
    {
        return Err(RefreshError::config("invalid_gcp_service_account"));
    }
    Ok(url)
}

async fn read_body(mut response: reqwest::Response) -> Result<(u16, Vec<u8>), RefreshError> {
    let status = response.status().as_u16();
    let mut body = Vec::new();
    while body.len() < MAX_BODY_BYTES {
        match response.chunk().await {
            Ok(Some(chunk)) => body.extend_from_slice(&chunk),
            Ok(None) => break,
            Err(error) => return Err(RefreshError::network(&error, Some(status))),
        }
    }
    body.truncate(MAX_BODY_BYTES);
    Ok((status, body))
}

/// GitHub signals primary and secondary rate limits with 403 plus
/// `retry-after` or `x-ratelimit-remaining: 0` in addition to 429.
fn is_rate_limited(status: u16, headers: &HeaderMap) -> bool {
    status == 429
        || (status == 403
            && (headers.contains_key("retry-after")
                || headers
                    .get("x-ratelimit-remaining")
                    .and_then(|value| value.to_str().ok())
                    .is_some_and(|value| value.trim() == "0")))
}

/// The `result` metrics label for one token request.
fn request_result(result: &Result<TokenResponse, RefreshError>) -> &'static str {
    let Err(error) = result else {
        return "success";
    };
    match (error.stage, error.status) {
        ("network", _) => match error.code.as_deref() {
            Some("timeout") => "timeout",
            Some("connect") => "connection_failed",
            _ => "network_error",
        },
        // Any response that marks the credential dead, including Preqin's
        // bare 4xx.
        _ if !error.retryable => "rejected",
        ("parse", _) => "malformed",
        (_, Some(429)) => "rate_limited",
        (_, Some(status)) if status >= 500 => "server_error",
        (_, Some(300..=399)) => "redirect",
        _ => "client_error",
    }
}

/// Classifies a token endpoint response.
fn interpret(
    status: u16,
    body: &[u8],
    strict_4xx: bool,
    response_format: ResponseFormat,
    rate_limited: bool,
) -> Result<TokenResponse, RefreshError> {
    let parsed: Option<Value> = serde_json::from_slice(body).ok();
    let error_code = parsed
        .as_ref()
        .and_then(|body| body.get("error"))
        .and_then(Value::as_str)
        .filter(|code| !code.trim().is_empty())
        .map(str::to_owned);

    if !(200..300).contains(&status) {
        if status / 100 == 5 || status == 429 || rate_limited {
            return Err(RefreshError {
                code: error_code,
                ..RefreshError::retryable("http", Some(status))
            });
        }
        return match error_code {
            Some(code) => Err(RefreshError::dead("oauth", code, status)),
            None if strict_4xx => Err(RefreshError::dead("http", format!("http_{status}"), status)),
            // Most likely a gateway or rate limiter rather than the IdP.
            None => Err(RefreshError::retryable("http", Some(status))),
        };
    }

    // A gateway can corrupt a 2xx body without the credential being invalid.
    let malformed = || RefreshError::retryable("parse", Some(status));
    let body = parsed
        .as_ref()
        .and_then(Value::as_object)
        .ok_or_else(malformed)?;
    match response_format {
        ResponseFormat::GitHubApp => {
            let access_token = present_string(body.get("token")).ok_or_else(malformed)?;
            let expires_in = match body.get("expires_at") {
                None | Some(Value::Null) => None,
                Some(Value::String(timestamp)) => {
                    let expires_at =
                        DateTime::parse_from_rfc3339(timestamp.trim()).map_err(|_| malformed())?;
                    let seconds = (expires_at.with_timezone(&Utc) - Utc::now()).num_seconds();
                    Some(seconds.max(1))
                }
                Some(_) => return Err(malformed()),
            };
            Ok(TokenResponse {
                access_token,
                refresh_token: None,
                expires_in,
            })
        }
        ResponseFormat::OAuth => {
            // Slack reports token errors as `{"ok": false, "error": ...}` with a 200.
            if body.get("ok") == Some(&Value::Bool(false))
                && let Some(code) = error_code
            {
                return Err(RefreshError::dead("oauth", code, status));
            }
            let access_token = present_string(body.get("access_token")).ok_or_else(malformed)?;
            let expires_in = match body.get("expires_in") {
                None | Some(Value::Null) => None,
                Some(Value::Number(number)) => Some(
                    number
                        .as_i64()
                        .or_else(|| number.as_f64().map(|seconds| seconds as i64))
                        .ok_or_else(malformed)?,
                ),
                Some(Value::String(seconds)) => {
                    Some(seconds.trim().parse().map_err(|_| malformed())?)
                }
                Some(_) => return Err(malformed()),
            };
            Ok(TokenResponse {
                access_token,
                refresh_token: present_string(body.get("refresh_token")),
                expires_in,
            })
        }
    }
}

fn present_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
}

/// Parses a GCE metadata server or GCP STS OAuth2 token response.
/// Errors stay retryable so IAM propagation or transient metadata/STS issues
/// recover automatically with backoff.
fn interpret_gcp_token(status: u16, body: &[u8]) -> Result<TokenResponse, RefreshError> {
    let parsed: Option<Value> = serde_json::from_slice(body).ok();
    if !(200..300).contains(&status) {
        let code = parsed
            .as_ref()
            .and_then(|body| body.get("error"))
            .and_then(|error| {
                error
                    .as_str()
                    .or_else(|| error.get("status").and_then(Value::as_str))
            })
            .filter(|code| !code.trim().is_empty())
            .map(str::to_owned);
        return Err(RefreshError {
            code,
            ..RefreshError::retryable("http", Some(status))
        });
    }
    interpret(status, body, false, ResponseFormat::OAuth, false)
}

/// Parses a Google IAM Credentials `:generateAccessToken` response:
/// `{"accessToken": "...", "expireTime": "2026-04-01T12:00:00Z"}`.
/// Errors stay retryable so IAM binding propagation heals automatically.
fn interpret_gcp_impersonation(
    status: u16,
    body: &[u8],
    now: DateTime<Utc>,
) -> Result<TokenResponse, RefreshError> {
    let parsed: Option<Value> = serde_json::from_slice(body).ok();
    if !(200..300).contains(&status) {
        let code = parsed
            .as_ref()
            .and_then(|body| body.get("error"))
            .and_then(|error| {
                error
                    .get("status")
                    .and_then(Value::as_str)
                    .or_else(|| error.as_str())
            })
            .filter(|code| !code.trim().is_empty())
            .map(str::to_owned);
        return Err(RefreshError {
            code,
            ..RefreshError::retryable("http", Some(status))
        });
    }
    let malformed = || RefreshError::retryable("parse", Some(status));
    let object = parsed
        .as_ref()
        .and_then(Value::as_object)
        .ok_or_else(malformed)?;
    let access_token = present_string(object.get("accessToken")).ok_or_else(malformed)?;
    let expires_in = match object.get("expireTime") {
        None | Some(Value::Null) => None,
        Some(Value::String(expire_time)) => {
            let parsed_time = DateTime::parse_from_rfc3339(expire_time).map_err(|_| malformed())?;
            Some((parsed_time.with_timezone(&Utc) - now).num_seconds().max(0))
        }
        Some(_) => return Err(malformed()),
    };
    Ok(TokenResponse {
        access_token,
        refresh_token: None,
        expires_in,
    })
}

#[cfg(test)]
mod tests {
    use chrono::{TimeDelta, TimeZone, Utc};
    use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

    use super::{
        RefreshError, ResponseFormat, TokenResponse, interpret, interpret_gcp_impersonation,
        interpret_gcp_token, is_rate_limited,
    };

    fn retryable(stage: &'static str, status: u16) -> RefreshError {
        RefreshError {
            stage,
            code: None,
            status: Some(status),
            retryable: true,
        }
    }

    fn dead(stage: &'static str, code: &str, status: u16) -> RefreshError {
        RefreshError {
            stage,
            code: Some(code.to_owned()),
            status: Some(status),
            retryable: false,
        }
    }

    #[test]
    fn parses_successful_responses() {
        assert_eq!(
            interpret(
                200,
                br#"{"access_token":"AT","refresh_token":"RT","expires_in":3600}"#,
                false,
                ResponseFormat::OAuth,
                false,
            ),
            Ok(TokenResponse {
                access_token: "AT".into(),
                refresh_token: Some("RT".into()),
                expires_in: Some(3600),
            })
        );
        // No rotation, no expiry, and string or fractional expiries.
        assert_eq!(
            interpret(
                200,
                br#"{"access_token":"AT","refresh_token":""}"#,
                false,
                ResponseFormat::OAuth,
                false,
            ),
            Ok(TokenResponse {
                access_token: "AT".into(),
                refresh_token: None,
                expires_in: None,
            })
        );
        for body in [
            br#"{"access_token":"AT","expires_in":"60"}"#.as_slice(),
            br#"{"access_token":"AT","expires_in":60.9}"#,
        ] {
            assert_eq!(
                interpret(200, body, false, ResponseFormat::OAuth, false)
                    .unwrap()
                    .expires_in,
                Some(60)
            );
        }
    }

    #[test]
    fn parses_github_app_responses() {
        let expires_at = (Utc::now() + TimeDelta::seconds(3600)).to_rfc3339();
        let body = format!(r#"{{"token":"ghs_test","expires_at":"{expires_at}"}}"#);
        let parsed =
            interpret(201, body.as_bytes(), true, ResponseFormat::GitHubApp, false).unwrap();
        assert_eq!(parsed.access_token, "ghs_test");
        assert_eq!(parsed.refresh_token, None);
        let expires_in = parsed.expires_in.unwrap();
        assert!((3590..=3601).contains(&expires_in), "got {expires_in}");

        let no_expiry = interpret(
            201,
            br#"{"token":"ghs_test"}"#,
            true,
            ResponseFormat::GitHubApp,
            false,
        )
        .unwrap();
        assert_eq!(no_expiry.expires_in, None);

        assert_eq!(
            interpret(
                401,
                br#"{"message":"Bad credentials"}"#,
                true,
                ResponseFormat::GitHubApp,
                false,
            ),
            Err(dead("http", "http_401", 401))
        );
        // GitHub 403 rate limits are retryable instead of permanently killing the credential.
        assert_eq!(
            interpret(
                403,
                br#"{"message":"API rate limit exceeded"}"#,
                true,
                ResponseFormat::GitHubApp,
                true,
            ),
            Err(retryable("http", 403))
        );
        let mut rl_headers = HeaderMap::new();
        rl_headers.insert(
            HeaderName::from_static("x-ratelimit-remaining"),
            HeaderValue::from_static("0"),
        );
        assert!(is_rate_limited(403, &rl_headers));
        assert!(!is_rate_limited(403, &HeaderMap::new()));

        assert_eq!(
            interpret(
                201,
                br#"{"token":"ghs_test","expires_at":"not-a-timestamp"}"#,
                true,
                ResponseFormat::GitHubApp,
                false,
            ),
            Err(retryable("parse", 201))
        );
    }

    #[test]
    fn rejected_credentials_are_dead() {
        assert_eq!(
            interpret(
                400,
                br#"{"error":"invalid_grant"}"#,
                false,
                ResponseFormat::OAuth,
                false,
            ),
            Err(dead("oauth", "invalid_grant", 400))
        );
        assert_eq!(
            interpret(
                200,
                br#"{"ok":false,"error":"invalid_refresh_token"}"#,
                false,
                ResponseFormat::OAuth,
                false,
            ),
            Err(dead("oauth", "invalid_refresh_token", 200))
        );
        assert_eq!(
            interpret(400, b"", true, ResponseFormat::OAuth, false),
            Err(dead("http", "http_400", 400))
        );
        assert_eq!(
            dead("oauth", "invalid_grant", 400).reason(),
            "invalid_grant"
        );
    }

    #[test]
    fn transient_failures_are_retryable() {
        assert_eq!(
            interpret(503, b"upstream down", false, ResponseFormat::OAuth, false),
            Err(retryable("http", 503))
        );
        assert_eq!(
            interpret(429, b"", true, ResponseFormat::OAuth, true),
            Err(retryable("http", 429))
        );
        assert_eq!(
            interpret(400, b"", false, ResponseFormat::OAuth, false),
            Err(retryable("http", 400))
        );
        assert_eq!(
            interpret(302, b"", false, ResponseFormat::OAuth, false),
            Err(retryable("http", 302))
        );
        assert_eq!(
            interpret(
                503,
                br#"{"error":"temporarily_unavailable"}"#,
                false,
                ResponseFormat::OAuth,
                false,
            ),
            Err(RefreshError {
                code: Some("temporarily_unavailable".into()),
                ..retryable("http", 503)
            })
        );
        for body in [
            b"not json{".as_slice(),
            br#"[]"#,
            br#"{"access_token":""}"#,
            br#"{"access_token":"AT","expires_in":"soon"}"#,
        ] {
            assert_eq!(
                interpret(200, body, false, ResponseFormat::OAuth, false),
                Err(retryable("parse", 200))
            );
        }
    }

    #[test]
    fn parses_gcp_impersonation_responses() {
        let now = Utc.with_ymd_and_hms(2026, 4, 1, 11, 0, 0).unwrap();
        assert_eq!(
            interpret_gcp_impersonation(
                200,
                br#"{"accessToken":"ya29.impersonated","expireTime":"2026-04-01T12:00:00Z"}"#,
                now,
            ),
            Ok(TokenResponse {
                access_token: "ya29.impersonated".into(),
                refresh_token: None,
                expires_in: Some(3600),
            })
        );
        // IAM permission errors stay retryable so IAM propagation heals automatically.
        assert_eq!(
            interpret_gcp_impersonation(
                403,
                br#"{"error":{"code":403,"message":"denied","status":"PERMISSION_DENIED"}}"#,
                now,
            ),
            Err(RefreshError {
                code: Some("PERMISSION_DENIED".into()),
                ..retryable("http", 403)
            })
        );
        assert_eq!(
            interpret_gcp_token(403, br#"{"error":"access_denied"}"#),
            Err(RefreshError {
                code: Some("access_denied".into()),
                ..retryable("http", 403)
            })
        );
    }
}
