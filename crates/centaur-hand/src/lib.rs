//! `centaur-hand`: the daemon side of a Centaur hand.
//!
//! A hand is a single-use Linux box that serves nanocode's Codex workspace
//! tools over HTTP:
//!
//! - `POST /tools/{name}` on `CENTAUR_HAND_LISTEN` (`0.0.0.0:7070`),
//!   authenticated with `Authorization: Bearer <token>`;
//! - `GET /files?path=...` and `PUT /files?path=...` on the same listener,
//!   streaming files out of or into the workspace;
//! - `GET /healthz` on `CENTAUR_HAND_HEALTH_LISTEN` (`0.0.0.0:7071`), bound
//!   only once the tool listener is serving.
//!
//! Workspace process state (`exec_command` sessions polled by `write_stdin`)
//! lives in this daemon and persists across calls and turns.

use std::{
    collections::HashMap,
    future::Future,
    net::SocketAddr,
    path::{Component, Path, PathBuf},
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
    extract::{Path as AxumPath, Query, Request, State},
    http::{
        HeaderValue, StatusCode,
        header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE},
    },
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::StreamExt;
use nanocode::tools::{
    Tool, ToolContext, ToolDefinition, ToolInput, ToolOutput, WorkspaceTools,
    contract::{DEFAULT_TOOL_OUTPUT_TOKENS, ToolOutputBody, ToolOutputContent},
};
use serde::Deserialize;
use serde_json::{Map, Value, json, value::RawValue};
use subtle::ConstantTimeEq;
use tokio::{io::AsyncWriteExt, net::TcpListener, sync::oneshot, task::JoinHandle};
use tokio_util::io::ReaderStream;
use tracing::{info, warn};

/// Cap on a single `POST /tools/{name}` request body.
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Cap on a single `PUT /files` upload. Matches `centaur-codemode::files::MAX_FILE_BYTES`.
const MAX_FILE_BYTES: u64 = 100 * 1024 * 1024;
/// Streaming buffer size for `GET /files`.
const FILE_STREAM_CHUNK_BYTES: usize = 64 * 1024;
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

struct RegisteredTool {
    tool: Arc<dyn Tool>,
    freeform: bool,
}

struct AppState {
    token: String,
    workspace_given: PathBuf,
    workspace_root: PathBuf,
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
    let workspace_root = config
        .workspace
        .canonicalize()
        .with_context(|| format!("resolve workspace {}", config.workspace.display()))?;
    let workspace_given = if config.workspace.is_absolute() {
        config.workspace.clone()
    } else {
        workspace_root.clone()
    };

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

    let tools = register_tools(executor.tools());
    let state = Arc::new(AppState {
        token,
        workspace_given,
        workspace_root,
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
        .route("/tools/{name}", post(call_tool))
        .route("/files", get(get_file).put(put_file))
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
    let response = match AbortOnDrop(handle).await {
        Ok(Ok(output)) => answer(&output),
        Ok(Err(error)) => failure(error.to_string()),
        Err(error) => failure(format!("tool task failed: {error}")),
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

/// A tool's answer: its structured result when it has one (`exec_command`
/// and `write_stdin` report `output`, `exit_code`, and a running process's
/// `session_id`), else its text as `output`; plus `success` either way.
fn answer(output: &ToolOutput) -> Value {
    let mut body = match output.structured_result() {
        Value::Object(fields) if fields.contains_key("output") => fields,
        _ => Map::from_iter([(
            "output".to_owned(),
            Value::String(render_output(&output.output)),
        )]),
    };
    body.insert("success".to_owned(), Value::Bool(output.success));
    Value::Object(body)
}

fn failure(message: String) -> Value {
    json!({ "success": false, "output": message })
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

/// The workspace tools by name. A tool nanocode defines with a freeform
/// grammar (`apply_patch`) also accepts its input as a JSON string.
fn register_tools(workspace_tools: Vec<Arc<dyn Tool>>) -> HashMap<String, RegisteredTool> {
    workspace_tools
        .into_iter()
        .filter_map(|tool| {
            let (name, freeform) = match tool.definition() {
                ToolDefinition::Function { name, .. } => (name.to_string(), false),
                ToolDefinition::Custom { name, .. } => (name.to_string(), true),
                ToolDefinition::Namespace { .. }
                | ToolDefinition::ToolSearch { .. }
                | ToolDefinition::WebSearch { .. } => {
                    return None;
                }
            };
            Some((name, RegisteredTool { tool, freeform }))
        })
        .collect()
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

#[derive(Deserialize)]
struct FileQuery {
    path: String,
}

fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

/// Convert a relative or workspace-absolute path into a relative path with
/// only normal components (no `.`, `..`, or escapes outside the workspace).
fn workspace_relative(
    state: &AppState,
    raw: &str,
) -> std::result::Result<PathBuf, (StatusCode, String)> {
    let candidate = Path::new(raw);
    let relative = if candidate.is_absolute() {
        candidate
            .strip_prefix(&state.workspace_root)
            .or_else(|_| candidate.strip_prefix(&state.workspace_given))
            .map_err(|_| {
                (
                    StatusCode::BAD_REQUEST,
                    "path is outside the workspace".to_owned(),
                )
            })?
    } else {
        candidate
    };
    if relative.as_os_str().is_empty()
        || !relative
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "path must name a file inside the workspace, without `.` or `..` segments".to_owned(),
        ));
    }
    Ok(relative.to_owned())
}

async fn get_file(State(state): State<Arc<AppState>>, Query(query): Query<FileQuery>) -> Response {
    let relative = match workspace_relative(&state, &query.path) {
        Ok(path) => path,
        Err((status, message)) => return json_error(status, message),
    };
    let full = match tokio::fs::canonicalize(state.workspace_root.join(&relative)).await {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return json_error(StatusCode::NOT_FOUND, "file not found");
        }
        Err(error) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                format!("cannot resolve path: {error}"),
            );
        }
    };
    if !full.starts_with(&state.workspace_root) {
        return json_error(StatusCode::FORBIDDEN, "path resolves outside the workspace");
    }
    let file = match tokio::fs::File::open(&full).await {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return json_error(StatusCode::NOT_FOUND, "file not found");
        }
        Err(error) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to open file: {error}"),
            );
        }
    };
    let metadata = match file.metadata().await {
        Ok(metadata) => metadata,
        Err(error) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to stat file: {error}"),
            );
        }
    };
    if !metadata.is_file() {
        return json_error(StatusCode::BAD_REQUEST, "path is not a regular file");
    }

    let stream = ReaderStream::with_capacity(file, FILE_STREAM_CHUNK_BYTES);
    let mut response = Response::new(Body::from_stream(stream));
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    if let Ok(len) = HeaderValue::from_str(&metadata.len().to_string()) {
        headers.insert(CONTENT_LENGTH, len);
    }
    response
}

