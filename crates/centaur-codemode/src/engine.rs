//! Runs cells and connector calls.
//!
//! Security invariants (see the README):
//!
//! 1. Rust is the only trust boundary. The call record, policy checks and
//!    limits live here; nothing a JS realm reports is trusted.
//! 2. Every host function a realm receives is safe for code in that realm to
//!    call with any arguments. Cells get `invoke`, `log`, `sleep` and UTF-8
//!    helpers; they get no `fetch` and no module loader. Connector realms can
//!    import only the catalog's shared `_lib` modules.
//! 3. Cells and connectors never share a realm. Every tool call runs in a
//!    fresh QuickJS runtime; arguments and results cross as JSON text.
//! 4. A connector's `fetch` and `websocket` are bound to its call, so every
//!    upstream request and socket is recorded against the call that made it,
//!    at the point of I/O, and every socket closes when its call ends. So are
//!    its file operations, when the runner has the files capability; cells
//!    never get file access or sockets.
//! 5. `invoke` checks the tool against the cell's allowlist.
//! 6. Time, memory, call count and call concurrency are bounded per cell,
//!    including the work connectors do.

use std::{
    collections::{BTreeMap, VecDeque},
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex, OnceLock, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context as TaskContext, Poll},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use centaur_codemode_protocol::wire::HandTarget;
use eyre::{Result, WrapErr};
use rquickjs::{
    ArrayBuffer, AsyncContext, AsyncRuntime, CatchResultExt, CaughtError, Ctx, Exception, Function,
    IntoJs, Module, Object, Promise, TypedArray, Value,
    prelude::{Async, Opt},
};
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use tokio::io::AsyncReadExt;
use tokio::sync::Semaphore;

use crate::{
    catalog::{Catalog, Policy, lib_name},
    files::{FileInfo, Files, MAX_FILE_BYTES},
    telemetry::{self, CallTrace, CellTrace, RequestTrace, TraceParent},
    websocket::{self, Sockets},
};

const COMMON_PRELUDE: &str = include_str!("js/common.js");
const CELL_PRELUDE: &str = include_str!("js/cell.js");
const CONNECTOR_PRELUDE: &str = include_str!("js/connector.js");

/// Hard-coded limits for a cell and each tool call inside it.
pub const CELL_TIMEOUT: Duration = Duration::from_secs(10 * 60);
pub const TOOL_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// The longest a connector may let one request run (`timeout_ms`), for large
/// downloads and uploads. A request that needs longer than its call or cell
/// has left pushes both deadlines back.
pub const MAX_REQUEST_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Time after a long request for the connector to finish its call.
const REQUEST_GRACE: Duration = Duration::from_secs(10);
/// Heap per realm: the cell, and each connector call while it runs.
pub const MEMORY_LIMIT: usize = 64 * 1024 * 1024;
pub const STACK_LIMIT: usize = 1024 * 1024;
pub const MAX_CALLS_PER_CELL: usize = 1000;
pub const MAX_CONCURRENT_CALLS: usize = 8;
pub const MAX_RESULT_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_FETCH_BYTES: usize = 10 * 1024 * 1024;
const MAX_LOG_LINES: usize = 1000;
const MAX_LOG_LINE_BYTES: usize = 16 * 1024;
/// All log lines of one cell together.
const MAX_LOG_BYTES: usize = 1024 * 1024;
/// A cell's error message or stack. Thrown values bypass the result limit, so
/// without this a cell could return an arbitrarily large error.
const MAX_ERROR_BYTES: usize = 64 * 1024;
/// One call record's error.
const MAX_CALL_ERROR_BYTES: usize = 4 * 1024;

/// Set in Code Mode sandboxes: Console's base URL, behind the principal's
/// iron-proxy, which injects the sandbox token Console authenticates.
const CONSOLE_URL_ENV: &str = "CENTAUR_CONSOLE_URL";
const PERMISSIONS_PATH: &str = "/api/v1/sandbox/permissions";
const CONTEXT_VERSION: u64 = 1;
/// Refresh a successful Console context this long after the last success.
const CONTEXT_TTL: Duration = Duration::from_secs(60);
/// After a failed refresh, keep the last good context and try again later.
const CONTEXT_RETRY: Duration = Duration::from_secs(5);
/// One attempt. The background loop schedules retries.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
const CONTEXT_LOADING: &str = "Console permissions are still loading";

#[derive(Clone, Deserialize)]
pub struct ExecRequest {
    pub code: String,
    /// Connectors the cell may use; `None` means every loaded connector.
    /// Credentials are not this runtime's concern: iron-proxy injects them.
    /// The CLI uses this; api-rs sends `policy` instead.
    #[serde(default)]
    pub tools: Option<Vec<String>>,
    /// The principal's tool filter, which wins over `tools` when present.
    #[serde(default)]
    pub policy: Option<Policy>,
    /// The trace the cell's spans join. The CLI reads it from the turn trace
    /// file and `serve` from the `traceparent` header, never from the body.
    #[serde(skip)]
    pub trace: Option<TraceParent>,
    /// Clients for this cell's connector requests, in place of the engine's
    /// (the executor's per-turn clients through the tenancy iron-proxy).
    #[serde(skip)]
    pub egress: Option<Egress>,
    /// The calling context for this cell (JSON text), in place of the
    /// engine's context file or Console snapshot.
    #[serde(skip)]
    pub context: Option<String>,
    /// Optional leased hand exposed as `tools.hand.*` inside this cell.
    /// Set only by the authenticated executor, never from an unauthenticated body.
    #[serde(skip)]
    pub hand: Option<HandTarget>,
    /// Verified turn token forwarded to the hand via `x-centaur-egress-token`
    /// so its loopback proxy can authenticate to the shared multi-tenant
    /// `iron-proxy`. Set only by the authenticated executor.
    #[serde(skip)]
    pub hand_egress_token: Option<Arc<str>>,
    /// Per-cell files root, in place of the engine's `--files-dir` (used by
    /// `serve-executor` to give each cell an isolated ephemeral scratch dir).
    #[serde(skip)]
    pub files: Option<Files>,
    /// Optional point-in-time cutoff (RFC 3339 UTC timestamp), exposed to
    /// connectors as `ctx.asOf`. When set, only connectors declaring
    /// `as_of = true` in their manifest are visible or callable.
    #[serde(skip)]
    pub as_of: Option<String>,
}

impl std::fmt::Debug for ExecRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExecRequest")
            .field("code", &self.code)
            .field("tools", &self.tools)
            .field("policy", &self.policy)
            .field("trace", &self.trace)
            .field("egress", &self.egress)
            .field("context", &self.context)
            .field("hand", &self.hand)
            .field(
                "hand_egress_token",
                &self.hand_egress_token.as_ref().map(|_| "[redacted]"),
            )
            .field("files", &self.files)
            .field("as_of", &self.as_of)
            .finish()
    }
}

/// The HTTP clients a cell's connectors use: one for requests, one
/// HTTP/1-only for websocket upgrades.
#[derive(Clone, Debug)]
pub struct Egress {
    pub http: reqwest::Client,
    pub ws_http: reqwest::Client,
}

impl ExecRequest {
    /// The filter the cell runs under.
    fn filter(&self) -> Option<Policy> {
        match (&self.policy, &self.tools) {
            (Some(policy), _) => Some(policy.clone()),
            (None, Some(tools)) => Some(Policy::from_allowlist(tools.clone())),
            (None, None) => None,
        }
    }
}

/// A failed cell or tool call.
#[derive(Debug, Serialize)]
pub struct ExecError {
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stack: Option<String>,
    /// The tool whose failure the cell did not catch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
}

impl ExecError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            stack: None,
            tool: None,
        }
    }
}

/// One tool call, recorded by the host.
#[derive(Clone, Debug, Serialize)]
pub struct CallRecord {
    pub tool: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub ms: u64,
    pub requests: Vec<RequestRecord>,
    /// Files the call read or wrote through the files capability.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<FileRecord>,
}

/// One file operation made by a connector call.
#[derive(Clone, Debug, Serialize)]
pub struct FileRecord {
    /// `read`, `write`, `download` or `upload` (sent as a request body).
    pub op: &'static str,
    /// The path as the connector gave it.
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One upstream HTTP request made by a connector call. The query string is
/// dropped, since some APIs carry keys there.
#[derive(Clone, Debug, Serialize)]
pub struct RequestRecord {
    pub method: String,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub ms: u64,
}

#[derive(Debug, Serialize)]
pub struct ExecResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Json>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ExecError>,
    pub logs: Vec<String>,
    pub calls: Vec<CallRecord>,
    pub ms: u64,
}

#[derive(Clone)]
pub struct Engine {
    /// A hot reload swaps the inner catalog; a cell keeps the `Arc` it started
    /// with, so its calls stay consistent while it runs.
    catalog: Arc<RwLock<Arc<Catalog>>>,
    http: reqwest::Client,
    /// HTTP/1-only, for websocket upgrades; same proxy and trust roots.
    ws_http: reqwest::Client,
    /// Direct in-cluster client for hand tool calls; never routed through the
    /// egress iron-proxy because hands accept authenticated control calls
    /// directly and proxy their own outbound traffic via their loopback
    /// forwarder.
    hand_http: reqwest::Client,
    context_file: Option<PathBuf>,
    /// Console permissions, used only when the context file is absent (`serve`
    /// in a Code Mode sandbox).
    console: Option<Arc<ConsoleContext>>,
    files: Option<Files>,
    /// Where traced cells export; `None` uses the process's OTLP tracer.
    tracer: Option<opentelemetry_sdk::trace::SdkTracer>,
    /// Whether to include bounded tool call arguments on tool spans.
    capture_tool_traces: bool,
    /// Extra trust roots from `--ca-file`, for clients built later.
    roots: Vec<reqwest::Certificate>,
}

impl Engine {
    /// `context_file` is the sandbox context file (`~/.centaur/sandbox.json`),
    /// read once per cell and given to cells as `context` and to connectors
    /// as `ctx.context`. `files_dir` turns on the files capability: connectors
    /// get `ctx.files`, rooted there.
    pub fn new(
        catalog: Arc<Catalog>,
        ca_file: Option<&Path>,
        context_file: Option<PathBuf>,
        files_dir: Option<&Path>,
    ) -> Result<Self> {
        let mut builder = reqwest::Client::builder()
            .timeout(TOOL_TIMEOUT)
            .connect_timeout(Duration::from_secs(10));
        // No total timeout: an upgraded socket lives as long as its call.
        let mut ws_builder = reqwest::Client::builder()
            .http1_only()
            .connect_timeout(Duration::from_secs(10));
        let mut roots = Vec::new();
        if let Some(path) = ca_file {
            let pem = std::fs::read(path)
                .wrap_err_with(|| format!("reading CA bundle {}", path.display()))?;
            for certificate in reqwest::Certificate::from_pem_bundle(&pem)? {
                builder = builder.add_root_certificate(certificate.clone());
                ws_builder = ws_builder.add_root_certificate(certificate.clone());
                roots.push(certificate);
            }
        }
        let hand_http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        Ok(Self {
            roots,
            catalog: Arc::new(RwLock::new(catalog)),
            http: builder.build()?,
            ws_http: ws_builder.build()?,
            hand_http,
            context_file,
            console: None,
            files: files_dir.map(Files::new).transpose()?,
            tracer: None,
            capture_tool_traces: telemetry::capture_tool_traces_from_env(),
        })
    }

    /// Clients that send every request through `proxy`, authenticating each
    /// tunnel with `proxy_authorization`, with the engine's timeouts and
    /// trust roots. Connections are never shared with other clients, so a
    /// tunnel opened for one credential is never reused for another.
    pub fn egress_via(
        &self,
        proxy: &str,
        proxy_authorization: reqwest::header::HeaderValue,
    ) -> Result<Egress> {
        let proxy = reqwest::Proxy::all(proxy)?.custom_http_auth(proxy_authorization);
        let mut builder = reqwest::Client::builder()
            .timeout(TOOL_TIMEOUT)
            .connect_timeout(Duration::from_secs(10))
            .proxy(proxy.clone());
        let mut ws_builder = reqwest::Client::builder()
            .http1_only()
            .connect_timeout(Duration::from_secs(10))
            .proxy(proxy);
        for certificate in &self.roots {
            builder = builder.add_root_certificate(certificate.clone());
            ws_builder = ws_builder.add_root_certificate(certificate.clone());
        }
        Ok(Egress {
            http: builder.build()?,
            ws_http: ws_builder.build()?,
        })
    }

    /// In `serve`, use Console's sandbox permissions as the calling context
    /// when there is no context file. A Code Mode sandbox has no file: Console
    /// knows the principal this runner serves, and iron-proxy injects its
    /// token on the request. A context file, when present, still wins.
    pub fn enable_console_context(&mut self) {
        if self.console.is_some() {
            return;
        }
        let Some(url) = console_url() else {
            return;
        };
        self.console = Some(Arc::new(ConsoleContext::new(url, self.http.clone())));
    }

    /// Start the background Console refresh: fetch immediately, then keep the
    /// snapshot fresh. Only `serve` calls this; `exec` and `brief` never do.
    pub fn prefetch_context(&self) {
        if self.context_file.as_deref().is_some_and(Path::exists) {
            return;
        }
        let Some(console) = self.console.clone() else {
            return;
        };
        console.start();
    }

    /// Export traced cells to `tracer` instead of the process's OTLP tracer.
    #[cfg(test)]
    fn with_tracer(mut self, tracer: opentelemetry_sdk::trace::SdkTracer) -> Self {
        self.tracer = Some(tracer);
        self
    }

    #[cfg(test)]
    fn with_capture_tool_traces(mut self, capture: bool) -> Self {
        self.capture_tool_traces = capture;
        self
    }

    /// The active catalog. A cell takes one snapshot when it starts.
    pub fn catalog(&self) -> Arc<Catalog> {
        self.catalog.read().expect("catalog lock").clone()
    }

    /// Swap in a reloaded catalog; cells already running keep their own.
    pub fn replace_catalog(&self, catalog: Arc<Catalog>) {
        *self.catalog.write().expect("catalog lock") = catalog;
    }

    /// Per-cell state: the catalog snapshot, the connectors the policy makes
    /// visible, and the bookkeeping the host records.
    async fn cell(&self, request: &ExecRequest, policy: Option<&Policy>, started: Instant) -> Cell {
        let catalog = self.catalog();
        let allowed = catalog
            .visible(policy, request.as_of.is_some())
            .map(|connector| connector.name.clone())
            .collect();
        let context = match &request.context {
            Some(context) => context.clone(),
            None => self.calling_context().await,
        };
        let egress = request.egress.clone().unwrap_or_else(|| Egress {
            http: self.http.clone(),
            ws_http: self.ws_http.clone(),
        });
        Cell {
            catalog,
            allowed,
            context,
            as_of: request.as_of.clone(),
            http: egress.http,
            ws_http: egress.ws_http,
            hand_http: self.hand_http.clone(),
            hand: request.hand.clone(),
            hand_egress_token: request.hand_egress_token.clone(),
            files: request.files.clone().or_else(|| self.files.clone()),
            logs: Mutex::new(Vec::new()),
            calls: Mutex::new(Vec::new()),
            deadline: Deadline::new(started + CELL_TIMEOUT),
            permits: Arc::new(Semaphore::new(MAX_CONCURRENT_CALLS)),
            capture_tool_traces: self.capture_tool_traces,
        }
    }

