//! Stateless HTTP-to-Postgres gateway for Code Mode connectors.
//!
//! `iron-proxy` authenticates requests with `X-Pg-Gateway-Auth` and injects
//! `X-Centaur-Pg-Dsn` per granted `/v1/databases/{database}/query` path (and
//! `X-Centaur-Pg-Databases` on `GET /v1/databases`). This service holds no
//! database credentials of its own and never pools connections across requests.

mod decode;

use std::{str::FromStr, sync::Arc, time::Duration};

use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Path, State},
    http::{HeaderMap, Request, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use decode::{CellTooLarge, ColumnMeta, extract_columns, row_to_json};
use futures_util::TryStreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{
    Connection,
    postgres::{PgConnectOptions, PgConnection},
};
use subtle::ConstantTimeEq;
use tokio::sync::Semaphore;
use tracing::{error, warn};

/// Header carrying the shared secret injected by `iron-proxy`.
pub const AUTH_HEADER: &str = "x-pg-gateway-auth";
/// Header carrying the upstream Postgres DSN injected by `iron-proxy`.
pub const DSN_HEADER: &str = "x-centaur-pg-dsn";
/// Header carrying the comma-separated list of granted database names.
pub const DATABASES_HEADER: &str = "x-centaur-pg-databases";

const MIN_TIMEOUT_MS: u64 = 100;
const HARD_MAX_TIMEOUT_MS: u64 = 300_000;
const HARD_MAX_ROWS: usize = 10_000;
const MAX_REQUEST_BODY_BYTES: usize = 256 * 1024;
const MAX_DATABASE_NAME_LEN: usize = 128;

/// Runtime configuration for the Postgres gateway.
#[derive(Clone, Debug)]
pub struct Config {
    pub auth_token: String,
    pub default_timeout: Duration,
    pub max_timeout: Duration,
    pub default_max_rows: usize,
    pub max_rows: usize,
    pub max_response_bytes: usize,
    pub max_concurrency: usize,
}

impl Config {
    pub fn with_auth_token(auth_token: impl Into<String>) -> Self {
        Self {
            auth_token: auth_token.into(),
            default_timeout: Duration::from_secs(30),
            max_timeout: Duration::from_millis(HARD_MAX_TIMEOUT_MS),
            default_max_rows: 1_000,
            max_rows: HARD_MAX_ROWS,
            max_response_bytes: 4 * 1024 * 1024,
            max_concurrency: 64,
        }
    }
}

#[derive(Clone)]
struct AppState {
    config: Arc<Config>,
    permits: Arc<Semaphore>,
}

#[derive(Debug, Deserialize)]
struct QueryRequest {
    sql: String,
    #[serde(default)]
    params: Vec<Value>,
    max_rows: Option<usize>,
    timeout_ms: Option<u64>,
}

#[derive(Debug, Serialize)]
struct QueryResponse {
    columns: Vec<ColumnMeta>,
    rows: Vec<Value>,
    row_count: usize,
    truncated: bool,
}

#[derive(Debug, Serialize)]
struct DatabasesResponse {
    databases: Vec<String>,
}

#[derive(Debug, Serialize)]
struct ErrorResponse {
    error: String,
}

#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(ErrorResponse {
                error: self.message,
            }),
        )
            .into_response()
    }
}

/// Build the HTTP router for the Postgres gateway.
pub fn router(config: Config) -> Router {
    let permits = Arc::new(Semaphore::new(config.max_concurrency.max(1)));
    let state = AppState {
        config: Arc::new(config),
        permits,
    };
    let api = Router::new()
        .route("/v1/databases", get(list_databases))
        .route("/v1/databases/{database}/query", post(run_query))
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BODY_BYTES))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            limit_inflight_and_deadline,
        ));
    Router::new()
        .route("/healthz", get(|| async { StatusCode::OK }))
        .merge(api)
        .with_state(state)
}