/// Create `relative` under `workspace_root` one component at a time, refusing
/// any component that resolves outside the workspace.
async fn ensure_workspace_dir(
    state: &AppState,
    relative: &Path,
) -> std::result::Result<PathBuf, (StatusCode, String)> {
    let mut current = state.workspace_root.clone();
    for component in relative.components() {
        let next = current.join(component);
        match tokio::fs::symlink_metadata(&next).await {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match tokio::fs::create_dir(&next).await {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => {
                        return Err((
                            StatusCode::INTERNAL_SERVER_ERROR,
                            format!("failed to create directory: {error}"),
                        ));
                    }
                }
            }
            Err(error) => {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("failed to inspect directory: {error}"),
                ));
            }
        }
        current = tokio::fs::canonicalize(&next).await.map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to resolve directory: {error}"),
            )
        })?;
        if !current.starts_with(&state.workspace_root) {
            return Err((
                StatusCode::FORBIDDEN,
                "path resolves outside the workspace".to_owned(),
            ));
        }
        let is_dir = tokio::fs::metadata(&current)
            .await
            .is_ok_and(|metadata| metadata.is_dir());
        if !is_dir {
            return Err((
                StatusCode::BAD_REQUEST,
                "path component is not a directory".to_owned(),
            ));
        }
    }
    Ok(current)
}

/// Removes an unfinished temporary file if the upload is aborted or fails.
struct TempFile {
    path: Option<PathBuf>,
}

impl TempFile {
    fn keep(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

async fn put_file(
    State(state): State<Arc<AppState>>,
    Query(query): Query<FileQuery>,
    body: Body,
) -> Response {
    let relative = match workspace_relative(&state, &query.path) {
        Ok(path) => path,
        Err((status, message)) => return json_error(status, message),
    };
    let parent =
        match ensure_workspace_dir(&state, relative.parent().unwrap_or(Path::new(""))).await {
            Ok(dir) => dir,
            Err((status, message)) => return json_error(status, message),
        };
    let Some(name) = relative.file_name() else {
        return json_error(StatusCode::BAD_REQUEST, "path has no file name");
    };
    let target = parent.join(name);
    if tokio::fs::metadata(&target)
        .await
        .is_ok_and(|metadata| metadata.is_dir())
    {
        return json_error(StatusCode::BAD_REQUEST, "path is a directory");
    }

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let temp_path = parent.join(format!(
        ".{}.{}-{}.part",
        name.to_string_lossy(),
        std::process::id(),
        NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = match tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)
        .await
    {
        Ok(file) => file,
        Err(error) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to create temporary file: {error}"),
            );
        }
    };
    let mut guard = TempFile {
        path: Some(temp_path.clone()),
    };

    let mut written: u64 = 0;
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let bytes = match chunk {
            Ok(bytes) => bytes,
            Err(error) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    format!("failed reading request body: {error}"),
                );
            }
        };
        written = written.saturating_add(bytes.len() as u64);
        if written > MAX_FILE_BYTES {
            return json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("file exceeds {MAX_FILE_BYTES} bytes"),
            );
        }
        if let Err(error) = file.write_all(&bytes).await {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed writing file: {error}"),
            );
        }
    }
    if let Err(error) = file.flush().await {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed flushing file: {error}"),
        );
    }
    if let Err(error) = file.sync_all().await {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed syncing file: {error}"),
        );
    }
    drop(file);
    if let Err(error) = tokio::fs::rename(&temp_path, &target).await {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed moving file into place: {error}"),
        );
    }
    guard.keep();

    Json(json!({
        "path": relative.to_string_lossy(),
        "bytes": written,
    }))
    .into_response()
}