    /// The calling context for one cell: the sandbox context file when it
    /// exists, otherwise (in `serve`) Console's permissions, otherwise `null`.
    /// Informational: the agent can write the file, so it may choose a route,
    /// never authorize anything.
    async fn calling_context(&self) -> String {
        if let Some(path) = &self.context_file {
            match tokio::fs::read(path).await {
                Ok(bytes) => {
                    return match serde_json::from_slice::<Json>(&bytes) {
                        Ok(context @ Json::Object(_)) => context.to_string(),
                        _ => {
                            tracing::warn!(path = %path.display(), "sandbox context file is not a JSON object");
                            "null".to_owned()
                        }
                    };
                }
                // Any other read error keeps the old behavior: no context,
                // rather than treating an unreadable file as absent.
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return "null".to_owned();
                }
                Err(_) => {}
            }
        }
        match &self.console {
            Some(console) => console.context().as_ref().to_owned(),
            None => "null".to_owned(),
        }
    }

    pub async fn exec(&self, request: ExecRequest) -> ExecResponse {
        let started = Instant::now();
        let filter = request.filter();
        let cell = Arc::new(self.cell(&request, filter.as_ref(), started).await);
        let connectors: BTreeMap<&str, Vec<&str>> = cell
            .catalog
            .visible(filter.as_ref(), cell.as_of.is_some())
            .map(|connector| {
                let functions = connector.functions.iter().map(|f| f.name.as_str());
                (connector.name.as_str(), functions.collect())
            })
            .collect();
        // No newline after the opening brace, so error line numbers match the cell.
        let code = format!("(async () => {{{}\n}})()", request.code);
        let realm = Realm {
            host: HostKind::Cell,
            prelude: cell_prelude(),
            globals: vec![
                (
                    "__connectors",
                    serde_json::to_string(&connectors).expect("connector list serializes"),
                ),
                (
                    "__has_hand",
                    if cell.hand.is_some() { "true" } else { "false" }.to_owned(),
                ),
            ],
            entry: Entry::Script(&code),
            deadline: cell.deadline.clone(),
            libs: None,
        };
        let outcome = tokio::select! {
            outcome = run_realm(&cell, realm) => outcome,
            () = expired(&cell.deadline) => Err(ExecError::new(format!(
                "cell timed out after {}s",
                started.elapsed().as_secs()
            ))),
        }
        .and_then(parse_result);
        let response = response(&cell, started, outcome);
        if let Some(parent) = &request.trace {
            self.trace_cell(parent, &cell, started, &response);
        }
        response
    }

    /// Export the cell's span tree. Never fails the cell.
    fn trace_cell(
        &self,
        parent: &TraceParent,
        cell: &Cell,
        started: Instant,
        response: &ExecResponse,
    ) {
        let Some(tracer) = self.tracer.clone().or_else(telemetry::tracer) else {
            return;
        };
        let trace = CellTrace {
            started,
            ended: Instant::now(),
            error: response.error.as_ref().map(|error| error.message.clone()),
            error_tool: response.error.as_ref().and_then(|error| error.tool.clone()),
            calls: cell.call_traces(),
        };
        telemetry::record_cell(&tracer, parent, &trace);
    }
}

/// Console's sandbox permissions. A runner serves one principal for its whole
/// life, so one snapshot is fetched at startup and refreshed in the background.
/// Cells only read the snapshot; they never wait on Console.
struct ConsoleContext {
    url: String,
    http: reqwest::Client,
    snapshot: RwLock<ConsoleSnapshot>,
    started: AtomicBool,
}

struct ConsoleSnapshot {
    text: Arc<str>,
    /// A success has landed; later failures keep this text instead of
    /// replacing it with their error.
    good: bool,
}

impl ConsoleContext {
    fn new(url: String, http: reqwest::Client) -> Self {
        let loading = build_console_context(Err(CONTEXT_LOADING.to_owned()), unix_now());
        Self {
            url,
            http,
            snapshot: RwLock::new(ConsoleSnapshot {
                text: Arc::from(loading.to_string()),
                good: false,
            }),
            started: AtomicBool::new(false),
        }
    }

    /// The calling context as JSON text, synchronously. No network and no lock
    /// is held across I/O, so a cell never waits for a refresh.
    fn context(&self) -> Arc<str> {
        self.snapshot
            .read()
            .expect("console context lock")
            .text
            .clone()
    }

    /// Fetch immediately, then refresh every `CONTEXT_TTL` after a success or
    /// retry every `CONTEXT_RETRY` after a failure. The task lives as long as
    /// the process; nothing else needs to cancel it.
    fn start(self: &Arc<Self>) {
        if self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let console = Arc::clone(self);
        tokio::spawn(async move {
            let mut delay = Duration::ZERO;
            loop {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                delay = if console.refresh().await {
                    CONTEXT_TTL
                } else {
                    CONTEXT_RETRY
                };
            }
        });
    }

    /// One attempt. A failure keeps the last good context, or reports the
    /// error while no success has landed yet.
    async fn refresh(&self) -> bool {
        let url = format!("{}{PERMISSIONS_PATH}", self.url);
        match self.fetch_once(&url).await {
            Ok(sandbox) => {
                let context = build_console_context(Ok(sandbox), unix_now());
                let mut snapshot = self.snapshot.write().expect("console context lock");
                snapshot.text = Arc::from(context.to_string());
                snapshot.good = true;
                true
            }
            Err(error) => {
                tracing::warn!(error = %error, "reading Console sandbox permissions failed");
                let mut snapshot = self.snapshot.write().expect("console context lock");
                if !snapshot.good {
                    snapshot.text =
                        Arc::from(build_console_context(Err(error), unix_now()).to_string());
                }
                false
            }
        }
    }

    /// One attempt; the background loop schedules retries.
    async fn fetch_once(&self, url: &str) -> Result<Json, String> {
        let response = self
            .http
            .get(url)
            .timeout(REQUEST_TIMEOUT)
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|error| format!("GET {PERMISSIONS_PATH}: {}", transport(error)))?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!("GET {PERMISSIONS_PATH}: HTTP {status}"));
        }
        let body: Json = response
            .json()
            .await
            .map_err(|error| format!("decoding {PERMISSIONS_PATH}: {}", transport(error)))?;
        match body.get("data") {
            Some(data) if data.is_object() => Ok(data.clone()),
            _ => Err(format!(
                "{PERMISSIONS_PATH} response did not include a data object"
            )),
        }
    }
}

/// The calling context for a turn the executor runs: the turn's thread, and
/// the principal's Console permissions (or why they are missing).
pub(crate) fn turn_context(console: Result<Json, String>, thread_key: &str) -> Json {
    let mut context = build_console_context(console, unix_now());
    context["thread_key"] = Json::from(thread_key);
    context
}

/// Unwrap Console's `/api/v1/sandbox/permissions` response.
pub(crate) fn permissions_data(body: &Json) -> Result<Json, String> {
    match body.get("data") {
        Some(data) if data.is_object() => Ok(data.clone()),
        _ => Err(format!(
            "{PERMISSIONS_PATH} response did not include a data object"
        )),
    }
}

/// The same shape harness-server writes for session sandboxes. A Code Mode
/// runner has no session thread or persona.
fn build_console_context(console: Result<Json, String>, generated_at_unix: u64) -> Json {
    let mut context = serde_json::Map::new();
    context.insert("version".to_owned(), Json::from(CONTEXT_VERSION));
    context.insert(
        "generated_at_unix".to_owned(),
        Json::from(generated_at_unix),
    );
    context.insert("harness".to_owned(), Json::from("codemode"));
    context.insert("thread_key".to_owned(), Json::Null);
    context.insert("persona".to_owned(), Json::Null);
    match console {
        Ok(sandbox) => {
            context.insert("sandbox".to_owned(), sandbox);
        }
        Err(error) => {
            context.insert("sandbox".to_owned(), Json::Null);
            context.insert("sandbox_error".to_owned(), Json::from(error));
        }
    }
    Json::Object(context)
}