async fn limit_inflight_and_deadline(
    State(state): State<AppState>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let Ok(_permit) = state.permits.clone().try_acquire_owned() else {
        return ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "Postgres gateway is busy; retry shortly",
        )
        .into_response();
    };
    let deadline = state.config.max_timeout + Duration::from_secs(5);
    match tokio::time::timeout(deadline, next.run(request)).await {
        Ok(response) => response,
        Err(_) => ApiError::new(StatusCode::REQUEST_TIMEOUT, "request timed out").into_response(),
    }
}

/// Validate a logical database name so URL-encoded and decoded path segments
/// are always identical (no `%`, `/`, spaces, or dot-segments).
pub fn is_valid_database_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_DATABASE_NAME_LEN
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

async fn list_databases(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<DatabasesResponse>, ApiError> {
    verify_auth(&headers, &state.config.auth_token)?;

    let raw = single_optional_header(&headers, DATABASES_HEADER)?;
    let mut databases: Vec<String> = raw
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect();
    databases.sort();
    databases.dedup();

    Ok(Json(DatabasesResponse { databases }))
}

async fn run_query(
    State(state): State<AppState>,
    Path(database): Path<String>,
    headers: HeaderMap,
    Json(req): Json<QueryRequest>,
) -> Result<Json<QueryResponse>, ApiError> {
    verify_auth(&headers, &state.config.auth_token)?;

    if !is_valid_database_name(&database) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid database name",
        ));
    }

    let dsn = single_required_header(&headers, DSN_HEADER, StatusCode::FORBIDDEN)?;
    let sql = req.sql.trim();
    if sql.is_empty() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "sql must not be empty",
        ));
    }

    let max_rows = req
        .max_rows
        .unwrap_or(state.config.default_max_rows)
        .clamp(1, state.config.max_rows.min(HARD_MAX_ROWS));
    let timeout = req
        .timeout_ms
        .map(|ms| Duration::from_millis(ms.clamp(MIN_TIMEOUT_MS, HARD_MAX_TIMEOUT_MS)))
        .unwrap_or(state.config.default_timeout)
        .min(state.config.max_timeout);

    let connect_options = PgConnectOptions::from_str(dsn).map_err(|_| {
        error!(database = %database, "invalid upstream Postgres DSN configuration");
        ApiError::new(
            StatusCode::BAD_GATEWAY,
            "invalid upstream Postgres DSN configuration",
        )
    })?;

    let result = tokio::time::timeout(
        timeout,
        execute_query(
            connect_options,
            sql,
            &req.params,
            max_rows,
            state.config.max_response_bytes,
            &database,
        ),
    )
    .await
    .map_err(|_| {
        ApiError::new(
            StatusCode::GATEWAY_TIMEOUT,
            format!("query timed out after {} ms", timeout.as_millis()),
        )
    })??;

    Ok(Json(result))
}

async fn execute_query(
    connect_options: PgConnectOptions,
    sql: &str,
    params: &[Value],
    max_rows: usize,
    max_response_bytes: usize,
    database: &str,
) -> Result<QueryResponse, ApiError> {
    let mut conn = PgConnection::connect_with(&connect_options)
        .await
        .map_err(|err| {
            warn!(database = %database, error = %sanitize_connect_error(&err), "upstream Postgres connection failed");
            ApiError::new(
                StatusCode::BAD_GATEWAY,
                "failed to connect to upstream Postgres database",
            )
        })?;

    let mut query = sqlx::query(sql);
    for param in params {
        query = bind_json_param(query, param);
    }

    let mut stream = query.fetch(&mut conn);
    let mut columns: Vec<ColumnMeta> = Vec::new();
    let mut keys: Vec<String> = Vec::new();
    let mut rows: Vec<Value> = Vec::new();
    let mut truncated = false;
    let mut approx_bytes: usize = 0;

    while let Some(row) = stream
        .try_next()
        .await
        .map_err(|err| map_query_error(database, &err))?
    {
        if columns.is_empty() {
            let (metas, row_keys) = extract_columns(&row);
            let cols_bytes = serde_json::to_vec(&metas).map(|b| b.len()).unwrap_or(0);
            if cols_bytes > max_response_bytes {
                return Err(ApiError::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "query column metadata exceeds maximum response size",
                ));
            }
            approx_bytes = approx_bytes.saturating_add(cols_bytes);
            columns = metas;
            keys = row_keys;
        }
        if rows.len() >= max_rows {
            truncated = true;
            break;
        }
        let remaining_bytes = max_response_bytes.saturating_sub(approx_bytes);
        let json_row = match row_to_json(&row, &keys, remaining_bytes) {
            Ok(row) => row,
            Err(CellTooLarge) => {
                if rows.is_empty() {
                    return Err(ApiError::new(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "query result row exceeds maximum response size",
                    ));
                }
                truncated = true;
                break;
            }
        };
        let row_bytes = serde_json::to_vec(&json_row).map(|b| b.len()).unwrap_or(0);
        if approx_bytes.saturating_add(row_bytes) > max_response_bytes {
            if rows.is_empty() {
                return Err(ApiError::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "query result row exceeds maximum response size",
                ));
            }
            truncated = true;
            break;
        }
        approx_bytes = approx_bytes.saturating_add(row_bytes);
        rows.push(json_row);
    }

    drop(stream);
    let _ = conn.close().await;

    let row_count = rows.len();
    Ok(QueryResponse {
        columns,
        rows,
        row_count,
        truncated,
    })
}

