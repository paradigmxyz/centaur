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
    ffi::{CStr, CString},
    future::Future,
    io::Read,
    net::SocketAddr,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
    path::{Component, Path, PathBuf},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context as TaskContext, Poll},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use axum::{
    Json, Router,
    body::Body,
    extract::{Path as AxumPath, Query, Request, State},
    http::{
        HeaderMap, HeaderValue, StatusCode,
        header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE},
    },
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::{Stream, StreamExt};
use nanocode::tools::{
    Tool, ToolContext, ToolDefinition, ToolInput, ToolOutput, WorkspaceTools,
    contract::{DEFAULT_TOOL_OUTPUT_TOKENS, ToolOutputBody, ToolOutputContent},
};
use serde::Deserialize;
use serde_json::{Map, Value, json, value::RawValue};
use subtle::ConstantTimeEq;
use tokio::{
    io::AsyncWriteExt,
    net::TcpListener,
    sync::{OwnedSemaphorePermit, Semaphore, oneshot},
    task::JoinHandle,
    time::Instant,
};
use tokio_util::io::ReaderStream;
use tracing::{info, warn};

/// Cap on a single `POST /tools/{name}` request body.
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Cap on a single `GET /files` or `PUT /files` transfer. Matches
/// `centaur-codemode::files::MAX_FILE_BYTES`.
const MAX_FILE_BYTES: u64 = 100 * 1024 * 1024;
/// Streaming buffer size for `GET /files`.
const FILE_STREAM_CHUNK_BYTES: usize = 64 * 1024;
/// Concurrent `/files` transfers allowed per hand daemon.
const MAX_CONCURRENT_FILE_TRANSFERS: usize = 16;
/// Overall deadline for one `/files` transfer.
const FILE_TRANSFER_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Idle timeout between incoming chunks on `PUT /files`.
const FILE_CHUNK_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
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
    /// Pinned directory descriptor for `workspace_root`; every `/files`
    /// operation traverses from this FD with `O_NOFOLLOW`.
    workspace_fd: OwnedFd,
    file_transfers: Arc<Semaphore>,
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
    let workspace_fd = open_workspace_root(&workspace_root)?;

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
        workspace_fd,
        file_transfers: Arc::new(Semaphore::new(MAX_CONCURRENT_FILE_TRANSFERS)),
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

fn cstring_component(os: &std::ffi::OsStr) -> std::result::Result<CString, (StatusCode, String)> {
    CString::new(os.as_bytes()).map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            "path contains an interior NUL byte".to_owned(),
        )
    })
}

fn open_workspace_root(path: &Path) -> Result<OwnedFd> {
    let cpath = CString::new(path.as_os_str().as_bytes())
        .with_context(|| format!("workspace path contains NUL: {}", path.display()))?;
    // SAFETY: `cpath` is a valid NUL-terminated path; `O_DIRECTORY | O_CLOEXEC`
    // opens the canonical workspace root directory without creating a file.
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("open workspace root {}", path.display()));
    }
    // SAFETY: `fd` is a newly opened descriptor owned by us.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn dup_fd(fd: BorrowedFd<'_>) -> std::io::Result<OwnedFd> {
    // SAFETY: `fd` is a valid open file descriptor.
    let dup = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if dup < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `dup` is a newly duplicated descriptor owned by us.
    Ok(unsafe { OwnedFd::from_raw_fd(dup) })
}

fn map_open_error(error: std::io::Error, context: &str) -> (StatusCode, String) {
    match error.raw_os_error() {
        Some(libc::ENOENT) => (StatusCode::NOT_FOUND, "file not found".to_owned()),
        Some(libc::ELOOP) => (
            StatusCode::FORBIDDEN,
            "path traverses a symbolic link".to_owned(),
        ),
        Some(libc::ENOTDIR) => (
            StatusCode::BAD_REQUEST,
            "path component is not a directory".to_owned(),
        ),
        Some(libc::EISDIR) => (StatusCode::BAD_REQUEST, "path is a directory".to_owned()),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("{context}: {error}"),
        ),
    }
}

/// Convert a relative or workspace-absolute path into its validated normal
/// components (no `.`, `..`, or escapes outside the workspace).
fn workspace_relative(
    state: &AppState,
    raw: &str,
) -> std::result::Result<(PathBuf, Vec<CString>, CString), (StatusCode, String)> {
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
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => parts.push(cstring_component(part)?),
            _ => {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "path must name a file inside the workspace, without `.` or `..` segments"
                        .to_owned(),
                ));
            }
        }
    }
    let Some(file_name) = parts.pop() else {
        return Err((
            StatusCode::BAD_REQUEST,
            "path must name a file inside the workspace, without `.` or `..` segments".to_owned(),
        ));
    };
    Ok((relative.to_owned(), parts, file_name))
}