fn console_url() -> Option<String> {
    let url = std::env::var(CONSOLE_URL_ENV).ok()?;
    let url = url.trim().trim_end_matches('/');
    if url.is_empty() {
        return None;
    }
    Some(
        if url.starts_with("http://") || url.starts_with("https://") {
            url.to_owned()
        } else {
            format!("http://{url}")
        },
    )
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// One response for a finished cell: its result or error, plus its logs and
/// call records.
fn response(cell: &Cell, started: Instant, outcome: Result<Json, ExecError>) -> ExecResponse {
    let (result, error) = match outcome {
        Ok(result) => (Some(result), None),
        Err(mut error) => {
            error.message = truncate(error.message, MAX_ERROR_BYTES);
            error.stack = error.stack.map(|stack| truncate(stack, MAX_ERROR_BYTES));
            (None, Some(error))
        }
    };
    let mut calls = cell.finished_calls();
    for call in &mut calls {
        call.error = call
            .error
            .take()
            .map(|error| truncate(error, MAX_CALL_ERROR_BYTES));
    }
    ExecResponse {
        ok: error.is_none(),
        result,
        error,
        logs: std::mem::take(&mut *cell.logs.lock().expect("log lock")),
        calls,
        ms: started.elapsed().as_millis() as u64,
    }
}

fn parse_result(text: String) -> Result<Json, ExecError> {
    serde_json::from_str(&text)
        .map_err(|error| ExecError::new(format!("result is not JSON: {error}")))
}

/// Resolves one second after the deadline: the backstop for a realm that is
/// stuck in host code the timer cannot interrupt.
async fn expired(deadline: &Deadline) {
    deadline.passed().await;
    tokio::time::sleep(Duration::from_secs(1)).await;
}

/// A deadline that long requests may push back, shared by the timers and the
/// interrupt handler that enforce it.
#[derive(Clone)]
struct Deadline {
    base: Instant,
    /// Nanoseconds after `base`.
    at: Arc<AtomicU64>,
}

impl Deadline {
    fn new(at: Instant) -> Self {
        let base = Instant::now();
        Self {
            base,
            at: Arc::new(AtomicU64::new(
                at.saturating_duration_since(base).as_nanos() as u64,
            )),
        }
    }

    fn get(&self) -> Instant {
        self.base + Duration::from_nanos(self.at.load(Ordering::Relaxed))
    }

    /// Move the deadline to `at` if that is later.
    fn extend(&self, at: Instant) {
        let nanos = at.saturating_duration_since(self.base).as_nanos() as u64;
        self.at.fetch_max(nanos, Ordering::Relaxed);
    }

    /// Resolves once the deadline, as it stands then, has passed.
    async fn passed(&self) {
        loop {
            let at = self.get();
            if Instant::now() >= at {
                return;
            }
            tokio::time::sleep_until(at.into()).await;
        }
    }
}

/// Per-cell state shared by the host functions of the cell and its calls.
struct Cell {
    catalog: Arc<Catalog>,
    allowed: Vec<String>,
    /// The sandbox context file as JSON text, or `null`.
    context: String,
    /// Optional point-in-time cutoff (RFC 3339 UTC timestamp), exposed to
    /// connectors as `ctx.asOf`.
    as_of: Option<String>,
    http: reqwest::Client,
    ws_http: reqwest::Client,
    hand_http: reqwest::Client,
    hand: Option<HandTarget>,
    hand_egress_token: Option<Arc<str>>,
    files: Option<Files>,
    logs: Mutex<Vec<String>>,
    calls: Mutex<Vec<Call>>,
    deadline: Deadline,
    permits: Arc<Semaphore>,
    capture_tool_traces: bool,
}

/// Aborts a spawned tokio task if the awaiting future is dropped (for example
/// when a cell times out or its HTTP caller disconnects).
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Future for AbortOnDrop<T> {
    type Output = std::result::Result<T, tokio::task::JoinError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0).poll(cx)
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Call {
    tool: String,
    args: Option<String>,
    started: Instant,
    ended: Option<(Instant, Result<(), String>)>,
    /// Each request with when it started and ended, for its span.
    requests: Vec<(Instant, Instant, RequestRecord)>,
    files: Vec<FileRecord>,
}

impl Cell {
    fn log(&self, line: String) {
        let mut logs = self.logs.lock().expect("log lock");
        let used: usize = logs.iter().map(String::len).sum();
        if logs.len() < MAX_LOG_LINES && used < MAX_LOG_BYTES {
            let room = (MAX_LOG_BYTES - used).min(MAX_LOG_LINE_BYTES);
            logs.push(truncate(line, room));
        }
    }

    fn finished_calls(&self) -> Vec<CallRecord> {
        let now = Instant::now();
        let calls = self.calls.lock().expect("calls lock");
        calls
            .iter()
            .map(|call| {
                let (ended, result) = call.ended.clone().unwrap_or_else(|| {
                    let unfinished = "unfinished: the cell ended before this call settled";
                    (now, Err(unfinished.to_owned()))
                });
                CallRecord {
                    tool: call.tool.clone(),
                    ok: result.is_ok(),
                    error: result.err(),
                    ms: ended.duration_since(call.started).as_millis() as u64,
                    requests: call.requests.iter().map(|(_, _, r)| r.clone()).collect(),
                    files: call.files.clone(),
                }
            })
            .collect()
    }

    /// The calls as spans see them; an unsettled call ends now, failed.
    fn call_traces(&self) -> Vec<CallTrace> {
        let now = Instant::now();
        let calls = self.calls.lock().expect("calls lock");
        calls
            .iter()
            .map(|call| {
                let (ended, error) = match &call.ended {
                    Some((ended, result)) => (*ended, result.clone().err()),
                    None => (
                        now,
                        Some("unfinished: the cell ended before this call settled".to_owned()),
                    ),
                };
                CallTrace {
                    tool: call.tool.clone(),
                    args: call.args.clone(),
                    started: call.started,
                    ended,
                    error,
                    requests: call
                        .requests
                        .iter()
                        .map(|(started, ended, request)| RequestTrace {
                            method: request.method.clone(),
                            url: request.url.clone(),
                            status: request.status,
                            error: request.error.clone(),
                            started: *started,
                            ended: *ended,
                        })
                        .collect(),
                    files: call.files.len(),
                }
            })
            .collect()
    }

    fn record_request(
        &self,
        call: usize,
        method: &str,
        url: &str,
        started: Instant,
        status: std::result::Result<u16, &String>,
    ) {
        let request = RequestRecord {
            method: method.to_ascii_uppercase(),
            url: redact_url(url),
            status: status.ok(),
            error: status.err().cloned(),
            ms: started.elapsed().as_millis() as u64,
        };
        if let Some(call) = self.calls.lock().expect("calls lock").get_mut(call) {
            call.requests.push((started, Instant::now(), request));
        }
    }

    fn record_file(
        &self,
        call: usize,
        op: &'static str,
        path: &str,
        result: std::result::Result<&FileInfo, &eyre::Report>,
    ) {
        let record = FileRecord {
            op,
            path: truncate(path.to_owned(), 1024),
            bytes: result.as_ref().ok().map(|info| info.bytes),
            error: result.err().map(|error| format!("{error:#}")),
        };
        if let Some(call) = self.calls.lock().expect("calls lock").get_mut(call) {
            call.files.push(record);
        }
    }

    /// Join body parts, streaming file parts from disk without buffering them
    /// in memory. Returns `(content_length, body)`.
    async fn request_body(
        &self,
        call: usize,
        parts: Option<Vec<BodyPart>>,
    ) -> std::result::Result<Option<(u64, reqwest::Body)>, String> {
        const STREAM_CHUNK_BYTES: usize = 64 * 1024;
        enum StreamPart {
            Bytes(Vec<u8>),
            File(tokio::fs::File, u64),
        }

        let Some(parts) = parts else {
            return Ok(None);
        };
        let has_files = parts.iter().any(|part| matches!(part, BodyPart::File(_)));
        if !has_files {
            let mut body = Vec::new();
            for part in parts {
                if let BodyPart::Bytes(bytes) = part {
                    if body.len().saturating_add(bytes.len()) > MAX_FILE_BYTES {
                        return Err(format!(
                            "request body is over the {MAX_FILE_BYTES}-byte limit"
                        ));
                    }
                    body.extend_from_slice(&bytes);
                }
            }
            let len = body.len() as u64;
            return Ok(Some((len, reqwest::Body::from(body))));
        }

        let mut total: u64 = 0;
        let mut queue = VecDeque::with_capacity(parts.len());
        for part in parts {
            match part {
                BodyPart::Bytes(bytes) => {
                    total = total.saturating_add(bytes.len() as u64);
                    if !bytes.is_empty() {
                        queue.push_back(StreamPart::Bytes(bytes));
                    }
                }
                BodyPart::File(path) => {
                    let files = self.files.as_ref().ok_or_else(|| {
                        "a { file } body part needs the files capability (--files-dir)".to_owned()
                    })?;
                    let result = files.open(&path).await;
                    self.record_file(call, "upload", &path, result.as_ref().map(|(info, _)| info));
                    let (info, file) =
                        result.map_err(|error| format!("files.open({path:?}): {error:#}"))?;
                    total = total.saturating_add(info.bytes);
                    if info.bytes > 0 {
                        queue.push_back(StreamPart::File(file, info.bytes));
                    }
                }
            }
            if total > MAX_FILE_BYTES as u64 {
                return Err(format!(
                    "request body is over the {MAX_FILE_BYTES}-byte limit"
                ));
            }
        }

        let stream = futures_util::stream::try_unfold(queue, |mut queue| async move {
            loop {
                match queue.pop_front() {
                    None => return Ok(None),
                    Some(StreamPart::Bytes(bytes)) => {
                        return Ok(Some((bytes, queue)));
                    }
                    Some(StreamPart::File(mut file, remaining)) => {
                        if remaining == 0 {
                            continue;
                        }
                        let to_read = (remaining as usize).min(STREAM_CHUNK_BYTES);
                        let mut buf = vec![0u8; to_read];
                        let n = file.read(&mut buf).await?;
                        if n == 0 {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::UnexpectedEof,
                                "file truncated during upload",
                            ));
                        }
                        buf.truncate(n);
                        let left = remaining - n as u64;
                        if left > 0 {
                            queue.push_front(StreamPart::File(file, left));
                        }
                        return Ok(Some((buf, queue)));
                    }
                }
            }
        });
        Ok(Some((total, reqwest::Body::wrap_stream(stream))))
    }

    /// The `invoke` host function: record, check policy, run, record.
    async fn invoke(self: Arc<Self>, tool: String, args: String) -> Result<String, ExecError> {
        let id = {
            let mut calls = self.calls.lock().expect("calls lock");
            if calls.len() >= MAX_CALLS_PER_CELL {
                return Err(ExecError::new(format!(
                    "a cell may make at most {MAX_CALLS_PER_CELL} tool calls"
                )));
            }
            calls.push(Call {
                tool: tool.clone(),
                args: self
                    .capture_tool_traces
                    .then(|| telemetry::bounded_tool_args(&args)),
                started: Instant::now(),
                ended: None,
                requests: Vec::new(),
                files: Vec::new(),
            });
            calls.len() - 1
        };
        // Each call runs on its own task, so connector work from parallel
        // calls runs on separate threads instead of the cell's. AbortOnDrop
        // cancels in-flight work (including hand HTTP calls) if the cell is
        // cancelled or times out.
        let result = AbortOnDrop(tokio::spawn(self.clone().call(tool.clone(), args, id)))
            .await
            .unwrap_or_else(|error| Err(ExecError::new(format!("{tool} failed: {error}"))));
        if let Some(call) = self.calls.lock().expect("calls lock").get_mut(id) {
            let status = result.as_ref().map(|_| ()).map_err(|e| e.message.clone());
            call.ended = Some((Instant::now(), status));
        }
        result
    }

    /// Run one connector function in its own realm, or forward a `tools.hand.*`
    /// call directly to the cell's leased hand.
    async fn call(
        self: Arc<Self>,
        tool: String,
        args: String,
        id: usize,
    ) -> Result<String, ExecError> {
        let (name, function) = tool
            .split_once('.')
            .ok_or_else(|| ExecError::new(format!("unknown tool {tool:?}")))?;
        if name == "hand" {
            return self.call_hand(function, args, id).await;
        }
        let connector = self
            .allowed
            .iter()
            .any(|allowed| allowed == name)
            .then(|| self.catalog.connectors.get(name))
            .flatten()
            .filter(|connector| connector.functions.iter().any(|f| f.name == function))
            .ok_or_else(|| ExecError::new(format!("unknown or unavailable tool {tool:?}")))?;
        let _permit = self
            .permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| ExecError::new("cell is shutting down"))?;
        let started = Instant::now();
        let deadline = Deadline::new(self.deadline.get().min(started + TOOL_TIMEOUT));
        let sockets = Arc::new(Sockets::default());
        let realm = Realm {
            host: HostKind::Connector {
                call: id,
                label: &tool,
                deadline: deadline.clone(),
                sockets: sockets.clone(),
            },
            prelude: connector_prelude(),
            globals: vec![
                ("__env", environment().to_owned()),
                (
                    "__as_of",
                    serde_json::to_string(&self.as_of).expect("as_of json"),
                ),
            ],
            entry: Entry::Function {
                bytecode: &connector.bytecode,
                function,
                args: &args,
            },
            deadline: deadline.clone(),
            libs: Some(self.catalog.libs.clone()),
        };
        let result = tokio::select! {
            result = run_realm(&self, realm) => result,
            () = deadline.passed() => Err(ExecError::new(format!(
                "{tool} timed out after {}s",
                started.elapsed().as_secs()
            ))),
        };
        // However the call ended, its sockets end with it.
        sockets.close_all().await;
        result
    }

    /// Forward `tools.hand.<name>(args)` directly to the cell's hand, passing
    /// the verified turn token via `x-centaur-egress-token` so the hand's
    /// loopback proxy can authenticate to the shared multi-tenant `iron-proxy`.
    /// `pull_file` and `push_file` stream files between the hand's workspace
    /// and the cell's `Files` directory; other calls hit `POST /tools/{name}`.
    async fn call_hand(
        &self,
        function: &str,
        args: String,
        id: usize,
    ) -> Result<String, ExecError> {
        let label = format!("hand.{function}");
        let Some(hand) = &self.hand else {
            return Err(ExecError::new(format!(
                "unknown or unavailable tool {label:?}"
            )));
        };
        if function == "pull_file" {
            return self.hand_pull_file(hand, args, id).await;
        }
        if function == "push_file" {
            return self.hand_push_file(hand, args, id).await;
        }
        let valid_name = !function.is_empty()
            && function
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
        if !valid_name {
            return Err(ExecError::new(format!("unknown hand tool {function:?}")));
        }
        let _permit = self
            .permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| ExecError::new("cell is shutting down"))?;
        let started = Instant::now();
        let deadline = self.deadline.get().min(started + TOOL_TIMEOUT);
        let url = format!("{}/tools/{function}", hand.url.trim_end_matches('/'));
        let call = async {
            let mut req = self
                .hand_http
                .post(&url)
                .bearer_auth(&hand.token)
                .header("content-type", "application/json");
            if let Some(token) = &self.hand_egress_token {
                req = req.header("x-centaur-egress-token", token.as_ref());
            }
            let mut response = req.body(args).send().await.map_err(|error| {
                let message = transport(error);
                self.record_request(id, "POST", &url, started, Err(&message));
                ExecError::new(format!("{label}: {message}"))
            })?;
            let status = response.status();
            self.record_request(id, "POST", &url, started, Ok(status.as_u16()));
            let body = body_within(&mut response, MAX_RESULT_BYTES)
                .await
                .map_err(|error| ExecError::new(format!("{label}: {error}")))?
                .ok_or_else(|| {
                    ExecError::new(format!("{label} response exceeds {MAX_RESULT_BYTES} bytes"))
                })?;
            match status {
                reqwest::StatusCode::NOT_FOUND => {
                    return Err(ExecError::new(format!("unknown hand tool `{function}`")));
                }
                reqwest::StatusCode::UNAUTHORIZED => {
                    return Err(ExecError::new("hand authentication failed"));
                }
                status if !status.is_success() => {
                    let detail = hand_error_detail(&String::from_utf8_lossy(&body));
                    return Err(ExecError::new(format!("{label}: HTTP {status}: {detail}")));
                }
                _ => {}
            }
            let text = String::from_utf8(body)
                .ok()
                .filter(|text| serde_json::from_str::<Json>(text).is_ok())
                .ok_or_else(|| ExecError::new(format!("{label}: the hand's answer is not JSON")))?;
            Ok(text)
        };
        tokio::select! {
            result = call => result,
            () = tokio::time::sleep_until(deadline.into()) => {
                let message = format!("{label} timed out after {}s", started.elapsed().as_secs());
                self.record_request(id, "POST", &url, started, Err(&message));
                Err(ExecError::new(message))
            }
        }
    }

    /// Stream a file from the hand's workspace into the cell's `Files` dir.
    async fn hand_pull_file(
        &self,
        hand: &HandTarget,
        args: String,
        id: usize,
    ) -> Result<String, ExecError> {
        const LABEL: &str = "hand.pull_file";
        let args: HandFileArgs = serde_json::from_str(&args).map_err(|error| {
            ExecError::new(format!("{LABEL} expects {{ hand_path, path }}: {error}"))
        })?;
        let Some(files) = self.files.clone() else {
            return Err(ExecError::new(format!(
                "{LABEL} requires the files capability (--files-dir)"
            )));
        };
        let _permit = self
            .permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| ExecError::new("cell is shutting down"))?;
        let started = Instant::now();
        let deadline = self.deadline.get().min(started + TOOL_TIMEOUT);
        let (url, request_url) = hand_file_url(hand, &args.hand_path, LABEL)?;
        let call = async {
            let response = self
                .hand_http
                .get(request_url)
                .bearer_auth(&hand.token)
                .send()
                .await
                .map_err(|error| {
                    let message = transport(error);
                    self.record_request(id, "GET", &url, started, Err(&message));
                    ExecError::new(format!("{LABEL}: {message}"))
                })?;
            let status = response.status();
            self.record_request(id, "GET", &url, started, Ok(status.as_u16()));
            let out = match download(&files, &args.path, response).await {
                Ok(out) => out,
                Err(message) => {
                    let err = eyre::eyre!("{message}");
                    self.record_file(id, "download", &args.path, Err(&err));
                    return Err(ExecError::new(format!("{LABEL}: {message}")));
                }
            };
            if let Some(info) = out.file {
                self.record_file(id, "download", &args.path, Ok(&info));
                return Ok(serde_json::json!({
                    "path": info.path.to_string_lossy(),
                    "bytes": info.bytes,
                })
                .to_string());
            }
            match status {
                reqwest::StatusCode::UNAUTHORIZED => {
                    Err(ExecError::new("hand authentication failed"))
                }
                reqwest::StatusCode::NOT_FOUND => {
                    Err(ExecError::new(format!("{LABEL}: file not found")))
                }
                _ => {
                    let detail = hand_error_detail(out.error_body.as_deref().unwrap_or_default());
                    Err(ExecError::new(format!("{LABEL}: HTTP {status}: {detail}")))
                }
            }
        };
        tokio::select! {
            result = call => result,
            () = tokio::time::sleep_until(deadline.into()) => {
                let message = format!("{LABEL} timed out after {}s", started.elapsed().as_secs());
                self.record_request(id, "GET", &url, started, Err(&message));
                Err(ExecError::new(message))
            }
        }
    }

    /// Stream a file from the cell's `Files` dir into the hand's workspace.
    async fn hand_push_file(
        &self,
        hand: &HandTarget,
        args: String,
        id: usize,
    ) -> Result<String, ExecError> {
        const LABEL: &str = "hand.push_file";
        let args: HandFileArgs = serde_json::from_str(&args).map_err(|error| {
            ExecError::new(format!("{LABEL} expects {{ path, hand_path }}: {error}"))
        })?;
        let _permit = self
            .permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| ExecError::new("cell is shutting down"))?;
        let started = Instant::now();
        let deadline = self.deadline.get().min(started + TOOL_TIMEOUT);
        let (url, request_url) = hand_file_url(hand, &args.hand_path, LABEL)?;
        let call = async {
            let (len, body) = self
                .request_body(id, Some(vec![BodyPart::File(args.path)]))
                .await
                .map_err(|error| ExecError::new(format!("{LABEL}: {error}")))?
                .expect("file body part produces a body");
            let mut response = self
                .hand_http
                .put(request_url)
                .bearer_auth(&hand.token)
                .header("content-type", "application/octet-stream")
                .header("content-length", len)
                .body(body)
                .send()
                .await
                .map_err(|error| {
                    let message = transport(error);
                    self.record_request(id, "PUT", &url, started, Err(&message));
                    ExecError::new(format!("{LABEL}: {message}"))
                })?;
            let status = response.status();
            self.record_request(id, "PUT", &url, started, Ok(status.as_u16()));
            let body = body_within(&mut response, MAX_RESULT_BYTES)
                .await
                .map_err(|error| ExecError::new(format!("{LABEL}: {error}")))?
                .ok_or_else(|| {
                    ExecError::new(format!("{LABEL} response exceeds {MAX_RESULT_BYTES} bytes"))
                })?;
            match status {
                reqwest::StatusCode::UNAUTHORIZED => {
                    return Err(ExecError::new("hand authentication failed"));
                }
                status if !status.is_success() => {
                    let detail = hand_error_detail(&String::from_utf8_lossy(&body));
                    return Err(ExecError::new(format!("{LABEL}: HTTP {status}: {detail}")));
                }
                _ => {}
            }
            let text = String::from_utf8(body)
                .ok()
                .filter(|text| serde_json::from_str::<Json>(text).is_ok())
                .ok_or_else(|| ExecError::new(format!("{LABEL}: the hand's answer is not JSON")))?;
            Ok(text)
        };
        tokio::select! {
            result = call => result,
            () = tokio::time::sleep_until(deadline.into()) => {
                let message = format!("{LABEL} timed out after {}s", started.elapsed().as_secs());
                self.record_request(id, "PUT", &url, started, Err(&message));
                Err(ExecError::new(message))
            }
        }
    }

    /// Give a request of up to `timeout_ms` (bounded by `MAX_REQUEST_TIMEOUT`)
    /// room to finish by pushing back the call's and the cell's deadlines.
    /// Returns the timeout to set on the request, or `None` for the default.
    fn request_timeout(&self, call_deadline: &Deadline, timeout_ms: f64) -> Option<Duration> {
        if !timeout_ms.is_finite() || timeout_ms <= 0.0 {
            return None;
        }
        let timeout = Duration::from_millis(timeout_ms as u64).min(MAX_REQUEST_TIMEOUT);
        let until = Instant::now() + timeout + REQUEST_GRACE;
        call_deadline.extend(until);
        self.deadline.extend(until);
        Some(timeout)
    }
}

#[derive(Deserialize)]
struct HandFileArgs {
    hand_path: String,
    path: String,
}

fn hand_file_url(
    hand: &HandTarget,
    hand_path: &str,
    label: &str,
) -> Result<(String, reqwest::Url), ExecError> {
    let url = format!("{}/files", hand.url.trim_end_matches('/'));
    let request_url = reqwest::Url::parse_with_params(&url, &[("path", hand_path)])
        .map_err(|error| ExecError::new(format!("{label}: invalid hand URL: {error}")))?;
    Ok((url, request_url))
}

fn hand_error_detail(raw: &str) -> String {
    let detail = serde_json::from_str::<Json>(raw)
        .ok()
        .and_then(|value| value.get("error")?.as_str().map(str::to_owned))
        .unwrap_or_else(|| raw.to_owned());
    truncate(detail.trim().to_owned(), MAX_CALL_ERROR_BYTES)
}

/// One fresh QuickJS runtime: a cell, or one connector call.
struct Realm<'a> {
    host: HostKind<'a>,
    /// Prelude module bytecode; a connector prelude's default export is `ctx`.
    prelude: &'static [u8],
    /// Extra JSON globals for the prelude to consume.
    globals: Vec<(&'static str, String)>,
    entry: Entry<'a>,
    deadline: Deadline,
    /// Shared modules the realm may import; `None` means no module loader.
    libs: Option<Libs>,
}

type Libs = Arc<BTreeMap<String, Arc<[u8]>>>;

/// Resolves `../_lib/<name>` (from a connector) and `./<name>` (from a shared
/// module) to `lib:<name>`, and nothing else.
struct LibResolver(Libs);

impl rquickjs::loader::Resolver for LibResolver {
    fn resolve<'js>(
        &mut self,
        _ctx: &Ctx<'js>,
        _base: &str,
        name: &str,
        _attributes: Option<rquickjs::loader::ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        match lib_name(name) {
            Some(lib) if self.0.contains_key(lib) => Ok(format!("lib:{lib}")),
            _ => Err(rquickjs::Error::new_resolving(_base, name)),
        }
    }
}

struct LibLoader(Libs);