fn bind_json_param<'q>(
    query: sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments>,
    param: &'q Value,
) -> sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments> {
    match param {
        Value::Null => query.bind(None::<String>),
        Value::Bool(v) => query.bind(*v),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                query.bind(i)
            } else if let Some(f) = n.as_f64() {
                query.bind(f)
            } else {
                query.bind(n.to_string())
            }
        }
        Value::String(s) => query.bind(s.as_str()),
        Value::Array(_) | Value::Object(_) => query.bind(sqlx::types::Json(param)),
    }
}

fn verify_auth(headers: &HeaderMap, expected: &str) -> Result<(), ApiError> {
    let presented = single_required_header(headers, AUTH_HEADER, StatusCode::FORBIDDEN)?;
    if !bool::from(presented.as_bytes().ct_eq(expected.as_bytes())) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "invalid gateway authentication",
        ));
    }
    Ok(())
}

fn single_required_header<'a>(
    headers: &'a HeaderMap,
    name: &str,
    missing_status: StatusCode,
) -> Result<&'a str, ApiError> {
    let mut values = headers.get_all(name).iter();
    let Some(first) = values.next() else {
        return Err(ApiError::new(
            missing_status,
            format!("missing required header {name}"),
        ));
    };
    if values.next().is_some() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            format!("duplicate header {name}"),
        ));
    }
    let text = first
        .to_str()
        .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, format!("invalid header {name}")))?
        .trim();
    if text.is_empty() {
        return Err(ApiError::new(
            missing_status,
            format!("empty header {name}"),
        ));
    }
    Ok(text)
}

fn single_optional_header<'a>(
    headers: &'a HeaderMap,
    name: &str,
) -> Result<Option<&'a str>, ApiError> {
    let mut values = headers.get_all(name).iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            format!("duplicate header {name}"),
        ));
    }
    let text = first
        .to_str()
        .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, format!("invalid header {name}")))?
        .trim();
    Ok(Some(text))
}

fn map_query_error(database: &str, err: &sqlx::Error) -> ApiError {
    match err {
        sqlx::Error::Database(db_err) => {
            let code = db_err.code().unwrap_or_default();
            let status = if code == "42501" {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::BAD_REQUEST
            };
            let msg = if code.is_empty() {
                db_err.message().to_owned()
            } else {
                format!("[{code}] {}", db_err.message())
            };
            ApiError::new(status, msg)
        }
        _ => {
            warn!(database = %database, error = %sanitize_connect_error(err), "Postgres query execution error");
            ApiError::new(
                StatusCode::BAD_GATEWAY,
                "upstream Postgres query execution failed",
            )
        }
    }
}

