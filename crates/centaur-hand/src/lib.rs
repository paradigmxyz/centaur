//! `centaur-hand`: the daemon side of a Centaur hand.
//!
//! A hand is a single-use Linux box that serves nanocode's Codex workspace
//! tools over HTTP:
//!
//! - `GET /tools` and `POST /tools/{name}` on `CENTAUR_HAND_LISTEN`
//!   (`0.0.0.0:7070`), all authenticated with `Authorization: Bearer <token>`;
//! - `GET /healthz` on `CENTAUR_HAND_HEALTH_LISTEN` (`0.0.0.0:7071`), bound
//!   only once the tool listener is serving.
//!
//! Workspace process state (`exec_command` sessions polled by `write_stdin`)
//! lives in this daemon and persists across calls and turns.

use std::{
    collections::HashMap,
    future::Future,
    net::SocketAddr,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context as TaskContext, Poll},
};

use anyhow::{Context, Result, bail};
use axum::{
    Json, Router,
    body::Body,
    extract::{Path as AxumPath, Request, State},
    http::{StatusCode, header::AUTHORIZATION},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use nanocode::tools::{
    Tool, ToolContext, ToolDefinition, ToolInput, WorkspaceTools,
    contract::{DEFAULT_TOOL_OUTPUT_TOKENS, ToolOutputBody, ToolOutputContent},
};
use serde::Serialize;
use serde_json::{Value, json, value::RawValue};
use subtle::ConstantTimeEq;
use tokio::{net::TcpListener, sync::oneshot, task::JoinHandle};
use tracing::{info, warn};

/// Cap on a single `POST /tools/{name}` request body.
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Fixed session id passed to standalone workspace tools so every call sees
/// the same process sessions.
const HAND_SESSION_ID: &str = "centaur-hand";

/// Everything the daemon needs to serve one hand.
#[derive(Clone, Debug)]
pub struct Config {
    /// Tool HTTP server address, normally `0.0.0.0:7070`.
    pub listen: SocketAddr,
    /// Readiness probe address, normally `0.0.0.0:7071`.
    pub health_listen: SocketAddr,
    /// File holding the hand token. It is read once and never logged.
    pub token_file: PathBuf,
    /// Directory the workspace tools run in.
    pub workspace: PathBuf,
}

/// One tool advertised by `GET /tools`.
#[derive(Clone, Debug, Serialize)]
pub struct ToolDescriptor {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// Response body of `POST /tools/{name}`.
#[derive(Clone, Debug, Serialize)]
pub struct ToolResponse {
    pub success: bool,
    pub output: String,
}

struct RegisteredTool {
    tool: Arc<dyn Tool>,
    freeform: bool,
}

struct AppState {
    token: String,
    descriptors: Vec<ToolDescriptor>,
    tools: HashMap<String, RegisteredTool>,
    /// nanocode's workspace tools use `nanocode_platform` timers and tasks,
    /// which require a `nanocode_executor` runtime.
    nanocode: nanocode_executor::Runtime,
    calls: AtomicU64,
}

/// A running hand daemon.
///
/// Dropping this stops the HTTP and health listeners.
pub struct RunningHand {
    listen: SocketAddr,
    health: SocketAddr,
    tasks: Vec<JoinHandle<()>>,
    stopped: oneshot::Receiver<String>,
}

impl RunningHand {
    /// The bound tool HTTP server address.
    #[must_use]
    pub const fn listen(&self) -> SocketAddr {
        self.listen
    }

    /// The bound readiness probe address.
    #[must_use]
    pub const fn health(&self) -> SocketAddr {
        self.health
    }

    /// Wait until the HTTP server stops, and return why.
    pub async fn stopped(&mut self) -> String {
        (&mut self.stopped)
            .await
            .unwrap_or_else(|_| "the hand server exited".to_owned())
    }
}

impl Drop for RunningHand {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// Read the hand token, refusing a missing, empty, or unreadable file.
pub fn read_token(path: &Path) -> Result<String> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("read hand token from {}", path.display()))?;
    let token = raw.trim();
    if token.is_empty() {
        bail!("hand token file {} is empty", path.display());
    }
    Ok(token.to_owned())
}

/// Bind the listeners, start the hand daemon, and return once it is serving.
///
/// # Errors
///
/// Fails if the token is missing or empty, either socket cannot bind, the
/// workspace cannot be created, or the nanocode executor cannot start.
pub async fn start(config: Config) -> Result<RunningHand> {
    let token = read_token(&config.token_file)?;
    std::fs::create_dir_all(&config.workspace)
        .with_context(|| format!("create workspace {}", config.workspace.display()))?;

    choose_shell();
    let nanocode = nanocode_executor::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("build nanocode executor")?;

    // Inherit sensitive-named env vars from the pod spec (such as placeholder
    // tokens set via hands.extraEnv) so nanocode's sanitizer does not strip
    // them; non-sensitive pod env vars are inherited automatically.
    let env = nanocode::tools::ambient_sensitive_environment();
    let executor = WorkspaceTools::with_jobs(config.workspace.clone())
        .into_source()
        .create(env, None);

    let (descriptors, tools) = register_tools(executor.tools());
    let state = Arc::new(AppState {
        token,
        descriptors,
        tools,
        nanocode,
        calls: AtomicU64::new(0),
    });

    let listener = TcpListener::bind(config.listen)
        .await
        .with_context(|| format!("bind hand listener on {}", config.listen))?;
    let listen_addr = listener.local_addr()?;

    let (stopped_tx, stopped_rx) = oneshot::channel();
    let app = router(state);
    let server_task = tokio::spawn(async move {
        let reason = match axum::serve(listener, app).await {
            Ok(()) => "tool server stopped".to_owned(),
            Err(error) => format!("tool server failed: {error}"),
        };
        warn!(%reason, "hand server stopped");
        let _ = stopped_tx.send(reason);
    });

    // Last: the readiness probe answers only once the tool server is bound.
    let health_listener = TcpListener::bind(config.health_listen)
        .await
        .with_context(|| format!("bind health listener on {}", config.health_listen))?;
    let health_addr = health_listener.local_addr()?;
    let health_task = tokio::spawn(serve_health(health_listener));

    info!(
        listen = %listen_addr,
        health = %health_addr,
        workspace = %config.workspace.display(),
        "centaur-hand serving"
    );
    Ok(RunningHand {
        listen: listen_addr,
        health: health_addr,
        tasks: vec![health_task, server_task],
        stopped: stopped_rx,
    })
}

fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/tools", get(list_tools))
        .route("/tools/{name}", post(call_tool))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_auth))
        .with_state(state)
}

