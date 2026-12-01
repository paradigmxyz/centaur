//! Stateless HTTP service rendering declarative Vega-Lite specifications to PNG or SVG.

mod render;
mod spec;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use clap::Parser;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use crate::render::{RenderError, RendererPool};
use crate::spec::OutputFormat;

const MAX_REQUEST_BODY_BYTES: usize = 3 * 1024 * 1024;
const DEFAULT_SCALE: f32 = 2.0;

#[derive(Debug, Parser)]
#[command(name = "centaur-chart-renderer")]
struct Args {
    #[arg(long, env = "BIND_ADDR", default_value = "0.0.0.0:8080")]
    bind: SocketAddr,

    #[arg(long, env = "CHART_RENDERER_MAX_CONCURRENCY", default_value_t = 4)]
    max_concurrency: usize,

    #[arg(long, env = "CHART_RENDERER_TIMEOUT_SECONDS", default_value_t = 30)]
    timeout_seconds: u64,
}

#[derive(Clone)]
struct AppState {
    pool: Arc<RendererPool>,
}

#[derive(Debug, Deserialize)]
struct RenderRequest {
    spec: Value,
    #[serde(default)]
    format: OutputFormat,
    #[serde(default = "default_scale")]
    scale: f32,
}

fn default_scale() -> f32 {
    DEFAULT_SCALE
}

fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route(
            "/render",
            post(render_chart).layer(DefaultBodyLimit::max(MAX_REQUEST_BODY_BYTES)),
        )
        .with_state(state)
}

async fn healthz() -> Json<Value> {
    Json(json!({ "ok": true }))
}

async fn render_chart(State(state): State<AppState>, Json(req): Json<RenderRequest>) -> Response {
    let started = Instant::now();
    let format = req.format;
    let scale = req.scale;

    match state.pool.render(req.spec, format, scale).await {
        Ok(bytes) => {
            let duration_ms = started.elapsed().as_millis() as u64;
            info!(
                format = format.as_str(),
                scale,
                bytes = bytes.len(),
                duration_ms,
                status = 200,
                "chart rendered"
            );
            (
                StatusCode::OK,
                [(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static(format.content_type()),
                )],
                bytes,
            )
                .into_response()
        }
        Err(err) => {
            let duration_ms = started.elapsed().as_millis() as u64;
            let (status, message) = match err {
                RenderError::InvalidSpec(msg) | RenderError::CompileFailed(msg) => {
                    (StatusCode::BAD_REQUEST, msg)
                }
                RenderError::Timeout => (
                    StatusCode::GATEWAY_TIMEOUT,
                    "chart render timed out".to_owned(),
                ),
                RenderError::Internal(msg) => (StatusCode::INTERNAL_SERVER_ERROR, msg),
            };
            warn!(
                format = format.as_str(),
                scale,
                duration_ms,
                status = status.as_u16(),
                error = %message,
                "chart render failed"
            );
            (status, Json(json!({ "error": message }))).into_response()
        }
    }
}

async fn shutdown() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,swc_ecma_codegen=off")),
        )
        .init();

    let args = Args::parse();
    let max_concurrency = args.max_concurrency.max(1);
    let timeout = Duration::from_secs(args.timeout_seconds.max(1));

    let state = AppState {
        pool: Arc::new(RendererPool::new(max_concurrency, timeout)),
    };
    let app = router(state);
    let listener = tokio::net::TcpListener::bind(args.bind).await?;
    info!(
        bind = %args.bind,
        max_concurrency,
        timeout_seconds = timeout.as_secs(),
        "chart renderer listening"
    );
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown())
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use tower::ServiceExt;

    fn test_app() -> Router {
        router(AppState {
            pool: Arc::new(RendererPool::new(2, Duration::from_secs(30))),
        })
    }

    fn bar_spec() -> Value {
        json!({
            "data": {"values": [{"label": "A", "value": 3}, {"label": "B", "value": 5}]},
            "mark": "bar",
            "encoding": {
                "x": {"field": "label", "type": "nominal"},
                "y": {"field": "value", "type": "quantitative"}
            }
        })
    }

    async fn post_render(app: Router, payload: Value) -> (StatusCode, Option<String>, Vec<u8>) {
        let req = Request::builder()
            .method("POST")
            .uri("/render")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(&payload).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status();
        let content_type = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);
        let body = to_bytes(resp.into_body(), 10 * 1024 * 1024)
            .await
            .unwrap()
            .to_vec();
        (status, content_type, body)
    }

    #[tokio::test]
    async fn healthz_returns_ok() {
        let req = Request::builder()
            .uri("/healthz")
            .body(Body::empty())
            .unwrap();
        let resp = test_app().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn renders_inline_spec_to_png_with_default_size() {
        let (status, content_type, body) = post_render(
            test_app(),
            json!({ "spec": bar_spec(), "format": "png", "scale": 1.0 }),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(content_type.as_deref(), Some("image/png"));
        assert!(body.starts_with(b"\x89PNG"));
        let width = u32::from_be_bytes(body[16..20].try_into().unwrap());
        let height = u32::from_be_bytes(body[20..24].try_into().unwrap());
        assert_eq!((width, height), (800, 450));
    }

    #[tokio::test]
    async fn renders_inline_spec_to_svg_with_default_style() {
        let (status, content_type, body) =
            post_render(test_app(), json!({ "spec": bar_spec(), "format": "svg" })).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            content_type.as_deref(),
            Some("image/svg+xml; charset=utf-8")
        );
        let svg = String::from_utf8(body).unwrap();
        assert!(svg[..500.min(svg.len())].contains("<svg"));
        assert!(svg.contains("#F8F9FA"));
        assert!(svg.contains("#0072B2"));
        assert!(svg.contains("Inter"));
    }

    #[tokio::test]
    async fn rejects_external_data_url() {
        let (status, _, body) = post_render(
            test_app(),
            json!({
                "spec": {
                    "data": {"url": "https://example.com/data.csv"},
                    "mark": "bar",
                    "encoding": {"x": {"field": "category", "type": "nominal"}}
                }
            }),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        let text = String::from_utf8(body).unwrap();
        assert!(text.contains("External data URLs are not allowed"));
    }

    #[tokio::test]
    async fn rejects_invalid_vega_lite_spec() {
        let (status, _, _) = post_render(
            test_app(),
            json!({ "spec": { "mark": { "type": "not-a-mark" } } }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
}