/// Traverse `parents` from `workspace_fd` using `openat(..., O_DIRECTORY | O_NOFOLLOW)`.
/// When `create` is true, missing directories are created with `mkdirat` before
/// opening them with `O_NOFOLLOW`.
fn walk_parent_dir(
    workspace_fd: BorrowedFd<'_>,
    parents: &[CString],
    create: bool,
) -> std::result::Result<OwnedFd, (StatusCode, String)> {
    let mut current = dup_fd(workspace_fd).map_err(|error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to duplicate workspace descriptor: {error}"),
        )
    })?;
    for part in parents {
        if create {
            // SAFETY: `current` is an open directory FD and `part` is NUL-terminated.
            let rc = unsafe { libc::mkdirat(current.as_raw_fd(), part.as_ptr(), 0o755) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EEXIST) {
                    return Err(map_open_error(err, "failed to create directory"));
                }
            }
        }
        // SAFETY: `current` is an open directory FD and `part` is NUL-terminated.
        // `O_DIRECTORY | O_NOFOLLOW` atomically refuses symlinks and non-dirs.
        let next = unsafe {
            libc::openat(
                current.as_raw_fd(),
                part.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next < 0 {
            let err = std::io::Error::last_os_error();
            // On Linux, `openat` with `O_DIRECTORY | O_NOFOLLOW` on a symlink
            // may return `ELOOP` or `ENOTDIR`; disambiguate via `fstatat`.
            if err.raw_os_error() == Some(libc::ENOTDIR) && is_symlink_at(&current, part) {
                return Err((
                    StatusCode::FORBIDDEN,
                    "path traverses a symbolic link".to_owned(),
                ));
            }
            return Err(map_open_error(err, "failed to open directory"));
        }
        // SAFETY: `next` is a newly opened directory descriptor owned by us.
        current = unsafe { OwnedFd::from_raw_fd(next) };
    }
    Ok(current)
}

fn is_symlink_at(dir: &OwnedFd, name: &CStr) -> bool {
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `dir` is an open directory FD, `name` is NUL-terminated, `stat` is valid.
    let rc = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            &mut stat,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    rc == 0 && (stat.st_mode & libc::S_IFMT) == libc::S_IFLNK
}

fn is_dir_at(dir: &OwnedFd, name: &CStr) -> bool {
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `dir` is an open directory FD, `name` is NUL-terminated, `stat` is valid.
    let rc = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            &mut stat,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    rc == 0 && (stat.st_mode & libc::S_IFMT) == libc::S_IFDIR
}

/// Open a regular file for reading relative to `parent_fd` without following
/// symlinks and without blocking on FIFOs.
fn open_regular_file_at(
    parent_fd: &OwnedFd,
    name: &CStr,
) -> std::result::Result<(std::fs::File, u64), (StatusCode, String)> {
    // SAFETY: `parent_fd` is an open directory FD and `name` is NUL-terminated.
    // `O_NONBLOCK` prevents blocking if `name` is a FIFO; `O_NOFOLLOW` refuses symlinks.
    let fd = unsafe {
        libc::openat(
            parent_fd.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(map_open_error(
            std::io::Error::last_os_error(),
            "failed to open file",
        ));
    }
    // SAFETY: `fd` is a newly opened descriptor owned by us.
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    let metadata = file.metadata().map_err(|error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to stat file: {error}"),
        )
    })?;
    if !metadata.is_file() {
        return Err((
            StatusCode::BAD_REQUEST,
            "path is not a regular file".to_owned(),
        ));
    }
    let len = metadata.len();
    if len > MAX_FILE_BYTES {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("file exceeds {MAX_FILE_BYTES} bytes"),
        ));
    }
    // Clear `O_NONBLOCK` now that we have verified it is a regular file.
    // SAFETY: `file` is a valid open descriptor.
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    if flags >= 0 {
        let _ = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK) };
    }
    Ok((file, len))
}

fn random_temp_name() -> std::result::Result<CString, (StatusCode, String)> {
    let mut bytes = [0u8; 16];
    let mut urandom = std::fs::File::open("/dev/urandom").map_err(|error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to read randomness: {error}"),
        )
    })?;
    urandom.read_exact(&mut bytes).map_err(|error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to read randomness: {error}"),
        )
    })?;
    let mut name = String::with_capacity(42);
    name.push_str(".tmp-");
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(&mut name, "{byte:02x}");
    }
    name.push_str(".part");
    CString::new(name).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed to build temporary file name".to_owned(),
        )
    })
}

fn create_temp_file_at(
    parent_fd: &OwnedFd,
    temp_name: &CStr,
) -> std::result::Result<std::fs::File, (StatusCode, String)> {
    // SAFETY: `parent_fd` is an open directory FD and `temp_name` is NUL-terminated.
    let fd = unsafe {
        libc::openat(
            parent_fd.as_raw_fd(),
            temp_name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "failed to create temporary file: {}",
                std::io::Error::last_os_error()
            ),
        ));
    }
    // SAFETY: `fd` is a newly opened descriptor owned by us.
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

/// Streams a `ReaderStream` while holding the transfer concurrency permit and
/// enforcing an overall transfer deadline.
struct BoundedFileStream {
    inner: ReaderStream<tokio::fs::File>,
    deadline: Instant,
    _permit: OwnedSemaphorePermit,
}

impl Stream for BoundedFileStream {
    type Item = std::io::Result<axum::body::Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        if Instant::now() >= self.deadline {
            return Poll::Ready(Some(Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "file transfer timed out",
            ))));
        }
        Pin::new(&mut self.inner).poll_next(cx)
    }
}