/// Strip anything resembling a connection URL or password before logging.
fn sanitize_connect_error(err: &sqlx::Error) -> String {
    match err {
        sqlx::Error::Database(db_err) => format!(
            "database error ({}): {}",
            db_err.code().unwrap_or_default(),
            db_err.message()
        ),
        sqlx::Error::Io(io_err) => format!("io error: {}", io_err.kind()),
        sqlx::Error::Tls(_) => "tls error".to_owned(),
        sqlx::Error::Protocol(msg) => format!("protocol error: {msg}"),
        sqlx::Error::Configuration(_) => "configuration error".to_owned(),
        _ => "upstream postgres error".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use super::{
        AUTH_HEADER, Config, DATABASES_HEADER, DSN_HEADER, is_valid_database_name, router,
    };

    fn test_app() -> axum::Router {
        router(Config::with_auth_token("super-secret-token"))
    }

    #[tokio::test]
    async fn healthz_is_unauthenticated() {
        let resp = test_app()
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn list_databases_requires_auth_and_parses_header() {
        let resp = test_app()
            .oneshot(
                Request::builder()
                    .uri("/v1/databases")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        let resp = test_app()
            .oneshot(
                Request::builder()
                    .uri("/v1/databases")
                    .header(AUTH_HEADER, "wrong-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        let resp = test_app()
            .oneshot(
                Request::builder()
                    .uri("/v1/databases")
                    .header(AUTH_HEADER, "super-secret-token")
                    .header(DATABASES_HEADER, "prod, analytics, prod , ")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json, json!({ "databases": ["analytics", "prod"] }));
    }

    #[tokio::test]
    async fn query_rejects_missing_auth_missing_dsn_and_duplicate_dsn() {
        // Missing auth
        let resp = test_app()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/databases/analytics/query")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"sql":"SELECT 1"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Auth ok, missing DSN
        let resp = test_app()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/databases/analytics/query")
                    .header("content-type", "application/json")
                    .header(AUTH_HEADER, "super-secret-token")
                    .body(Body::from(r#"{"sql":"SELECT 1"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Duplicate DSN header rejected
        let resp = test_app()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/databases/analytics/query")
                    .header("content-type", "application/json")
                    .header(AUTH_HEADER, "super-secret-token")
                    .header(DSN_HEADER, "postgresql://a:b@host1/db")
                    .header(DSN_HEADER, "postgresql://c:d@host2/db")
                    .body(Body::from(r#"{"sql":"SELECT 1"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn query_rejects_empty_sql_and_invalid_dsn_without_leaking_dsn() {
        let resp = test_app()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/databases/analytics/query")
                    .header("content-type", "application/json")
                    .header(AUTH_HEADER, "super-secret-token")
                    .header(
                        DSN_HEADER,
                        "postgresql://user:s3cr3t@db.internal:5432/analytics",
                    )
                    .body(Body::from(r#"{"sql":"   "}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let resp = test_app()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/databases/analytics/query")
                    .header("content-type", "application/json")
                    .header(AUTH_HEADER, "super-secret-token")
                    .header(DSN_HEADER, "not-a-valid-dsn-with-s3cr3t-password")
                    .body(Body::from(r#"{"sql":"SELECT 1"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(!text.contains("s3cr3t"));
    }

    #[tokio::test]
    async fn database_name_validation_and_body_limit() {
        assert!(is_valid_database_name("analytics"));
        assert!(is_valid_database_name("prod_db-1.main"));
        assert!(!is_valid_database_name(""));
        assert!(!is_valid_database_name("."));
        assert!(!is_valid_database_name(".."));
        assert!(!is_valid_database_name("a b"));
        assert!(!is_valid_database_name("a/b"));
        assert!(!is_valid_database_name("a%2fb"));

        let resp = test_app()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/databases/bad%20name/query")
                    .header("content-type", "application/json")
                    .header(AUTH_HEADER, "super-secret-token")
                    .header(DSN_HEADER, "postgresql://u:p@h/db")
                    .body(Body::from(r#"{"sql":"SELECT 1"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // Oversized request body (> 256 KiB) rejected before handler runs.
        let huge = format!(r#"{{"sql":"SELECT '{}'"}}"#, "a".repeat(300 * 1024));
        let resp = test_app()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/databases/analytics/query")
                    .header("content-type", "application/json")
                    .header(AUTH_HEADER, "super-secret-token")
                    .header(DSN_HEADER, "postgresql://u:p@h/db")
                    .body(Body::from(huge))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }
}