impl rquickjs::loader::Loader for LibLoader {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attributes: Option<rquickjs::loader::ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js, rquickjs::module::Declared>> {
        let bytecode = name
            .strip_prefix("lib:")
            .and_then(|lib| self.0.get(lib))
            .ok_or_else(|| rquickjs::Error::new_loading(name))?;
        // SAFETY: written by Catalog::load in this process, never read from input.
        unsafe { Module::load(ctx.clone(), bytecode) }
    }
}

enum HostKind<'a> {
    Cell,
    Connector {
        call: usize,
        label: &'a str,
        deadline: Deadline,
        sockets: Arc<Sockets>,
    },
}

enum Entry<'a> {
    /// A script evaluating to a promise (the wrapped cell).
    Script(&'a str),
    /// `function(args, ctx)` exported by a connector module.
    Function {
        bytecode: &'a [u8],
        function: &'a str,
        args: &'a str,
    },
}

/// Run a realm to completion and return its result as JSON text. Pending host
/// futures (unsettled calls, cancelled timers) drop with the runtime.
async fn run_realm(cell: &Arc<Cell>, realm: Realm<'_>) -> Result<String, ExecError> {
    let internal = |error: rquickjs::Error| ExecError::new(format!("runtime error: {error}"));
    let runtime = AsyncRuntime::new().map_err(internal)?;
    runtime.set_memory_limit(MEMORY_LIMIT).await;
    runtime.set_max_stack_size(STACK_LIMIT).await;
    let deadline = realm.deadline.clone();
    runtime
        .set_interrupt_handler(Some(Box::new(move || Instant::now() > deadline.get())))
        .await;
    // Without a loader, code in the realm cannot import modules at all.
    if let Some(libs) = realm.libs.clone() {
        runtime
            .set_loader(LibResolver(libs.clone()), LibLoader(libs))
            .await;
    }
    let context = AsyncContext::full(&runtime).await.map_err(internal)?;
    let result = context
        .async_with(async |ctx| {
            let caught = |error| caught(&ctx, error);
            let host = match realm.host {
                HostKind::Cell => cell_host(&ctx, cell.clone()),
                HostKind::Connector {
                    call,
                    label,
                    ref deadline,
                    ref sockets,
                } => connector_host(
                    &ctx,
                    cell.clone(),
                    call,
                    label,
                    deadline.clone(),
                    sockets.clone(),
                ),
            };
            let setup = (|| -> rquickjs::Result<_> {
                let globals = ctx.globals();
                globals.set("__host", host?)?;
                globals.set("__context", ctx.json_parse(cell.context.as_str())?)?;
                for (name, json) in &realm.globals {
                    globals.set(*name, ctx.json_parse(json.as_str())?)?;
                }
                // SAFETY: prelude and connector bytecode is written by this
                // process from the same QuickJS build, never read from input.
                unsafe { Module::load(ctx.clone(), realm.prelude)? }.eval()
            })();
            let (prelude, done) = setup.catch(&ctx).map_err(caught)?;
            done.into_future::<()>().await.catch(&ctx).map_err(caught)?;

            let promise: Promise = match realm.entry {
                Entry::Script(code) => ctx.eval(code).catch(&ctx).map_err(caught)?,
                Entry::Function {
                    bytecode,
                    function,
                    args,
                } => {
                    let module = unsafe { Module::load(ctx.clone(), bytecode) }
                        .and_then(|module| module.eval())
                        .catch(&ctx)
                        .map_err(caught)?;
                    module
                        .1
                        .into_future::<()>()
                        .await
                        .catch(&ctx)
                        .map_err(caught)?;
                    (|| {
                        let entry: Function = module.0.get(function)?;
                        let ctx_arg: Object = prelude.get("default")?;
                        entry.call((ctx.json_parse(args)?, ctx_arg))
                    })()
                    .catch(&ctx)
                    .map_err(caught)?
                }
            };
            let value: Value = promise.into_future().await.catch(&ctx).map_err(caught)?;
            let text = ctx
                .json_stringify(value)
                .catch(&ctx)
                .map_err(caught)?
                .map(|text| text.to_string())
                .transpose()
                .map_err(internal)?
                .unwrap_or_else(|| "null".to_owned());
            if text.len() > MAX_RESULT_BYTES {
                return Err(ExecError::new(format!(
                    "result is {} bytes, over the {MAX_RESULT_BYTES}-byte limit",
                    text.len()
                )));
            }
            Ok(text)
        })
        .await;
    match result {
        Ok(result) => result,
        // A queued job threw: report its exception like any other uncaught error.
        Err(job) => Err(context
            .with(|ctx| {
                let error = match job.into_value(&ctx) {
                    Ok(value) => match value.try_into_exception() {
                        Ok(exception) => CaughtError::Exception(exception),
                        Err(value) => CaughtError::Value(value),
                    },
                    Err(error) => CaughtError::Error(error),
                };
                caught(&ctx, error)
            })
            .await),
    }
}

fn caught<'js>(ctx: &Ctx<'js>, error: CaughtError<'js>) -> ExecError {
    match error {
        CaughtError::Exception(exception) => ExecError {
            message: exception
                .message()
                .unwrap_or_else(|| "uncaught exception".to_owned()),
            stack: exception.stack().filter(|stack| !stack.is_empty()),
            tool: exception.get::<_, Option<String>>("tool").ok().flatten(),
        },
        CaughtError::Value(value) => ExecError::new(
            ctx.json_stringify(value)
                .ok()
                .flatten()
                .and_then(|text| text.to_string().ok())
                .unwrap_or_else(|| "uncaught non-Error value".to_owned()),
        ),
        CaughtError::Error(error) => ExecError::new(error.to_string()),
    }
}

/// The preludes as ES modules, compiled to bytecode once per process: parsing
/// them from source on every call costs more than the rest of a call.
fn cell_prelude() -> &'static [u8] {
    static BYTECODE: OnceLock<Vec<u8>> = OnceLock::new();
    BYTECODE.get_or_init(|| {
        compile_prelude("prelude:cell", format!("{COMMON_PRELUDE}\n{CELL_PRELUDE}"))
    })
}

fn connector_prelude() -> &'static [u8] {
    static BYTECODE: OnceLock<Vec<u8>> = OnceLock::new();
    BYTECODE.get_or_init(|| {
        compile_prelude(
            "prelude:connector",
            format!("{COMMON_PRELUDE}\nexport default {CONNECTOR_PRELUDE}"),
        )
    })
}

fn compile_prelude(name: &str, source: String) -> Vec<u8> {
    let runtime = rquickjs::Runtime::new().expect("QuickJS runtime");
    let context = rquickjs::Context::full(&runtime).expect("QuickJS context");
    context.with(|ctx| {
        Module::declare(ctx, name, source)
            .and_then(|module| module.write(rquickjs::module::WriteOptions::default()))
            .expect("built-in prelude compiles")
    })
}

/// `ctx.env`: the process environment as JSON, read once. Sandboxes and
/// runners hold no real credentials, only configuration and placeholders.
fn environment() -> &'static str {
    static ENV: OnceLock<String> = OnceLock::new();
    ENV.get_or_init(|| {
        let vars: BTreeMap<String, String> = std::env::vars_os()
            .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
            .collect();
        serde_json::to_string(&vars).expect("environment serializes")
    })
}

fn truncate(mut line: String, max: usize) -> String {
    if line.len() > max {
        let mut end = max;
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        line.truncate(end);
        line.push_str("…[truncated]");
    }
    line
}

struct FetchOut {
    status: u16,
    headers: String,
    body: Vec<u8>,
}

impl<'js> IntoJs<'js> for FetchOut {
    fn into_js(self, ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
        let object = Object::new(ctx.clone())?;
        object.set("status", self.status)?;
        object.set("headers", self.headers)?;
        object.set("body", ArrayBuffer::new(ctx.clone(), self.body)?)?;
        Ok(object.into_value())
    }
}

fn copy_bytes(array: &TypedArray<'_, u8>) -> Vec<u8> {
    // SAFETY: the slice is copied before any JavaScript runs.
    unsafe { array.as_bytes() }
        .map(<[u8]>::to_vec)
        .unwrap_or_default()
}

/// Host functions every realm gets: logs, sleep, UTF-8.
fn common_host<'js>(
    ctx: &Ctx<'js>,
    cell: Arc<Cell>,
    log_prefix: String,
) -> rquickjs::Result<Object<'js>> {
    let host = Object::new(ctx.clone())?;
    host.set(
        "sleep",
        Function::new(
            ctx.clone(),
            Async(move |ms: f64| async move {
                let ms = if ms.is_finite() { ms.max(0.0) } else { 0.0 };
                tokio::time::sleep(Duration::from_millis(ms as u64).min(CELL_TIMEOUT)).await;
            }),
        )?,
    )?;
    host.set(
        "log",
        Function::new(ctx.clone(), move |level: String, line: String| {
            let level = if level == "log" {
                String::new()
            } else {
                format!("[{level}] ")
            };
            cell.log(format!("{log_prefix}{level}{line}"));
        })?,
    )?;
    host.set(
        "utf8Decode",
        Function::new(ctx.clone(), |data: TypedArray<'js, u8>| {
            String::from_utf8_lossy(&copy_bytes(&data)).into_owned()
        })?,
    )?;
    host.set(
        "utf8Encode",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, text: String| {
            TypedArray::<u8>::new(ctx, text.into_bytes())
        })?,
    )?;
    host.set(
        "base64Encode",
        Function::new(ctx.clone(), |data: TypedArray<'js, u8>, url: Opt<bool>| {
            base64_encode(&copy_bytes(&data), url.0.unwrap_or(false))
        })?,
    )?;
    host.set(
        "base64Decode",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, text: String| {
            let bytes =
                base64_decode(&text).map_err(|message| Exception::throw_type(&ctx, &message))?;
            TypedArray::<u8>::new(ctx, bytes)
        })?,
    )?;
    host.set(
        "gzip",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, data: TypedArray<'js, u8>| {
            let bytes = gzip(&copy_bytes(&data))
                .map_err(|message| Exception::throw_message(&ctx, &message))?;
            TypedArray::<u8>::new(ctx, bytes)
        })?,
    )?;
    host.set(
        "gunzip",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, data: TypedArray<'js, u8>| {
            let bytes = gunzip(&copy_bytes(&data))
                .map_err(|message| Exception::throw_message(&ctx, &message))?;
            TypedArray::<u8>::new(ctx, bytes)
        })?,
    )?;
    Ok(host)
}

fn base64_encode(data: &[u8], url: bool) -> String {
    use base64::Engine as _;
    if url {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(data)
    } else {
        base64::engine::general_purpose::STANDARD.encode(data)
    }
}

/// Standard or URL-safe alphabet, padding optional, whitespace ignored.
fn base64_decode(text: &str) -> std::result::Result<Vec<u8>, String> {
    use base64::Engine as _;
    let normalized: String = text
        .chars()
        .filter(|c| !c.is_ascii_whitespace() && *c != '=')
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            c => c,
        })
        .collect();
    base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(normalized)
        .map_err(|error| format!("invalid base64: {error}"))
}

fn gzip(data: &[u8]) -> std::result::Result<Vec<u8>, String> {
    use std::io::Write as _;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder
        .write_all(data)
        .and_then(|()| encoder.finish())
        .map_err(|error| format!("gzip failed: {error}"))
}

/// Decompresses gzip (all members) or zlib data, bounded by `MAX_FETCH_BYTES`
/// so a small bomb cannot exhaust host memory.
fn gunzip(data: &[u8]) -> std::result::Result<Vec<u8>, String> {
    use std::io::Read as _;
    let reader: Box<dyn std::io::Read + '_> = if data.starts_with(&[0x1f, 0x8b]) {
        Box::new(flate2::read::MultiGzDecoder::new(data))
    } else {
        Box::new(flate2::read::ZlibDecoder::new(data))
    };
    let mut out = Vec::new();
    reader
        .take(MAX_FETCH_BYTES as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|error| format!("gunzip failed: {error}"))?;
    if out.len() > MAX_FETCH_BYTES {
        return Err(format!("gunzip output exceeds {MAX_FETCH_BYTES} bytes"));
    }
    Ok(out)
}

/// The cell's host: the common functions plus `invoke`.
fn cell_host<'js>(ctx: &Ctx<'js>, cell: Arc<Cell>) -> rquickjs::Result<Object<'js>> {
    let host = common_host(ctx, cell.clone(), String::new())?;
    host.set(
        "invoke",
        Function::new(
            ctx.clone(),
            Async(move |ctx: Ctx<'js>, tool: String, args: String| {
                let cell = cell.clone();
                async move {
                    let failure = match cell.invoke(tool.clone(), args).await {
                        Ok(json) => return Ok(json),
                        Err(failure) => failure,
                    };
                    let exception = Exception::from_message(ctx.clone(), &failure.message)?;
                    exception.as_object().set("tool", tool)?;
                    if let Some(stack) = failure.stack {
                        exception.as_object().set("connector_stack", stack)?;
                    }
                    Err(ctx.throw(exception.into_value()))
                }
            }),
        )?,
    )?;
    Ok(host)
}