async fn get_file(State(state): State<Arc<AppState>>, Query(query): Query<FileQuery>) -> Response {
    let Ok(permit) = state.file_transfers.clone().try_acquire_owned() else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "too many concurrent file transfers",
        );
    };
    let (_, parents, file_name) = match workspace_relative(&state, &query.path) {
        Ok(parsed) => parsed,
        Err((status, message)) => return json_error(status, message),
    };
    let state_for_open = Arc::clone(&state);
    let opened = tokio::task::spawn_blocking(move || {
        let parent_fd = walk_parent_dir(state_for_open.workspace_fd.as_fd(), &parents, false)?;
        open_regular_file_at(&parent_fd, &file_name)
    })
    .await;
    let (file, len) = match opened {
        Ok(Ok(result)) => result,
        Ok(Err((status, message))) => return json_error(status, message),
        Err(error) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("file open task failed: {error}"),
            );
        }
    };

    let stream = BoundedFileStream {
        inner: ReaderStream::with_capacity(
            tokio::fs::File::from_std(file),
            FILE_STREAM_CHUNK_BYTES,
        ),
        deadline: Instant::now() + FILE_TRANSFER_TIMEOUT,
        _permit: permit,
    };
    let mut response = Response::new(Body::from_stream(stream));
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    if let Ok(len_header) = HeaderValue::from_str(&len.to_string()) {
        headers.insert(CONTENT_LENGTH, len_header);
    }
    response
}

/// Removes an unfinished temporary file anchored to the verified parent
/// directory descriptor if the upload is aborted or fails.
struct TempFileGuard {
    parent_fd: Arc<OwnedFd>,
    name: Option<CString>,
}

impl TempFileGuard {
    fn keep(&mut self) {
        self.name = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(name) = self.name.take() {
            // SAFETY: `parent_fd` is an open directory FD and `name` is NUL-terminated.
            let _ = unsafe { libc::unlinkat(self.parent_fd.as_raw_fd(), name.as_ptr(), 0) };
        }
    }
}

async fn put_file(
    State(state): State<Arc<AppState>>,
    Query(query): Query<FileQuery>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Some(len) = headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        && len > MAX_FILE_BYTES
    {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("file exceeds {MAX_FILE_BYTES} bytes"),
        );
    }
    let Ok(_permit) = state.file_transfers.clone().try_acquire_owned() else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "too many concurrent file transfers",
        );
    };
    let (relative, parents, target_name) = match workspace_relative(&state, &query.path) {
        Ok(parsed) => parsed,
        Err((status, message)) => return json_error(status, message),
    };

    let state_for_open = Arc::clone(&state);
    let target_check = target_name.clone();
    let prepared = tokio::task::spawn_blocking(move || {
        let parent_fd = walk_parent_dir(state_for_open.workspace_fd.as_fd(), &parents, true)?;
        if is_dir_at(&parent_fd, &target_check) {
            return Err((StatusCode::BAD_REQUEST, "path is a directory".to_owned()));
        }
        let temp_name = random_temp_name()?;
        let file = create_temp_file_at(&parent_fd, &temp_name)?;
        Ok((Arc::new(parent_fd), temp_name, file))
    })
    .await;
    let (parent_fd, temp_name, std_file) = match prepared {
        Ok(Ok(result)) => result,
        Ok(Err((status, message))) => return json_error(status, message),
        Err(error) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("file create task failed: {error}"),
            );
        }
    };

    let mut file = tokio::fs::File::from_std(std_file);
    let mut guard = TempFileGuard {
        parent_fd: Arc::clone(&parent_fd),
        name: Some(temp_name.clone()),
    };

    let overall_deadline = Instant::now() + FILE_TRANSFER_TIMEOUT;
    let mut written: u64 = 0;
    let mut stream = body.into_data_stream();
    loop {
        let chunk_deadline = (Instant::now() + FILE_CHUNK_IDLE_TIMEOUT).min(overall_deadline);
        let next = match tokio::time::timeout_at(chunk_deadline, stream.next()).await {
            Ok(item) => item,
            Err(_) => {
                return json_error(StatusCode::REQUEST_TIMEOUT, "file upload timed out");
            }
        };
        let Some(chunk) = next else {
            break;
        };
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

    let rename_parent = Arc::clone(&parent_fd);
    let rename_result = tokio::task::spawn_blocking(move || {
        // SAFETY: `rename_parent` is the verified open directory FD; both names
        // are NUL-terminated single path components with no `/`.
        let rc = unsafe {
            libc::renameat(
                rename_parent.as_raw_fd(),
                temp_name.as_ptr(),
                rename_parent.as_raw_fd(),
                target_name.as_ptr(),
            )
        };
        if rc < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    })
    .await;
    match rename_result {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed moving file into place: {error}"),
            );
        }
        Err(error) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("file rename task failed: {error}"),
            );
        }
    }
    guard.keep();

    Json(json!({
        "path": relative.to_string_lossy(),
        "bytes": written,
    }))
    .into_response()
}