async fn require_auth(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    let presented = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(bearer);
    let authorized =
        presented.is_some_and(|token| bool::from(token.as_bytes().ct_eq(state.token.as_bytes())));
    if !authorized {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "unauthorized" })),
        )
            .into_response();
    }
    next.run(request).await
}

fn bearer(value: &str) -> Option<&str> {
    value
        .strip_prefix("Bearer ")
        .map(str::trim)
        .filter(|token| !token.is_empty())
}

async fn list_tools(State(state): State<Arc<AppState>>) -> Json<Vec<ToolDescriptor>> {
    Json(state.descriptors.clone())
}

async fn call_tool(
    State(state): State<Arc<AppState>>,
    AxumPath(name): AxumPath<String>,
    body: Body,
) -> Response {
    let Some(entry) = state.tools.get(&name) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("unknown tool `{name}`") })),
        )
            .into_response();
    };
    let bytes = match axum::body::to_bytes(body, MAX_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({
                    "error": format!("request body exceeds {MAX_BODY_BYTES} bytes")
                })),
            )
                .into_response();
        }
    };
    let input = match parse_tool_input(&bytes, entry.freeform) {
        Ok(input) => input,
        Err(message) => {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": message }))).into_response();
        }
    };

    let tool = Arc::clone(&entry.tool);
    let call_id = format!("hand-call-{}", state.calls.fetch_add(1, Ordering::Relaxed));
    // Run on nanocode's executor so workspace tools have their timers and
    // blocking pool. Dropping this future (for example when the HTTP client
    // disconnects) aborts the task, which drops the tool future on nanocode's
    // executor and terminates any foreground process started by this call
    // without touching other sessions.
    let handle = state.nanocode.spawn(async move {
        let context = ToolContext::new(
            "",
            HAND_SESSION_ID,
            &call_id,
            &[],
            DEFAULT_TOOL_OUTPUT_TOKENS,
        );
        tool.execute(input, context).await
    });
    let outcome = AbortOnDrop(handle).await;
    let response = match outcome {
        Ok(Ok(output)) => ToolResponse {
            success: output.success,
            output: render_output(&output.output),
        },
        Ok(Err(error)) => ToolResponse {
            success: false,
            output: error.to_string(),
        },
        Err(error) => ToolResponse {
            success: false,
            output: format!("tool task failed: {error}"),
        },
    };
    Json(response).into_response()
}