/// A connector call's host: the common functions plus `fetch` bound to this
/// call, and the files functions when the runner has the files capability.
fn connector_host<'js>(
    ctx: &Ctx<'js>,
    cell: Arc<Cell>,
    call: usize,
    label: &str,
    deadline: Deadline,
    sockets: Arc<Sockets>,
) -> rquickjs::Result<Object<'js>> {
    let host = common_host(ctx, cell.clone(), format!("[{label}] "))?;
    websocket_host(ctx, &host, cell.clone(), call, deadline.clone(), sockets)?;
    let fetch_cell = cell.clone();
    let fetch_deadline = deadline.clone();
    host.set(
        "fetch",
        Function::new(
            ctx.clone(),
            Async(
                move |ctx: Ctx<'js>,
                      url: String,
                      method: String,
                      headers: String,
                      timeout_ms: f64,
                      body: Opt<Value<'js>>| {
                    let cell = fetch_cell.clone();
                    let timeout = cell.request_timeout(&fetch_deadline, timeout_ms);
                    let parts = body_parts(body.0);
                    async move {
                        let parts =
                            parts.map_err(|message| Exception::throw_type(&ctx, &message))?;
                        let body = cell
                            .request_body(call, parts)
                            .await
                            .map_err(|message| Exception::throw_message(&ctx, &message))?;
                        let started = Instant::now();
                        let result =
                            match send(&cell.http, &url, &method, &headers, timeout, body).await {
                                Ok(response) => collect(response).await,
                                Err(error) => Err(error),
                            };
                        cell.record_request(
                            call,
                            &method,
                            &url,
                            started,
                            result.as_ref().map(|out| out.status),
                        );
                        result.map_err(|message| Exception::throw_message(&ctx, &message))
                    }
                },
            ),
        )?,
    )?;
    let Some(files) = cell.files.clone() else {
        return Ok(host);
    };
    let read_cell = cell.clone();
    let read_files = files.clone();
    host.set(
        "filesRead",
        Function::new(
            ctx.clone(),
            Async(move |ctx: Ctx<'js>, path: String| {
                let (cell, files) = (read_cell.clone(), read_files.clone());
                async move {
                    let result = files.read(&path).await;
                    cell.record_file(call, "read", &path, result.as_ref().map(|(info, _)| info));
                    let (info, data) = result.map_err(|error| {
                        Exception::throw_message(&ctx, &format!("files.read({path:?}): {error:#}"))
                    })?;
                    let object = Object::new(ctx.clone())?;
                    object.set("path", info.path.display().to_string())?;
                    object.set("data", TypedArray::<u8>::new(ctx.clone(), data)?)?;
                    Ok::<_, rquickjs::Error>(object)
                }
            }),
        )?,
    )?;
    let write_cell = cell.clone();
    let write_files = files.clone();
    host.set(
        "filesWrite",
        Function::new(
            ctx.clone(),
            Async(
                move |ctx: Ctx<'js>, path: String, data: TypedArray<'js, u8>| {
                    let (cell, files) = (write_cell.clone(), write_files.clone());
                    let data = copy_bytes(&data);
                    async move {
                        let result = files.write(&path, &data).await;
                        cell.record_file(call, "write", &path, result.as_ref());
                        let info = result.map_err(|error| {
                            Exception::throw_message(
                                &ctx,
                                &format!("files.write({path:?}): {error:#}"),
                            )
                        })?;
                        file_info(&ctx, &info)
                    }
                },
            ),
        )?,
    )?;
    let stat_files = files.clone();
    host.set(
        "filesStat",
        Function::new(
            ctx.clone(),
            Async(move |ctx: Ctx<'js>, path: String| {
                let files = stat_files.clone();
                async move {
                    match files.stat(&path).await {
                        Ok(Some(info)) => Ok(file_info(&ctx, &info)?.into_value()),
                        Ok(None) => Ok(Value::new_null(ctx.clone())),
                        Err(error) => Err(Exception::throw_message(
                            &ctx,
                            &format!("files.stat({path:?}): {error:#}"),
                        )),
                    }
                }
            }),
        )?,
    )?;
    let download_cell = cell.clone();
    let download_files = files.clone();
    let download_deadline = deadline.clone();
    host.set(
        "filesDownload",
        Function::new(
            ctx.clone(),
            Async(
                move |ctx: Ctx<'js>,
                      url: String,
                      path: String,
                      method: String,
                      headers: String,
                      timeout_ms: f64,
                      body: Opt<Value<'js>>| {
                    let (cell, files) = (download_cell.clone(), download_files.clone());
                    let timeout = cell.request_timeout(&download_deadline, timeout_ms);
                    let parts = body_parts(body.0);
                    async move {
                        let parts =
                            parts.map_err(|message| Exception::throw_type(&ctx, &message))?;
                        let body = cell
                            .request_body(call, parts)
                            .await
                            .map_err(|message| Exception::throw_message(&ctx, &message))?;
                        let started = Instant::now();
                        let result =
                            match send(&cell.http, &url, &method, &headers, timeout, body).await {
                                Ok(response) => download(&files, &path, response).await,
                                Err(error) => Err(error),
                            };
                        cell.record_request(
                            call,
                            &method,
                            &url,
                            started,
                            result.as_ref().map(|out| out.status),
                        );
                        if let Ok(out) = &result
                            && let Some(info) = &out.file
                        {
                            cell.record_file(call, "download", &path, Ok(info));
                        }
                        let out =
                            result.map_err(|message| Exception::throw_message(&ctx, &message))?;
                        let object = Object::new(ctx.clone())?;
                        object.set("status", out.status)?;
                        object.set("headers", out.headers)?;
                        if let Some(info) = &out.file {
                            object.set("path", info.path.display().to_string())?;
                            object.set("bytes", info.bytes as f64)?;
                        }
                        if let Some(text) = out.error_body {
                            object.set("body", text)?;
                        }
                        Ok::<_, rquickjs::Error>(object)
                    }
                },
            ),
        )?,
    )?;
    let pdf_info_cell = cell.clone();
    let pdf_info_files = files.clone();
    let pdf_info_deadline = deadline.clone();
    host.set(
        "filesPdfInfo",
        Function::new(
            ctx.clone(),
            Async(move |ctx: Ctx<'js>, path: String| {
                let (cell, files, deadline) = (
                    pdf_info_cell.clone(),
                    pdf_info_files.clone(),
                    pdf_info_deadline.clone(),
                );
                async move {
                    let remaining = deadline
                        .get()
                        .saturating_duration_since(Instant::now())
                        .min(crate::pdf::MAX_PDF_TIMEOUT);
                    let result = crate::pdf::info(&files, &path, remaining).await;
                    cell.record_file(
                        call,
                        "pdf_info",
                        &path,
                        result.as_ref().map(|(info, _)| info),
                    );
                    let (_, parsed) = result.map_err(|error| {
                        Exception::throw_message(
                            &ctx,
                            &format!("files.pdfInfo({path:?}): {error:#}"),
                        )
                    })?;
                    serde_json::to_string(&parsed).map_err(|error| {
                        Exception::throw_message(&ctx, &format!("serializing pdfInfo: {error}"))
                    })
                }
            }),
        )?,
    )?;
    let pdf_text_cell = cell.clone();
    host.set(
        "filesPdfText",
        Function::new(
            ctx.clone(),
            Async(
                move |ctx: Ctx<'js>,
                      path: String,
                      first_page: Option<f64>,
                      last_page: Option<f64>,
                      layout: bool| {
                    let (cell, files, deadline) =
                        (pdf_text_cell.clone(), files.clone(), deadline.clone());
                    async move {
                        let first_page = parse_page_arg("first_page", first_page)
                            .map_err(|message| Exception::throw_type(&ctx, &message))?;
                        let last_page = parse_page_arg("last_page", last_page)
                            .map_err(|message| Exception::throw_type(&ctx, &message))?;
                        let remaining = deadline
                            .get()
                            .saturating_duration_since(Instant::now())
                            .min(crate::pdf::MAX_PDF_TIMEOUT);
                        let options = crate::pdf::ExtractOptions {
                            first_page,
                            last_page,
                            layout,
                        };
                        let result =
                            crate::pdf::extract_text(&files, &path, options, remaining).await;
                        cell.record_file(
                            call,
                            "pdf_text",
                            &path,
                            result.as_ref().map(|(info, _)| info),
                        );
                        let (_, extracted) = result.map_err(|error| {
                            Exception::throw_message(
                                &ctx,
                                &format!("files.pdfText({path:?}): {error:#}"),
                            )
                        })?;
                        serde_json::to_string(&extracted).map_err(|error| {
                            Exception::throw_message(&ctx, &format!("serializing pdfText: {error}"))
                        })
                    }
                },
            ),
        )?,
    )?;
    Ok(host)
}

fn parse_page_arg(name: &str, value: Option<f64>) -> Result<Option<u32>, String> {
    let Some(n) = value else {
        return Ok(None);
    };
    if !n.is_finite() || n.fract() != 0.0 || n < 1.0 || n > u32::MAX as f64 {
        return Err(format!("{name} must be a positive integer >= 1"));
    }
    Ok(Some(n as u32))
}

/// The websocket host functions of one connector call. Sockets are handles
/// into this call's `Sockets`: an unknown or closed handle is an error, and
/// the call closes whatever is left when it ends.
fn websocket_host<'js>(
    ctx: &Ctx<'js>,
    host: &Object<'js>,
    cell: Arc<Cell>,
    call: usize,
    deadline: Deadline,
    sockets: Arc<Sockets>,
) -> rquickjs::Result<()> {
    // Time left in the call, optionally shortened by a connector's timeout.
    let remaining = |deadline: &Deadline, timeout_ms: f64| {
        let left = deadline.get().saturating_duration_since(Instant::now());
        if timeout_ms.is_finite() && timeout_ms > 0.0 {
            left.min(Duration::from_millis(timeout_ms as u64))
        } else {
            left
        }
    };

    let (connect_sockets, connect_deadline) = (sockets.clone(), deadline.clone());
    host.set(
        "wsConnect",
        Function::new(
            ctx.clone(),
            Async(move |ctx: Ctx<'js>, url: String, timeout_ms: f64| {
                let (cell, sockets) = (cell.clone(), connect_sockets.clone());
                let timeout = remaining(&connect_deadline, timeout_ms);
                async move {
                    let throw = |message: String| Exception::throw_message(&ctx, &message);
                    sockets.attempt().map_err(throw)?;
                    let started = Instant::now();
                    let result = websocket::connect(&cell.ws_http, &url, timeout).await;
                    cell.record_request(call, "WS", &url, started, result.as_ref().map(|_| 101));
                    Ok::<_, rquickjs::Error>(sockets.insert(result.map_err(throw)?))
                }
            }),
        )?,
    )?;

    let send_sockets = sockets.clone();
    host.set(
        "wsSend",
        Function::new(
            ctx.clone(),
            Async(move |ctx: Ctx<'js>, id: u32, text: String| {
                let sockets = send_sockets.clone();
                async move {
                    sockets
                        .send(id, text)
                        .await
                        .map_err(|message| Exception::throw_message(&ctx, &message))
                }
            }),
        )?,
    )?;

    let recv_sockets = sockets.clone();
    host.set(
        "wsRecv",
        Function::new(
            ctx.clone(),
            Async(move |ctx: Ctx<'js>, id: u32, timeout_ms: f64| {
                let sockets = recv_sockets.clone();
                let timeout = remaining(&deadline, timeout_ms);
                async move {
                    sockets
                        .recv(id, timeout)
                        .await
                        .map_err(|message| Exception::throw_message(&ctx, &message))
                }
            }),
        )?,
    )?;

    host.set(
        "wsClose",
        Function::new(
            ctx.clone(),
            Async(move |id: u32| {
                let sockets = sockets.clone();
                async move { sockets.close(id).await }
            }),
        )?,
    )?;
    Ok(())
}

fn file_info<'js>(ctx: &Ctx<'js>, info: &FileInfo) -> rquickjs::Result<Object<'js>> {
    let object = Object::new(ctx.clone())?;
    object.set("path", info.path.display().to_string())?;
    object.set("bytes", info.bytes as f64)?;
    Ok(object)
}

/// One piece of a request body: bytes, or a file under the files root.
enum BodyPart {
    Bytes(Vec<u8>),
    File(String),
}

/// A request body from the connector prelude: absent, one `Uint8Array`, or
/// an array of `Uint8Array` and `{ file }` parts, sent in order.
fn body_parts<'js>(body: Option<Value<'js>>) -> std::result::Result<Option<Vec<BodyPart>>, String> {
    let Some(body) = body.filter(|body| !body.is_undefined() && !body.is_null()) else {
        return Ok(None);
    };
    let part = |value: Value<'js>| -> std::result::Result<BodyPart, String> {
        if let Ok(array) = TypedArray::<u8>::from_value(value.clone()) {
            return Ok(BodyPart::Bytes(copy_bytes(&array)));
        }
        let path = value
            .as_object()
            .and_then(|object| object.get::<_, Option<String>>("file").ok().flatten());
        path.map(BodyPart::File)
            .ok_or_else(|| "body parts must be strings, bytes or { file: path }".to_owned())
    };
    if let Some(array) = body.as_array() {
        let mut parts = Vec::with_capacity(array.len());
        for value in array.iter::<Value>() {
            parts.push(part(value.map_err(|error| error.to_string())?)?);
        }
        return Ok(Some(parts));
    }
    Ok(Some(vec![part(body)?]))
}

fn redact_url(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(mut parsed) => {
            parsed.set_query(None);
            parsed.set_fragment(None);
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.to_string()
        }
        Err(_) => "<invalid url>".to_owned(),
    }
}

/// Build and send one request; the caller reads the body.
async fn send(
    http: &reqwest::Client,
    url: &str,
    method: &str,
    headers: &str,
    timeout: Option<Duration>,
    body: Option<(u64, reqwest::Body)>,
) -> std::result::Result<reqwest::Response, String> {
    let parsed = reqwest::Url::parse(url).map_err(|error| format!("invalid URL: {error}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!("unsupported URL scheme {:?}", parsed.scheme()));
    }
    let method = reqwest::Method::from_bytes(method.as_bytes())
        .map_err(|_| format!("invalid HTTP method {method:?}"))?;
    let headers: BTreeMap<String, String> =
        serde_json::from_str(headers).map_err(|error| format!("invalid headers: {error}"))?;
    let has_content_length = headers
        .keys()
        .any(|name| name.eq_ignore_ascii_case("content-length"));
    let mut request = http.request(method, parsed);
    for (name, value) in headers {
        request = request.header(name, value);
    }
    if let Some((len, body)) = body {
        if !has_content_length {
            request = request.header(reqwest::header::CONTENT_LENGTH, len);
        }
        request = request.body(body);
    }
    if let Some(timeout) = timeout {
        request = request.timeout(timeout);
    }
    request.send().await.map_err(transport)
}

/// Transport errors without the URL: query-string keys would otherwise land
/// in error text.
pub(crate) fn transport(error: reqwest::Error) -> String {
    let error = error.without_url();
    let mut message = format!("request failed: {error}");
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        message.push_str(&format!(": {cause}"));
        source = cause.source();
    }
    message
}

fn response_headers(response: &reqwest::Response) -> String {
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    for (name, value) in response.headers() {
        let value = String::from_utf8_lossy(value.as_bytes()).into_owned();
        out.entry(name.as_str().to_owned())
            .and_modify(|existing| {
                existing.push_str(", ");
                existing.push_str(&value);
            })
            .or_insert(value);
    }
    serde_json::to_string(&out).unwrap_or_else(|_| "{}".to_owned())
}

/// The whole body, or `None` once it grows past `max` bytes.
async fn body_within(
    response: &mut reqwest::Response,
    max: usize,
) -> std::result::Result<Option<Vec<u8>>, String> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(transport)? {
        if body.len() + chunk.len() > max {
            return Ok(None);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Some(body))
}

async fn collect(mut response: reqwest::Response) -> std::result::Result<FetchOut, String> {
    let status = response.status().as_u16();
    let headers = response_headers(&response);
    let body = body_within(&mut response, MAX_FETCH_BYTES).await?.ok_or_else(|| {
        format!(
            "response body is over the {MAX_FETCH_BYTES}-byte limit; use ctx.files.download for large files"
        )
    })?;
    Ok(FetchOut {
        status,
        headers,
        body,
    })
}

struct DownloadOut {
    status: u16,
    headers: String,
    /// The saved file, for a 2xx response.
    file: Option<FileInfo>,
    /// The start of the body of a non-2xx response, which is not saved.
    error_body: Option<String>,
}

const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