fn parse_tool_input(bytes: &[u8], freeform: bool) -> Result<ToolInput, String> {
    let text = std::str::from_utf8(bytes).map_err(|error| format!("invalid UTF-8: {error}"))?;
    let raw: Box<RawValue> =
        serde_json::from_str(text).map_err(|error| format!("invalid JSON: {error}"))?;
    if freeform && raw.get().starts_with('"') {
        let s: String =
            serde_json::from_str(raw.get()).map_err(|error| format!("invalid JSON: {error}"))?;
        return Ok(ToolInput::Freeform(s));
    }
    Ok(ToolInput::Function(raw))
}

fn render_output(body: &ToolOutputBody) -> String {
    match body {
        ToolOutputBody::Text(text) => text.clone(),
        ToolOutputBody::Content(items) => items
            .iter()
            .map(|item| match item {
                ToolOutputContent::InputText { text } => text.as_str(),
                ToolOutputContent::InputImage { .. } | ToolOutputContent::InputImageFile { .. } => {
                    "[image output omitted]"
                }
                ToolOutputContent::InputAudio { .. } => "[audio output omitted]",
                ToolOutputContent::InputFile { .. } => "[file output omitted]",
                ToolOutputContent::EncryptedContent { .. } => "[encrypted output omitted]",
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

fn register_tools(
    workspace_tools: Vec<Arc<dyn Tool>>,
) -> (Vec<ToolDescriptor>, HashMap<String, RegisteredTool>) {
    let mut descriptors = Vec::new();
    let mut tools = HashMap::new();
    for tool in workspace_tools {
        let Some((descriptor, freeform)) = describe_tool(&tool.definition()) else {
            continue;
        };
        tools.insert(descriptor.name.clone(), RegisteredTool { tool, freeform });
        descriptors.push(descriptor);
    }
    descriptors.sort_by(|a, b| a.name.cmp(&b.name));
    (descriptors, tools)
}

fn describe_tool(definition: &ToolDefinition) -> Option<(ToolDescriptor, bool)> {
    match definition {
        ToolDefinition::Function {
            name,
            description,
            parameters,
            ..
        } => {
            let input_schema = serde_json::to_value(parameters).unwrap_or_else(|_| json!({}));
            Some((
                ToolDescriptor {
                    name: name.to_string(),
                    description: description.to_string(),
                    input_schema,
                },
                false,
            ))
        }
        ToolDefinition::Custom {
            name, description, ..
        } => {
            let input_schema = json!({
                "type": "object",
                "properties": {
                    "input": {
                        "type": "string",
                        "description": "Freeform input for this tool."
                    }
                },
                "required": ["input"],
                "additionalProperties": false
            });
            Some((
                ToolDescriptor {
                    name: name.to_string(),
                    description: description.to_string(),
                    input_schema,
                },
                true,
            ))
        }
        ToolDefinition::Namespace { .. } | ToolDefinition::ToolSearch { .. } => None,
    }
}

/// Aborts the spawned nanocode task when the HTTP handler future is dropped.
struct AbortOnDrop<T>(nanocode_executor::JoinHandle<T>);

impl<T> Future for AbortOnDrop<T> {
    type Output = Result<T, nanocode_executor::JoinError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0).poll(cx)
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// nanocode's workspace process tools refuse to run until the process selects
/// the shell they spawn. A hand image ships bash, so select it directly: the
/// `psh` shell is the nanocode CLI's own binary and has no place in this daemon.
fn choose_shell() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let program = if Path::new("/bin/bash").is_file() {
            PathBuf::from("/bin/bash")
        } else {
            PathBuf::from("/bin/sh")
        };
        let shell = nanocode_home::shell::Shell::psh(program, Vec::new());
        if let Err(chosen) = nanocode_home::shell::choose(shell) {
            info!(shell = %chosen.path().display(), "hand shell already selected");
        }
    });
}

async fn serve_health(listener: TcpListener) {
    let app = Router::new().route("/healthz", get(|| async { "ok" }));
    if let Err(error) = axum::serve(listener, app).await {
        warn!(%error, "health server stopped");
    }
}