/// Stream a 2xx response body to `path`; keep the start of any other body
/// for the connector's error message.
async fn download(
    files: &Files,
    path: &str,
    mut response: reqwest::Response,
) -> std::result::Result<DownloadOut, String> {
    let status = response.status().as_u16();
    let headers = response_headers(&response);
    if !response.status().is_success() {
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(transport)? {
            body.extend_from_slice(&chunk);
            if body.len() >= MAX_ERROR_BODY_BYTES {
                body.truncate(MAX_ERROR_BODY_BYTES);
                break;
            }
        }
        return Ok(DownloadOut {
            status,
            headers,
            file: None,
            error_body: Some(String::from_utf8_lossy(&body).into_owned()),
        });
    }
    let failed = |error: eyre::Report| format!("files.download({path:?}): {error:#}");
    let mut writer = files.create(path).await.map_err(failed)?;
    while let Some(chunk) = response.chunk().await.map_err(transport)? {
        writer.write(&chunk).await.map_err(failed)?;
    }
    let info = writer.finish().await.map_err(failed)?;
    Ok(DownloadOut {
        status,
        headers,
        file: Some(info),
        error_body: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    const CONNECTOR: &str = r#"
import type { Ctx } from "../centaur";
import { loud } from "../_lib/text";

/** Echo the args with the calling context's thread key. */
export async function echo(args: { text: string }, ctx: Ctx): Promise<{ text: string; thread_key: string | null }> {
  return { text: args.text, thread_key: ctx.context?.thread_key ?? null };
}

/** Report the calling principal and harness from the context. */
export async function principal(args: {}, ctx: Ctx): Promise<{ principal: string | null; harness: string | null; error: string | null }> {
  return {
    principal: ctx.context?.sandbox?.principal.id ?? null,
    harness: ctx.context?.harness ?? null,
    error: ctx.context?.sandbox_error ?? null,
  };
}

/** Uses a shared module. */
export async function shout(args: { text: string }, ctx: Ctx): Promise<{ text: string }> {
  return { text: loud(args.text) };
}

/** Always fails. */
export async function boom(args: {}, ctx: Ctx): Promise<{}> {
  throw new Error("kaboom");
}

/** GET a URL and return the status. */
export async function get(args: { url: string }, ctx: Ctx): Promise<{ status: number; body: string }> {
  const res = await ctx.fetch(args.url);
  return { status: res.status, body: await res.text() };
}

/** Read an environment variable. */
export async function env(args: { name: string }, ctx: Ctx): Promise<{ value: string | null; frozen: boolean }> {
  return { value: ctx.env[args.name] ?? null, frozen: Object.isFrozen(ctx.env) };
}

/** Round-trips text through base64 and gzip. */
export async function codec(args: { text: string }, ctx: Ctx): Promise<{ b64: string; url: string; back: string; btoa: string; zipped: string }> {
  const zipped = ctx.gzip(args.text);
  return {
    b64: ctx.base64.encode(args.text),
    url: ctx.base64.encode(new Uint8Array([251, 255]), { url: true }),
    back: ctx.base64.decodeText(ctx.base64.encode(args.text, { url: true })),
    btoa: atob(btoa("latin")),
    zipped: new TextDecoder().decode(ctx.gunzip(ctx.base64.decode(ctx.base64.encode(zipped)))),
  };
}

/** GET with a request timeout. */
export async function slow(args: { url: string; timeout_ms: number }, ctx: Ctx): Promise<{ status: number }> {
  const res = await ctx.fetch(args.url, { timeout_ms: args.timeout_ms });
  return { status: res.status };
}

/** Exercise the files capability. */
export async function files(args: { base: string }, ctx: Ctx): Promise<unknown> {
  if (!ctx.files) return { capability: false };
  const written = await ctx.files.write("out/a.txt", "héllo");
  const text = await ctx.files.readText("out/a.txt");
  const missing = await ctx.files.stat("out/none");
  const saved = await ctx.files.download(args.base + "/blob", "dl/blob.bin");
  const failed = await ctx.files.download(args.base + "/missing", "dl/missing.bin");
  const echoed = await ctx.fetch(args.base + "/echo", { method: "POST", body: ["<", { file: "out/a.txt" }, ">"] });
  let escape = "";
  try { await ctx.files.write("../x", "no"); } catch (e) { escape = String(e); }
  return {
    capability: true,
    written: written.path.endsWith("/out/a.txt") && written.bytes === 6,
    text,
    missing,
    saved: { ok: saved.ok, bytes: saved.bytes, type: saved.headers["content-type"], found: (await ctx.files.stat("dl/blob.bin"))?.bytes },
    failed: { ok: failed.ok, status: failed.status, body: failed.body, path: failed.path ?? null, found: await ctx.files.stat("dl/missing.bin") },
    echoed: await echoed.text(),
    escape: escape.includes("files.write"),
  };
}

/** Talk to a websocket echo server. */
export async function ws(args: { url: string; leave_open?: boolean }, ctx: Ctx): Promise<unknown> {
  const socket = await ctx.websocket(args.url);
  await socket.send("hello");
  const text = await socket.recv(2000);
  const idle = await socket.recv(100);
  let closed = "";
  if (!args.leave_open) {
    await socket.send("close");
    try { await socket.recv(2000); } catch (e) { closed = String(e); }
  }
  return { text, idle, closed };
}

/** Websocket misuse, each refused. */
export async function ws_refusals(args: { url: string }, ctx: Ctx): Promise<unknown> {
  const out: Record<string, string> = {};
  const attempt = async (name: string, run: () => Promise<unknown>) => {
    try { await run(); out[name] = "allowed"; } catch (e) { out[name] = String(e); }
  };
  await attempt("scheme", () => ctx.websocket(args.url.replace("ws://", "http://")));
  await attempt("refused", () => ctx.websocket(args.url.replace("/ws", "/nope")));
  const socket = await ctx.websocket(args.url);
  await socket.close();
  await attempt("after_close", () => socket.send("x"));
  await ctx.websocket(args.url);
  await attempt("too_many", () => ctx.websocket(args.url));
  return out;
}

/** What the connector realm sees of globals a cell may have touched. */
export async function realm(args: {}, ctx: Ctx): Promise<{ marker: string; json: string }> {
  return { marker: typeof (globalThis as any).marker, json: JSON.stringify({ a: 1 }) };
}
"#;

    fn engine() -> (tempfile::TempDir, Engine) {
        engine_with(false, true)
    }

    fn engine_with_files(files: bool) -> (tempfile::TempDir, Engine) {
        engine_with(files, true)
    }

    fn engine_without_context_file() -> (tempfile::TempDir, Engine) {
        engine_with(false, false)
    }

    fn engine_with(files: bool, write_context: bool) -> (tempfile::TempDir, Engine) {
        let dir = tempfile::tempdir().unwrap();
        let connector = dir.path().join("connectors").join("demo");
        std::fs::create_dir_all(&connector).unwrap();
        std::fs::write(connector.join("connector.toml"), "description = \"Demo\"\n").unwrap();
        std::fs::write(connector.join("index.ts"), CONNECTOR).unwrap();
        let lib = dir.path().join("connectors").join("_lib");
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::write(
            lib.join("text.ts"),
            "export const loud = (text: string): string => text.toUpperCase() + \"!\";",
        )
        .unwrap();
        let catalog = Catalog::load(&[dir.path().join("connectors")], files).unwrap();
        let context_file = dir.path().join("sandbox.json");
        if write_context {
            std::fs::write(
                &context_file,
                r#"{"thread_key":"slack:T1:C1:1.2","sandbox":null}"#,
            )
            .unwrap();
        }
        let engine = Engine::new(
            Arc::new(catalog),
            None,
            Some(context_file),
            files.then(|| dir.path().join("files")).as_deref(),
        )
        .unwrap();
        (dir, engine)
    }

    async fn exec(engine: &Engine, code: &str, tools: Option<Vec<String>>) -> ExecResponse {
        engine
            .exec(ExecRequest {
                code: code.to_owned(),
                tools,
                policy: None,
                trace: None,
                egress: None,
                context: None,
                hand: None,
                hand_egress_token: None,
                files: None,
                as_of: None,
            })
            .await
    }

    /// A Console that serves one response and counts requests. A gate, when
    /// set, holds the response until the test releases it.
    #[derive(Clone)]
    struct MockConsole {
        response: Arc<Mutex<MockResponse>>,
        requests: Arc<AtomicUsize>,
    }

    struct MockResponse {
        status: axum::http::StatusCode,
        body: Json,
        gate: Option<Arc<tokio::sync::Notify>>,
    }

    async fn console_permissions(
        axum::extract::State(state): axum::extract::State<MockConsole>,
    ) -> (axum::http::StatusCode, axum::Json<Json>) {
        state.requests.fetch_add(1, Ordering::SeqCst);
        let (status, body, gate) = {
            let response = state.response.lock().expect("mock console lock");
            (
                response.status,
                response.body.clone(),
                response.gate.clone(),
            )
        };
        if let Some(gate) = gate {
            gate.notified().await;
        }
        (status, axum::Json(body))
    }

    async fn mock_console(status: u16, body: Json) -> (String, MockConsole) {
        mock_console_with_gate(status, body, None).await
    }

    async fn mock_console_with_gate(
        status: u16,
        body: Json,
        gate: Option<Arc<tokio::sync::Notify>>,
    ) -> (String, MockConsole) {
        let console = MockConsole {
            response: Arc::new(Mutex::new(MockResponse {
                status: axum::http::StatusCode::from_u16(status).unwrap(),
                body,
                gate,
            })),
            requests: Arc::new(AtomicUsize::new(0)),
        };
        let app = axum::Router::new()
            .route(PERMISSIONS_PATH, axum::routing::get(console_permissions))
            .with_state(console.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{address}"), console)
    }

    impl MockConsole {
        fn respond(&self, status: u16, body: Json) {
            let mut response = self.response.lock().expect("mock console lock");
            response.status = axum::http::StatusCode::from_u16(status).unwrap();
            response.body = body;
        }

        fn requests(&self) -> usize {
            self.requests.load(Ordering::SeqCst)
        }
    }

    fn console_engine(url: String) -> (tempfile::TempDir, Engine) {
        let (dir, mut engine) = engine_without_context_file();
        engine.console = Some(Arc::new(ConsoleContext::new(url, engine.http.clone())));
        (dir, engine)
    }

    fn permissions(principal: &str) -> Json {
        serde_json::json!({
            "data": {
                "principal_id": principal,
                "principal": {"id": principal, "foreign_id": "C1", "name": "channel", "kind": "slack_channel"},
                "capabilities": {},
                "oauth_credentials": [],
            }
        })
    }

    async fn wait_for_requests(console: &MockConsole, count: usize) {
        for _ in 0..200 {
            if console.requests() >= count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!(
            "Console got {} requests, wanted at least {count}",
            console.requests()
        );
    }

    async fn wait_for_context(engine: &Engine, check: impl Fn(&Json) -> bool) -> Json {
        for _ in 0..200 {
            let text = engine.console.as_ref().expect("console context").context();
            let context: Json = serde_json::from_str(text.as_ref()).expect("console context JSON");
            if check(&context) {
                return context;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("Console context did not update");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cell_never_waits_for_the_first_console_fetch() {
        let gate = Arc::new(tokio::sync::Notify::new());
        let (url, console) =
            mock_console_with_gate(200, permissions("prn_a"), Some(gate.clone())).await;
        let (_dir, engine) = console_engine(url);
        engine.prefetch_context();
        wait_for_requests(&console, 1).await;

        let code = r#"return {
            harness: context.harness,
            sandbox: context.sandbox,
            error: context.sandbox_error,
            connector: await tools.demo.principal({}),
        };"#;
        let first = exec(&engine, code, None).await;
        assert!(first.ok, "{first:?}");
        let result = first.result.as_ref().unwrap();
        assert_eq!(result["harness"], "codemode");
        assert_eq!(result["sandbox"], Json::Null);
        assert!(
            result["error"]
                .as_str()
                .is_some_and(|error| error.contains("still loading")),
            "{result}"
        );
        assert_eq!(result["connector"]["error"], result["error"]);
        assert_eq!(
            first.calls.len(),
            1,
            "the Console fetch is not a connector call"
        );
        assert!(first.calls[0].requests.is_empty());
        assert_eq!(console.requests(), 1, "the fetch is still in flight");

        gate.notify_one();
        let context = wait_for_context(&engine, |context| context["sandbox"].is_object()).await;
        assert_eq!(context["sandbox"]["principal"]["id"], "prn_a");

        let second = exec(&engine, code, None).await;
        assert!(second.ok, "{second:?}");
        let result = second.result.as_ref().unwrap();
        assert_eq!(result["sandbox"]["principal"]["id"], "prn_a");
        assert_eq!(result["connector"]["principal"], "prn_a");
        assert_eq!(result["connector"]["error"], Json::Null);
        assert_eq!(console.requests(), 1, "the refresh sleeps after success");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn failures_report_an_error_until_a_success_then_serve_it_stale() {
        let (url, console) = mock_console(403, serde_json::json!({ "error": "forbidden" })).await;
        let (_dir, engine) = console_engine(url);
        let console_context = engine.console.clone().expect("console context");
        let code = r#"return { sandbox: context.sandbox, error: context.sandbox_error };"#;
        let context = |response: ExecResponse| {
            assert!(response.ok, "{response:?}");
            response.result.unwrap()
        };

        console_context.refresh().await;
        let first = context(exec(&engine, code, None).await);
        assert_eq!(first["sandbox"], Json::Null);
        assert!(
            first["error"]
                .as_str()
                .is_some_and(|error| error.contains("HTTP 403")),
            "{first}"
        );

        console.respond(200, permissions("prn_a"));
        console_context.refresh().await;
        assert_eq!(
            context(exec(&engine, code, None).await)["sandbox"]["principal"]["id"],
            "prn_a"
        );

        console.respond(500, serde_json::json!({ "error": "boom" }));
        console_context.refresh().await;
        let stale = context(exec(&engine, code, None).await);
        assert_eq!(stale["sandbox"]["principal"]["id"], "prn_a");
        assert_eq!(stale["error"], Json::Null);
        assert_eq!(console.requests(), 3, "one attempt per refresh");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_context_file_wins_over_console() {
        let (url, console) = mock_console(
            200,
            serde_json::json!({ "data": { "principal_id": "prn_console" } }),
        )
        .await;
        let (_dir, mut engine) = engine();
        engine.console = Some(Arc::new(ConsoleContext::new(url, engine.http.clone())));
        engine.prefetch_context();
        tokio::time::sleep(Duration::from_millis(50)).await;

        let response = exec(
            &engine,
            r#"return { thread_key: context.thread_key, sandbox: context.sandbox };"#,
            None,
        )
        .await;
        assert_eq!(
            response.result.unwrap(),
            serde_json::json!({ "thread_key": "slack:T1:C1:1.2", "sandbox": null })
        );
        assert_eq!(
            console.requests(),
            0,
            "the file is read before Console, so no fetch starts"
        );
    }

    #[tokio::test]
    async fn thrown_errors_and_logs_are_bounded() {
        let (_dir, engine) = engine();
        let response = exec(
            &engine,
            r#"for (let i = 0; i < 200; i++) console.log("x".repeat(16000));
               throw new Error("y".repeat(1 << 20));"#,
            None,
        )
        .await;
        assert!(!response.ok);
        let error = response.error.expect("error");
        assert!(
            error.message.len() <= MAX_ERROR_BYTES + 32,
            "{}",
            error.message.len()
        );
        let logged: usize = response.logs.iter().map(String::len).sum();
        assert!(logged <= MAX_LOG_BYTES + 64, "{logged}");
    }

    /// A one-route HTTP server for fetch tests.
    async fn upstream() -> String {
        let app = axum::Router::new()
            .route("/hello", axum::routing::get(|| async { "hi there" }))
            .route(
                "/blob",
                axum::routing::get(|| async {
                    (
                        [("content-type", "application/octet-stream")],
                        vec![7u8; 20 * 1024 * 1024],
                    )
                }),
            )
            .route(
                "/missing",
                axum::routing::get(|| async {
                    (axum::http::StatusCode::NOT_FOUND, "no such blob")
                }),
            )
            .route(
                "/echo",
                axum::routing::post(|body: String| async move { body }),
            )
            .route(
                "/slow",
                axum::routing::get(|| async {
                    tokio::time::sleep(Duration::from_millis(1500)).await;
                    "finally"
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{address}")
    }

    /// A websocket echo server at `/ws`: echoes text and binary, closes on
    /// "close", and records how each connection ended.
    #[allow(clippy::result_large_err)] // tungstenite's handshake callback type
    async fn websocket_upstream() -> (String, Arc<Mutex<Vec<String>>>) {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::{
            Message,
            handshake::server::{ErrorResponse, Request, Response},
            http::StatusCode,
        };
        let events = Arc::new(Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let log = events.clone();
        tokio::spawn(async move {
            loop {
                let (tcp, _) = listener.accept().await.unwrap();
                let log = log.clone();
                tokio::spawn(async move {
                    let callback = |request: &Request, response: Response| {
                        if request.uri().path() != "/ws" {
                            let mut refused = ErrorResponse::new(Some("no socket here".to_owned()));
                            *refused.status_mut() = StatusCode::NOT_FOUND;
                            return Err(refused);
                        }
                        Ok(response)
                    };
                    let Ok(mut socket) = tokio_tungstenite::accept_hdr_async(tcp, callback).await
                    else {
                        return;
                    };
                    while let Some(message) = socket.next().await {
                        match message {
                            Ok(Message::Text(text)) if text.as_str() == "close" => {
                                let _ = socket.close(None).await;
                                log.lock().unwrap().push("server closed".to_owned());
                                return;
                            }
                            Ok(message @ (Message::Text(_) | Message::Binary(_))) => {
                                let _ = socket.send(message).await;
                            }
                            Ok(Message::Close(_)) => {
                                log.lock().unwrap().push("client closed".to_owned());
                                return;
                            }
                            Ok(_) => {}
                            Err(_) => {
                                log.lock().unwrap().push("broken".to_owned());
                                return;
                            }
                        }
                    }
                    log.lock().unwrap().push("ended".to_owned());
                });
            }
        });
        (format!("ws://{address}/ws"), events)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_traced_cell_exports_cell_call_and_request_spans() {
        use opentelemetry::trace::TracerProvider as _;
        let exporter = opentelemetry_sdk::trace::InMemorySpanExporter::default();
        let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let base = upstream().await;
        let (_dir, engine) = engine();
        let engine = engine.with_tracer(provider.tracer("test"));
        let code = format!(
            r#"await tools.demo.get({{ url: "{base}/hello?key=secret" }});
            await tools.demo.boom({{}}).catch(() => null);
            return 1;"#
        );
        let traceparent = "00-0123456789abcdef0123456789abcdef-1111111111111111-01";
        let response = engine
            .exec(ExecRequest {
                code,
                tools: None,
                policy: None,
                trace: TraceParent::parse(traceparent),
                egress: None,
                context: None,
                hand: None,
                hand_egress_token: None,
                files: None,
                as_of: None,
            })
            .await;
        assert!(response.ok, "{:?}", response.error);

        let spans = exporter.get_finished_spans().unwrap();
        let names: Vec<&str> = spans.iter().map(|span| span.name.as_ref()).collect();
        let find = |name: &str| {
            spans
                .iter()
                .find(|span| span.name == name)
                .unwrap_or_else(|| panic!("no span {name} in {names:?}"))
        };
        let cell = find("codemode.cell");
        let get = find("codemode.tool.demo.get");
        let boom = find("codemode.tool.demo.boom");
        let request = find("GET 127.0.0.1");
        assert_eq!(spans.len(), 4, "{names:?}");
        assert_eq!(
            cell.parent_span_id,
            opentelemetry::trace::SpanId::from_hex("1111111111111111").unwrap()
        );
        assert_eq!(get.parent_span_id, cell.span_context.span_id());
        assert_eq!(boom.parent_span_id, cell.span_context.span_id());
        assert_eq!(request.parent_span_id, get.span_context.span_id());
        assert!(matches!(
            boom.status,
            opentelemetry::trace::Status::Error { .. }
        ));
        let url = request
            .attributes
            .iter()
            .find(|attribute| attribute.key.as_str() == "url.full")
            .map(|attribute| attribute.value.to_string())
            .unwrap();
        assert!(!url.contains("secret"), "{url}");
        assert!(
            get.attributes
                .iter()
                .all(|attribute| attribute.key.as_str() != "tool.arguments")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_traced_cell_exports_tool_arguments_when_tool_traces_are_enabled() {
        use opentelemetry::trace::TracerProvider as _;
        let exporter = opentelemetry_sdk::trace::InMemorySpanExporter::default();
        let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let (_dir, engine) = engine();
        let engine = engine
            .with_tracer(provider.tracer("test"))
            .with_capture_tool_traces(true);
        let traceparent = "00-0123456789abcdef0123456789abcdef-1111111111111111-01";
        let response = engine
            .exec(ExecRequest {
                code: r#"return await tools.demo.shout({ text: "hello" });"#.to_owned(),
                tools: None,
                policy: None,
                trace: TraceParent::parse(traceparent),
                egress: None,
                context: None,
                hand: None,
                hand_egress_token: None,
                files: None,
                as_of: None,
            })
            .await;
        assert!(response.ok, "{:?}", response.error);

        let spans = exporter.get_finished_spans().unwrap();
        let shout = spans
            .iter()
            .find(|span| span.name == "codemode.tool.demo.shout")
            .unwrap();
        let attr = |key: &str| {
            shout
                .attributes
                .iter()
                .find(|attribute| attribute.key.as_str() == key)
                .map(|attribute| attribute.value.to_string())
        };
        assert_eq!(
            attr("tool.arguments").as_deref(),
            Some(r#"{"text":"hello"}"#)
        );
        let input: Json = serde_json::from_str(&attr("lmnr.span.input").unwrap()).unwrap();
        assert_eq!(
            input,
            serde_json::json!({
                "connector": "demo",
                "function": "shout",
                "arguments": { "text": "hello" }
            })
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_untraced_cell_exports_nothing() {
        use opentelemetry::trace::TracerProvider as _;
        let exporter = opentelemetry_sdk::trace::InMemorySpanExporter::default();
        let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let (_dir, engine) = engine();
        let engine = engine.with_tracer(provider.tracer("test"));
        let response = exec(
            &engine,
            r#"return await tools.demo.shout({ text: "a" });"#,
            None,
        )
        .await;
        assert!(response.ok, "{:?}", response.error);
        assert!(exporter.get_finished_spans().unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn connectors_talk_over_websockets_and_record_them() {
        let (url, events) = websocket_upstream().await;
        let (_dir, engine) = engine();
        let code = format!(
            "return await tools.demo.ws({{ url: {:?} }});",
            format!("{url}?token=secret")
        );
        let response = exec(&engine, &code, None).await;
        assert!(response.ok, "{response:?}");
        assert_eq!(
            response.result.unwrap(),
            serde_json::json!({ "text": "hello", "idle": null, "closed": "Error: websocket 1 closed" })
        );
        let requests = &response.calls[0].requests;
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "WS");
        assert_eq!(requests[0].status, Some(101));
        assert_eq!(requests[0].url, url, "query string is dropped");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(*events.lock().unwrap(), vec!["server closed"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn websockets_close_when_their_call_ends() {
        let (url, events) = websocket_upstream().await;
        let (_dir, engine) = engine();
        let code = format!("return await tools.demo.ws({{ url: {url:?}, leave_open: true }});");
        let response = exec(&engine, &code, None).await;
        assert!(response.ok, "{response:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(*events.lock().unwrap(), vec!["client closed"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn websocket_misuse_is_refused() {
        let (url, _events) = websocket_upstream().await;
        let (_dir, engine) = engine();
        let code = format!("return await tools.demo.ws_refusals({{ url: {url:?} }});");
        let response = exec(&engine, &code, None).await;
        assert!(response.ok, "{response:?}");
        let result = response.result.unwrap();
        let expect = |name: &str, needle: &str| {
            let got = result[name].as_str().unwrap();
            assert!(got.contains(needle), "{name}: {got}");
        };
        expect("scheme", "unsupported websocket URL scheme");
        expect("refused", "HTTP 404");
        expect("after_close", "is not open");
        expect("too_many", "at most 4 websockets");
        // Every attempt is recorded and counts against the limit; the fifth
        // was refused before any I/O.
        let statuses: Vec<Option<u16>> = response.calls[0]
            .requests
            .iter()
            .map(|request| request.status)
            .collect();
        assert_eq!(statuses, vec![None, None, Some(101), Some(101)]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn connectors_get_base64_and_gzip() {
        let (_dir, engine) = engine();
        let response = exec(
            &engine,
            r#"return await tools.demo.codec({ text: "héllo?" });"#,
            None,
        )
        .await;
        assert!(response.ok, "{response:?}");
        assert_eq!(
            response.result.unwrap(),
            serde_json::json!({ "b64": "aMOpbGxvPw==", "url": "-_8", "back": "héllo?", "btoa": "latin", "zipped": "héllo?" })
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn connectors_use_the_files_capability() {
        let base = upstream().await;
        let (_dir, engine) = engine();
        let code = format!("return await tools.demo.files({{ base: {base:?} }});");
        let response = exec(&engine, &code, None).await;
        assert_eq!(
            response.result.unwrap(),
            serde_json::json!({ "capability": false })
        );

        let (dir, engine) = engine_with_files(true);
        let response = exec(&engine, &code, None).await;
        assert!(response.ok, "{response:?}");
        assert_eq!(
            response.result.unwrap(),
            serde_json::json!({
                "capability": true,
                "written": true,
                "text": "héllo",
                "missing": null,
                "saved": { "ok": true, "bytes": 20971520, "type": "application/octet-stream", "found": 20971520 },
                "failed": { "ok": false, "status": 404, "body": "no such blob", "path": null, "found": null },
                "echoed": "<héllo>",
                "escape": true,
            })
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("files/out/a.txt")).unwrap(),
            "héllo"
        );
        let ops: Vec<(&str, String, Option<u64>)> = response.calls[0]
            .files
            .iter()
            .map(|file| (file.op, file.path.clone(), file.bytes))
            .collect();
        assert_eq!(
            ops,
            vec![
                ("write", "out/a.txt".to_owned(), Some(6)),
                ("read", "out/a.txt".to_owned(), Some(6)),
                ("download", "dl/blob.bin".to_owned(), Some(20971520)),
                ("upload", "out/a.txt".to_owned(), Some(6)),
                ("write", "../x".to_owned(), None),
            ]
        );
        assert_eq!(response.calls[0].requests.len(), 3);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn requests_take_a_timeout() {
        let base = upstream().await;
        let (_dir, engine) = engine();
        let short = exec(
            &engine,
            &format!(
                "return await tools.demo.slow({{ url: {:?}, timeout_ms: 200 }});",
                format!("{base}/slow")
            ),
            None,
        )
        .await;
        assert!(!short.ok, "{short:?}");
        let message = short.error.unwrap().message;
        assert!(message.contains("timed out"), "{message}");
        let long = exec(
            &engine,
            &format!(
                "return await tools.demo.slow({{ url: {:?}, timeout_ms: 5000 }});",
                format!("{base}/slow")
            ),
            None,
        )
        .await;
        assert_eq!(long.result.unwrap(), serde_json::json!({ "status": 200 }));
    }

    #[tokio::test]
    async fn deadlines_only_move_later() {
        let start = Instant::now();
        let deadline = Deadline::new(start + Duration::from_millis(50));
        deadline.extend(start + Duration::from_millis(10));
        assert!(deadline.get() >= start + Duration::from_millis(50));
        deadline.extend(start + Duration::from_millis(150));
        deadline.passed().await;
        assert!(start.elapsed() >= Duration::from_millis(150));

        // A long request pushes back both the call's and the cell's deadlines,
        // bounded by MAX_REQUEST_TIMEOUT.
        let (_dir, engine) = engine();
        let cell = Cell {
            catalog: engine.catalog(),
            allowed: Vec::new(),
            context: "null".to_owned(),
            as_of: None,
            http: engine.http.clone(),
            ws_http: engine.ws_http.clone(),
            hand_http: engine.hand_http.clone(),
            hand: None,
            hand_egress_token: None,
            files: None,
            logs: Mutex::new(Vec::new()),
            calls: Mutex::new(Vec::new()),
            deadline: Deadline::new(Instant::now() + CELL_TIMEOUT),
            permits: Arc::new(Semaphore::new(1)),
            capture_tool_traces: false,
        };
        let call = Deadline::new(Instant::now() + TOOL_TIMEOUT);
        assert_eq!(cell.request_timeout(&call, 0.0), None);
        assert_eq!(cell.request_timeout(&call, f64::NAN), None);
        assert_eq!(cell.request_timeout(&call, 1e12), Some(MAX_REQUEST_TIMEOUT));
        let floor = Instant::now() + MAX_REQUEST_TIMEOUT;
        assert!(call.get() >= floor && cell.deadline.get() >= floor);
    }

    #[test]
    fn gunzip_is_bounded() {
        let bomb = gzip(&vec![0u8; MAX_FETCH_BYTES + 1]).unwrap();
        assert!(gunzip(&bomb).unwrap_err().contains("exceeds"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn runs_connector_calls_in_parallel_and_records_them() {
        let (_dir, engine) = engine();
        let response = exec(
            &engine,
            r#"const [a, b] = await Promise.all([tools.demo.echo({ text: "a" }), tools.demo.echo({ text: "b" })]);
               console.log("done", a.text);
               return { a, b: b.text };"#,
            None,
        )
        .await;
        assert!(response.ok, "{response:?}");
        assert_eq!(
            response.result.unwrap(),
            serde_json::json!({ "a": { "text": "a", "thread_key": "slack:T1:C1:1.2" }, "b": "b" })
        );
        assert_eq!(response.logs, vec!["done a"]);
        assert_eq!(response.calls.len(), 2);
        assert!(
            response
                .calls
                .iter()
                .all(|call| call.ok && call.tool == "demo.echo")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn records_upstream_requests_against_their_call() {
        let (_dir, engine) = engine();
        let base = upstream().await;
        let response = exec(
            &engine,
            &format!(r#"return await tools.demo.get({{ url: "{base}/hello?key=secret" }});"#),
            None,
        )
        .await;
        assert!(response.ok, "{response:?}");
        assert_eq!(response.result.unwrap()["body"], "hi there");
        let requests = &response.calls[0].requests;
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].status, Some(200));
        assert_eq!(
            requests[0].url,
            format!("{base}/hello"),
            "query string is dropped"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cells_cannot_forge_or_bypass_the_call_record() {
        let (_dir, engine) = engine();
        let response = exec(
            &engine,
            r#"
            const attempts = {};
            // No record to write to.
            attempts.calls = typeof __calls;
            globalThis.__calls = [{ tool: "demo.fake", ok: true }];
            // No module loader: connector modules cannot be imported directly.
            try { await import("connector:demo"); attempts.import = "loaded"; }
            catch (e) { attempts.import = "blocked"; }
            // Tampering with built-ins stays in the cell's realm.
            globalThis.marker = "cell";
            JSON.stringify = () => "tampered";
            Promise.prototype.then = function () { throw new Error("tampered"); };
            return attempts;
            "#,
            None,
        )
        .await;
        // The cell broke its own Promise, so its own result handling may fail;
        // what matters is the record and the connector realm.
        assert!(response.calls.is_empty(), "{:?}", response.calls);
        let _ = response.result;

        let response = exec(
            &engine,
            r#"
            globalThis.marker = "cell";
            const realm = await tools.demo.realm({});
            let imported;
            try { await import("connector:demo"); imported = true; } catch { imported = false; }
            return { realm, imported, calls: typeof __calls };
            "#,
            None,
        )
        .await;
        assert_eq!(
            response.result.unwrap(),
            serde_json::json!({
                "realm": { "marker": "undefined", "json": "{\"a\":1}" },
                "imported": false,
                "calls": "undefined",
            })
        );
        assert_eq!(response.calls.len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn invoke_enforces_the_allowlist_and_records_refusals() {
        let (_dir, engine) = engine();
        // The cell sees no host bindings and no tools outside its allowlist.
        let response = exec(
            &engine,
            r#"return { host: Object.getOwnPropertyNames(globalThis).filter((k) => k.startsWith("__")), tools: Object.keys(tools) };"#,
            Some(vec!["other".to_owned()]),
        )
        .await;
        assert_eq!(
            response.result.unwrap(),
            serde_json::json!({ "host": [], "tools": [] })
        );

        // `invoke` itself refuses, whatever JS calls it with.
        let cell = Arc::new(Cell {
            catalog: engine.catalog(),
            allowed: vec!["other".to_owned()],
            context: "null".to_owned(),
            as_of: None,
            http: engine.http.clone(),
            ws_http: engine.ws_http.clone(),
            hand_http: engine.hand_http.clone(),
            hand: None,
            hand_egress_token: None,
            files: None,
            logs: Mutex::new(Vec::new()),
            calls: Mutex::new(Vec::new()),
            deadline: Deadline::new(Instant::now() + CELL_TIMEOUT),
            permits: Arc::new(Semaphore::new(MAX_CONCURRENT_CALLS)),
            capture_tool_traces: false,
        });
        for tool in ["demo.echo", "demo.nope", "nope", "other.echo"] {
            let result = cell.clone().invoke(tool.to_owned(), "{}".to_owned()).await;
            assert!(result.is_err(), "{tool} must be refused");
        }
        let calls = cell.finished_calls();
        assert_eq!(calls.len(), 4, "refusals are recorded");
        assert!(
            calls
                .iter()
                .all(|call| !call.ok && call.requests.is_empty())
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn connectors_read_the_environment_and_everyone_reads_the_context() {
        let (_dir, engine) = engine();
        let response = exec(
            &engine,
            r#"return {
                connector: await tools.demo.env({ name: "PATH" }),
                cell: typeof env,
                thread_key: context.thread_key,
                frozen: Object.isFrozen(context),
            };"#,
            None,
        )
        .await;
        let result = response.result.unwrap();
        assert_eq!(result["connector"]["value"], std::env::var("PATH").unwrap());
        assert_eq!(result["connector"]["frozen"], true);
        assert_eq!(result["cell"], "undefined");
        assert_eq!(
            result["thread_key"], "slack:T1:C1:1.2",
            "cells see the calling context"
        );
        assert_eq!(result["frozen"], true);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn connectors_import_shared_modules_and_cells_cannot() {
        let (_dir, engine) = engine();
        let response = exec(
            &engine,
            r#"const { text } = await tools.demo.shout({ text: "hi" });
               let imported;
               try { await import("../_lib/text"); imported = true; } catch { imported = false; }
               return { text, imported };"#,
            None,
        )
        .await;
        assert_eq!(
            response.result.unwrap(),
            serde_json::json!({ "text": "HI!", "imported": false })
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tool_errors_name_the_tool() {
        let (_dir, engine) = engine();
        let response = exec(&engine, "return await tools.demo.boom({});", None).await;
        let error = response.error.unwrap();
        assert_eq!(error.message, "kaboom");
        assert_eq!(error.tool.as_deref(), Some("demo.boom"));
        assert!(!response.calls[0].ok);
        assert_eq!(response.calls[0].error.as_deref(), Some("kaboom"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reports_syntax_errors_and_non_json_results() {
        let (_dir, engine) = engine();
        assert!(!exec(&engine, "return {", None).await.ok);
        let response = exec(&engine, "return undefined;", None).await;
        assert_eq!(response.result.unwrap(), serde_json::Value::Null);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn policy_wins_over_the_cli_tools_allowlist() {
        let (_dir, engine) = engine();
        let request = |tools: Option<Vec<String>>, policy: Option<Policy>| ExecRequest {
            code: "return Object.keys(tools);".to_owned(),
            tools,
            policy,
            trace: None,
            egress: None,
            context: None,
            hand: None,
            hand_egress_token: None,
            files: None,
            as_of: None,
        };
        let response = engine
            .exec(request(
                Some(vec!["other".to_owned()]),
                Some(Policy::from_allowlist(vec!["demo".to_owned()])),
            ))
            .await;
        assert_eq!(response.result.unwrap(), serde_json::json!(["demo"]));

        let response = engine
            .exec(request(
                Some(vec!["demo".to_owned()]),
                Some(Policy {
                    allowlist: None,
                    blocklist: Some(vec!["demo".to_owned()]),
                }),
            ))
            .await;
        assert_eq!(response.result.unwrap(), serde_json::json!([]));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn hand_tools_work_with_target_and_are_absent_without_one() {
        use axum::{
            Json as AxumJson, Router,
            extract::Path as AxumPath,
            http::{HeaderMap, StatusCode, header::AUTHORIZATION},
            routing::post,
        };

        let (_dir, engine) = engine();

        // Without a hand, `tools.hand` is absent and calling it fails.
        let absent = exec(&engine, "return typeof tools.hand;", None).await;
        assert!(absent.ok, "{absent:?}");
        assert_eq!(absent.result.unwrap(), serde_json::json!("undefined"));

        let missing_call = exec(
            &engine,
            "return await tools.hand.exec_command({ cmd: 'pwd' });",
            None,
        )
        .await;
        assert!(!missing_call.ok);

        // Fake hand HTTP server checking bearer auth, egress token header, and echoing input.
        let expected_token = "hand-secret-bearer";
        let expected_egress_token = "turn-egress-jwt";
        let app = Router::new().route(
            "/tools/{name}",
            post(
                move |AxumPath(name): AxumPath<String>,
                      headers: HeaderMap,
                      AxumJson(body): AxumJson<Json>| async move {
                    let auth = headers
                        .get(AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default();
                    if auth != format!("Bearer {expected_token}") {
                        return (
                            StatusCode::UNAUTHORIZED,
                            AxumJson(serde_json::json!({"error": "unauthorized"})),
                        );
                    }
                    let egress_header = headers
                        .get("x-centaur-egress-token")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default();
                    if egress_header != expected_egress_token {
                        return (
                            StatusCode::BAD_REQUEST,
                            AxumJson(serde_json::json!({"error": format!("unexpected egress token: {egress_header}")})),
                        );
                    }
                    if name == "exec_command" {
                        (
                            StatusCode::OK,
                            AxumJson(serde_json::json!({
                                "success": true,
                                "output": format!("ran: {}", body["cmd"].as_str().unwrap_or("")),
                            })),
                        )
                    } else {
                        (
                            StatusCode::NOT_FOUND,
                            AxumJson(serde_json::json!({"error": format!("unknown tool {name}")})),
                        )
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let hand = HandTarget {
            url: format!("http://{addr}"),
            token: expected_token.to_owned(),
            egress_token: None,
        };
        // Even with a broken egress proxy configured on the cell, hand calls
        // go directly to the hand pod.
        let broken_proxy = engine
            .egress_via(
                "http://127.0.0.1:1",
                reqwest::header::HeaderValue::from_static("Bearer nope"),
            )
            .unwrap();
        let response = engine
            .exec(ExecRequest {
                code: r#"
                    const res = await tools.hand.exec_command({ cmd: "echo hi" });
                    let unknownErr = null;
                    try { await tools.hand.no_such_tool({}); } catch (e) { unknownErr = e.message; }
                    let badNameErr = null;
                    try { await tools.hand["../evil"]({}); } catch (e) { badNameErr = e.message; }
                    return { res, unknownErr, badNameErr, hasTokenInGlobal: JSON.stringify(globalThis).includes("hand-secret-bearer") };
                "#
                .to_owned(),
                tools: None,
                policy: None,
                trace: None,
                egress: Some(broken_proxy),
                context: None,
                hand: Some(hand),
                hand_egress_token: Some(Arc::from(expected_egress_token)),
                files: None,
                as_of: None,
            })
            .await;
        assert!(response.ok, "{response:?}");
        let result = response.result.unwrap();
        assert_eq!(
            result["res"],
            serde_json::json!({"success": true, "output": "ran: echo hi"})
        );
        assert!(
            result["unknownErr"]
                .as_str()
                .unwrap()
                .contains("unknown hand tool"),
            "{result}"
        );
        assert!(
            result["badNameErr"]
                .as_str()
                .unwrap()
                .contains("unknown hand tool"),
            "{result}"
        );
        assert_eq!(result["hasTokenInGlobal"], false);
        assert_eq!(response.calls.len(), 3);
        assert!(response.calls[0].ok && response.calls[0].tool == "hand.exec_command");
        assert!(!response.calls[1].ok && response.calls[1].tool == "hand.no_such_tool");
        assert!(!response.calls[2].ok);
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cancelling_a_cell_drops_inflight_hand_call() {
        use axum::{Router, routing::post};

        let (_dir, engine) = engine();
        let started = Arc::new(tokio::sync::Notify::new());
        let dropped = Arc::new(tokio::sync::Notify::new());

        struct DropNotify(Arc<tokio::sync::Notify>);
        impl Drop for DropNotify {
            fn drop(&mut self) {
                self.0.notify_one();
            }
        }

        let started_srv = Arc::clone(&started);
        let dropped_srv = Arc::clone(&dropped);
        let app = Router::new().route(
            "/tools/{name}",
            post(move || {
                let started = Arc::clone(&started_srv);
                let dropped = Arc::clone(&dropped_srv);
                async move {
                    let _guard = DropNotify(dropped);
                    started.notify_one();
                    std::future::pending::<()>().await;
                    ""
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let hand = HandTarget {
            url: format!("http://{addr}"),
            token: "tok".to_owned(),
            egress_token: None,
        };
        let exec_task = tokio::spawn(async move {
            engine
                .exec(ExecRequest {
                    code: "return await tools.hand.exec_command({ cmd: 'sleep 30' });".to_owned(),
                    tools: None,
                    policy: None,
                    trace: None,
                    egress: None,
                    context: None,
                    hand: Some(hand),
                    hand_egress_token: None,
                    files: None,
                    as_of: None,
                })
                .await
        });

        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .expect("hand call started");
        exec_task.abort();
        let _ = exec_task.await;

        tokio::time::timeout(Duration::from_secs(5), dropped.notified())
            .await
            .expect("hand server handler dropped on cell cancellation");
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn hand_pull_and_push_file_stream_via_cell_files() {
        use axum::{
            Json as AxumJson, Router,
            body::Body,
            extract::Query,
            http::{HeaderMap, StatusCode, header::AUTHORIZATION},
            response::IntoResponse,
            routing::get,
        };

        #[derive(Deserialize)]
        struct PathQuery {
            path: String,
        }

        let store: Arc<Mutex<std::collections::HashMap<String, Vec<u8>>>> = Arc::default();
        // 12 MiB payload proves pull_file streams past the 10 MiB MAX_RESULT_BYTES cap.
        let large_bytes = vec![0xABu8; 12 * 1024 * 1024];
        store
            .lock()
            .unwrap()
            .insert("artifact.bin".to_owned(), large_bytes.clone());

        let expected_token = "hand-file-token";
        let get_store = store.clone();
        let put_store = store.clone();
        let app = Router::new().route(
            "/files",
            get(
                move |Query(q): Query<PathQuery>, headers: HeaderMap| async move {
                    let auth = headers
                        .get(AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default();
                    if auth != format!("Bearer {expected_token}") {
                        return (
                            StatusCode::UNAUTHORIZED,
                            AxumJson(serde_json::json!({"error": "unauthorized"})),
                        )
                            .into_response();
                    }
                    let Some(bytes) = get_store.lock().unwrap().get(&q.path).cloned() else {
                        return (
                            StatusCode::NOT_FOUND,
                            AxumJson(serde_json::json!({"error": "file not found"})),
                        )
                            .into_response();
                    };
                    (
                        StatusCode::OK,
                        [("content-type", "application/octet-stream")],
                        Body::from(bytes),
                    )
                        .into_response()
                },
            )
            .put(
                move |Query(q): Query<PathQuery>, headers: HeaderMap, body: Body| async move {
                    let auth = headers
                        .get(AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default();
                    if auth != format!("Bearer {expected_token}") {
                        return (
                            StatusCode::UNAUTHORIZED,
                            AxumJson(serde_json::json!({"error": "unauthorized"})),
                        )
                            .into_response();
                    }
                    let bytes = axum::body::to_bytes(body, 20 * 1024 * 1024).await.unwrap();
                    let len = bytes.len() as u64;
                    put_store
                        .lock()
                        .unwrap()
                        .insert(q.path.clone(), bytes.to_vec());
                    (
                        StatusCode::OK,
                        AxumJson(serde_json::json!({ "path": q.path, "bytes": len })),
                    )
                        .into_response()
                },
            ),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let hand = HandTarget {
            url: format!("http://{addr}"),
            token: expected_token.to_owned(),
            egress_token: None,
        };

        // Without files capability, pull_file and push_file fail clearly.
        let (_dir_no_files, engine_no_files) = engine_with_files(false);
        let no_files = engine_no_files
            .exec(ExecRequest {
                code: "return await tools.hand.pull_file({ hand_path: 'artifact.bin', path: 'a.bin' });"
                    .to_owned(),
                tools: None,
                policy: None,
                trace: None,
                egress: None,
                context: None,
                hand: Some(hand.clone()),
                hand_egress_token: None,
                files: None,
                as_of: None,
            })
            .await;
        assert!(!no_files.ok);
        assert!(no_files.error.unwrap().message.contains("files capability"));

        // With ephemeral per-cell files, pull_file streams 12 MiB off the hand
        // and push_file streams it back to a new path on the hand.
        let (_dir, engine) = engine_with_files(false);
        let scratch = tempfile::tempdir().unwrap();
        let cell_files = Files::new_ephemeral(scratch.path(), None).unwrap();
        let response = engine
            .exec(ExecRequest {
                code: r#"
                    const pulled = await tools.hand.pull_file({ hand_path: "artifact.bin", path: "dl/artifact.bin" });
                    const pushed = await tools.hand.push_file({ path: pulled.path, hand_path: "copy/artifact.bin" });
                    let missingErr = null;
                    try { await tools.hand.pull_file({ hand_path: "nope.bin", path: "dl/nope.bin" }); } catch (e) { missingErr = e.message; }
                    return { pulled, pushed, missingErr };
                "#
                .to_owned(),
                tools: None,
                policy: None,
                trace: None,
                egress: None,
                context: None,
                hand: Some(hand),
                hand_egress_token: None,
                files: Some(cell_files),
                as_of: None,
            })
            .await;

        assert!(response.ok, "{response:?}");
        let result = response.result.unwrap();
        assert_eq!(result["pulled"]["path"], "dl/artifact.bin");
        assert_eq!(result["pulled"]["bytes"], 12 * 1024 * 1024);
        assert_eq!(result["pushed"]["path"], "copy/artifact.bin");
        assert_eq!(result["pushed"]["bytes"], 12 * 1024 * 1024);
        assert!(
            result["missingErr"]
                .as_str()
                .unwrap()
                .contains("file not found"),
            "{result}"
        );
        // Verify the round-tripped 12 MiB payload matches byte-for-byte.
        assert_eq!(
            store
                .lock()
                .unwrap()
                .get("copy/artifact.bin")
                .unwrap()
                .as_slice(),
            large_bytes.as_slice()
        );
        // Verify recorded requests omit query strings and file ops are recorded.
        assert_eq!(response.calls[0].tool, "hand.pull_file");
        assert_eq!(response.calls[0].requests[0].method, "GET");
        assert_eq!(
            response.calls[0].requests[0].url,
            format!("http://{addr}/files")
        );
        assert_eq!(response.calls[0].files[0].op, "download");
        assert_eq!(response.calls[0].files[0].bytes, Some(12 * 1024 * 1024));
        assert_eq!(response.calls[1].tool, "hand.push_file");
        assert_eq!(response.calls[1].requests[0].method, "PUT");
        assert_eq!(
            response.calls[1].requests[0].url,
            format!("http://{addr}/files")
        );
        assert_eq!(response.calls[1].files[0].op, "upload");
        assert_eq!(response.calls[1].files[0].bytes, Some(12 * 1024 * 1024));

        server.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn as_of_exposes_cutoff_and_hides_unsupported_connectors() {
        let dir = tempfile::tempdir().unwrap();
        let bounded = dir.path().join("bounded");
        let live = dir.path().join("live");
        std::fs::create_dir_all(&bounded).unwrap();
        std::fs::create_dir_all(&live).unwrap();
        std::fs::write(
            bounded.join("connector.toml"),
            "description = \"Bounded\"\nas_of = true\n",
        )
        .unwrap();
        std::fs::write(
            bounded.join("index.ts"),
            "import type { Ctx } from \"../centaur\";\n\
             export async function cutoff(args: {}, ctx: Ctx): Promise<{ asOf: string | null }> {\n\
               return { asOf: ctx.asOf };\n\
             }\n",
        )
        .unwrap();
        std::fs::write(live.join("connector.toml"), "description = \"Live\"\n").unwrap();
        std::fs::write(
            live.join("index.ts"),
            "import type { Ctx } from \"../centaur\";\n\
             export async function now(args: {}, ctx: Ctx): Promise<{ ok: boolean }> {\n\
               return { ok: true };\n\
             }\n",
        )
        .unwrap();

        let catalog = Arc::new(Catalog::load(&[dir.path().to_owned()], false).unwrap());
        let engine = Engine::new(catalog, None, None, None).unwrap();

        // Without as_of, both connectors are visible and ctx.asOf is null.
        let unbounded = engine
            .exec(ExecRequest {
                code: "return { keys: Object.keys(tools).sort(), res: await tools.bounded.cutoff({}) };"
                    .to_owned(),
                tools: None,
                policy: None,
                trace: None,
                egress: None,
                context: None,
                hand: None,
                hand_egress_token: None,
                files: None,
                as_of: None,
            })
            .await;
        assert!(unbounded.ok, "{unbounded:?}");
        assert_eq!(
            unbounded.result.unwrap(),
            serde_json::json!({ "keys": ["bounded", "live"], "res": { "asOf": null } })
        );

        // With as_of, only `bounded` is visible and ctx.asOf receives the timestamp.
        let cutoff = "2026-06-01T00:00:00Z";
        let bounded_resp = engine
            .exec(ExecRequest {
                code: "return { keys: Object.keys(tools).sort(), res: await tools.bounded.cutoff({}) };"
                    .to_owned(),
                tools: None,
                policy: None,
                trace: None,
                egress: None,
                context: None,
                hand: None,
                hand_egress_token: None,
                files: None,
                as_of: Some(cutoff.to_owned()),
            })
            .await;
        assert!(bounded_resp.ok, "{bounded_resp:?}");
        assert_eq!(
            bounded_resp.result.unwrap(),
            serde_json::json!({ "keys": ["bounded"], "res": { "asOf": cutoff } })
        );
    }
}
