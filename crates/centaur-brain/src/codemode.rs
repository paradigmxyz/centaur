//! The Code Mode tools of a nanocode turn: `centaur_catalog_search`,
//! `centaur_catalog_load`, and `centaur_execute` all call the executor (RFC
//! 0006). Each call carries the thread's current turn token and nothing else:
//! the executor verifies it, and presents it to the tenant's iron-proxy for the
//! connectors' upstream credentials. The brain never sees a credential.
//!
//! The tools run on nanocode's executor, which is not tokio, while reqwest and
//! sqlx need a tokio reactor. Each call therefore runs as a task on the brain's
//! tokio runtime, and the tool awaits its join handle, which any executor can
//! poll. Dropping the tool's future (a cancelled turn) aborts the task.

use std::{
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use centaur_codemode_protocol::{
    EXECUTOR_URL_ENV, TOKEN_PUBLIC_KEY_ENV,
    token::{HANDS_AUDIENCE, TurnTokenVerifier},
    tools::{self, Rendered, ToolSpec},
    wire::{
        EXEC_PATH, ExecRequest, HandTarget, LOAD_PATH, LoadRequest, SEARCH_PATH, SearchRequest,
    },
};
use nanocode::{
    session_host::{TurnRecord, TurnState},
    tool_contract::{Tool, ToolContext, ToolDefinition, ToolInput, ToolOutput, ToolResult},
    turnlog::{EffectClass, Effects, OneLog},
};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{info, warn};

use crate::http::{self, Reply};

/// Search and load answer from the executor's catalog.
const CATALOG_TIMEOUT: Duration = Duration::from_secs(20);
/// A cell runs for at most 10 min, and may queue briefly behind others for a slot.
const EXEC_TIMEOUT: Duration = Duration::from_secs(12 * 60);
const MAX_RESPONSE_BYTES: usize = 24 * 1024 * 1024;
const SERVICE: http::Service = http::Service {
    name: "Code Mode",
    max_response_bytes: MAX_RESPONSE_BYTES,
    too_large: "Code Mode's answer is larger than 24 MiB; return less data from the cell.",
};

pub const UNAVAILABLE: &str = "Code Mode is not available for this conversation.";
pub const EXPIRED: &str = "This turn's Code Mode access expired, so the tool was not run. \
     Access is renewed with the next message in this conversation.";
pub const BUSY: &str = "Code Mode is busy; retry in a few seconds.";

type Error = Box<dyn std::error::Error + Send + Sync>;

/// Where the Code Mode executor is.
#[derive(Clone, Debug)]
pub struct Endpoints {
    pub executor_url: String,
}

/// The brain's Code Mode configuration, from its environment. Code Mode is
/// required: without it a brain turn has no tools at all.
pub struct Setup {
    /// Verifies the turn tokens api-rs submits.
    pub verifier: TurnTokenVerifier,
    /// Verifies the hands tokens api-rs submits.
    pub hands_verifier: TurnTokenVerifier,
    pub endpoints: Endpoints,
}

impl Setup {
    pub fn from_env() -> Result<Self, Error> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, Error> {
        let get = |name: &str| lookup(name).filter(|value| !value.trim().is_empty());
        let (pem, executor_url) = match (get(TOKEN_PUBLIC_KEY_ENV), get(EXECUTOR_URL_ENV)) {
            (Some(pem), Some(executor_url)) => (pem, executor_url),
            (pem, executor_url) => {
                let missing = [
                    (TOKEN_PUBLIC_KEY_ENV, pem.is_none()),
                    (EXECUTOR_URL_ENV, executor_url.is_none()),
                ]
                .into_iter()
                .filter_map(|(name, missing)| missing.then_some(name))
                .collect::<Vec<_>>();
                return Err(format!("Code Mode is required; set {}", missing.join(" and ")).into());
            }
        };
        let verifier = TurnTokenVerifier::from_pem(pem.as_bytes())
            .map_err(|error| format!("{TOKEN_PUBLIC_KEY_ENV}: {error}"))?;
        let hands_verifier = TurnTokenVerifier::from_pem_for(pem.as_bytes(), HANDS_AUDIENCE)
            .map_err(|error| format!("{TOKEN_PUBLIC_KEY_ENV}: {error}"))?;
        Ok(Self {
            verifier,
            hands_verifier,
            endpoints: Endpoints {
                executor_url: executor_url.trim_end_matches('/').to_owned(),
            },
        })
    }
}

/// Which of the three tools.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Search,
    Load,
    Execute,
}

impl Kind {
    pub const ALL: [Self; 3] = [Self::Search, Self::Load, Self::Execute];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Search => tools::SEARCH,
            Self::Load => tools::LOAD,
            Self::Execute => tools::EXECUTE,
        }
    }

    fn spec(self) -> ToolSpec {
        tools::specs()
            .into_iter()
            .find(|spec| spec.name == self.name())
            .expect("the protocol defines every Code Mode tool")
    }
}

/// How the session log treats each tool. nanocode looks a call's class up by
/// tool name when it runs (undeclared tools are `External`). Search and load
/// only read the catalog, so they get no log row and are simply re-run on
/// resume. A cell can act on the world: its call is committed to the log
/// before it runs, and a turn resumed after a crash mid-cell records that
/// call's outcome as unknown instead of running it again.
pub fn effects() -> Effects {
    Effects::default()
        .declare(tools::SEARCH, EffectClass::None)
        .declare(tools::LOAD, EffectClass::None)
        .declare(tools::EXECUTE, EffectClass::External)
}

/// Calls the executor for every thread's tools.
pub struct CodeMode {
    endpoints: Endpoints,
    client: reqwest::Client,
    runtime: tokio::runtime::Handle,
}

impl CodeMode {
    pub fn new(
        endpoints: Endpoints,
        runtime: tokio::runtime::Handle,
    ) -> Result<Self, reqwest::Error> {
        // In-cluster calls: never through an ambient egress proxy.
        let client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        Ok(Self {
            endpoints,
            client,
            runtime,
        })
    }

    /// The three tools, bound to one thread. `log` is the thread's session
    /// log: a call reads the running turn from it and uses the token stored
    /// in that turn's own record, never another turn's. When `hands` is
    /// present, `centaur_execute` attaches the thread's cached hand whenever
    /// the running turn's hands token matches it.
    pub fn tools(
        self: &Arc<Self>,
        thread_key: &str,
        log: &Arc<dyn Turns>,
        hands: Option<Arc<crate::hands::ThreadHands>>,
    ) -> Vec<CentaurTool> {
        Kind::ALL
            .into_iter()
            .map(|kind| CentaurTool {
                code_mode: Arc::clone(self),
                kind,
                spec: kind.spec(),
                thread_key: thread_key.to_owned(),
                log: Arc::clone(log),
                hands: hands.clone(),
            })
            .collect()
    }

    /// Run one call on the tokio runtime, from any executor.
    async fn run(self: &Arc<Self>, kind: Kind, turn: Turn, call_id: &str, args: Value) -> Rendered {
        let this = Arc::clone(self);
        let call_id = call_id.to_owned();
        let task = self
            .runtime
            .spawn(async move { this.call(kind, &turn, &call_id, args).await });
        match AbortOnDrop(task).await {
            Ok(rendered) => rendered,
            Err(error) => Rendered::error(format!("The Code Mode call did not finish: {error}")),
        }
    }

    /// One call, on the tokio runtime.
    async fn call(&self, kind: Kind, turn: &Turn, call_id: &str, args: Value) -> Rendered {
        let thread_key = turn.thread_key.as_str();
        let request_id = turn.request_id.as_str();
        let Some(token) = &turn.token else {
            return Rendered::error(UNAVAILABLE);
        };
        if token.expires_at <= now_secs() {
            return Rendered::error(EXPIRED);
        }
        let started = std::time::Instant::now();
        let rendered = self
            .request(kind, &token.token, call_id, args, turn.hand.clone())
            .await;
        info!(
            thread_key,
            request_id,
            tool = kind.name(),
            call_id,
            ok = !rendered.is_error,
            ms = started.elapsed().as_millis() as u64,
            "Code Mode tool call"
        );
        rendered
    }

    async fn request(
        &self,
        kind: Kind,
        token: &str,
        call_id: &str,
        args: Value,
        hand: Option<HandTarget>,
    ) -> Rendered {
        let invalid = |error: serde_json::Error| {
            Rendered::error(format!("Invalid arguments for {}: {error}", kind.name()))
        };
        match kind {
            Kind::Search => {
                let body: SearchRequest = match serde_json::from_value(args) {
                    Ok(body) => body,
                    Err(error) => return invalid(error),
                };
                let url = format!("{}{SEARCH_PATH}", self.endpoints.executor_url);
                match self.post(&url, token, &body, CATALOG_TIMEOUT).await {
                    Ok(Reply::Ok(body)) => tools::render_search(body),
                    Ok(reply) => reply.failure("search"),
                    Err(message) => Rendered::error(message),
                }
            }
            Kind::Load => {
                let body: LoadRequest = match serde_json::from_value(args) {
                    Ok(body) => body,
                    Err(error) => return invalid(error),
                };
                let url = format!("{}{LOAD_PATH}", self.endpoints.executor_url);
                match self.post(&url, token, &body, CATALOG_TIMEOUT).await {
                    Ok(Reply::Ok(reply)) => tools::render_load(&reply),
                    Ok(Reply::Status(StatusCode::NOT_FOUND, _)) => {
                        tools::render_unknown_tool(&body.tool)
                    }
                    Ok(reply) => reply.failure("load"),
                    Err(message) => Rendered::error(message),
                }
            }
            Kind::Execute => {
                #[derive(Deserialize)]
                struct Args {
                    code: String,
                }
                let Args { code } = match serde_json::from_value(args) {
                    Ok(args) => args,
                    Err(error) => return invalid(error),
                };
                let body = ExecRequest {
                    code,
                    cell_id: call_id.to_owned(),
                    hand,
                };
                let url = format!("{}{EXEC_PATH}", self.endpoints.executor_url);
                match self.post(&url, token, &body, EXEC_TIMEOUT).await {
                    Ok(Reply::Ok(body)) => tools::render_exec(body).unwrap_or_else(|error| {
                        Rendered::error(format!(
                            "The executor answered an unreadable cell: {error}"
                        ))
                    }),
                    Ok(reply) => reply.failure("execute"),
                    Err(message) => Rendered::error(message),
                }
            }
        }
    }
    async fn post(
        &self,
        url: &str,
        token: &str,
        body: &impl Serialize,
        timeout: Duration,
    ) -> Result<Reply, String> {
        http::post_json(&self.client, &SERVICE, url, token, body, timeout).await
    }
}

impl Reply {
    fn failure(self, what: &str) -> Rendered {
        let Self::Status(status, message) = self else {
            return Rendered::error(format!("Code Mode {what} failed"));
        };
        Rendered::error(match status {
            StatusCode::SERVICE_UNAVAILABLE => BUSY.to_owned(),
            // The executor verifies the turn token on every request.
            StatusCode::UNAUTHORIZED => EXPIRED.to_owned(),
            _ if message.is_empty() => {
                format!("Code Mode {what} failed (HTTP {}).", status.as_u16())
            }
            _ => format!(
                "Code Mode {what} failed (HTTP {}): {message}",
                status.as_u16()
            ),
        })
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
}

/// A tokio task the dropped future cancels.
pub(crate) struct AbortOnDrop<T>(pub(crate) tokio::task::JoinHandle<T>);

impl<T> Future for AbortOnDrop<T> {
    type Output = Result<T, tokio::task::JoinError>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0).poll(context)
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// One Code Mode tool of one thread, as a native nanocode tool.
pub struct CentaurTool {
    code_mode: Arc<CodeMode>,
    kind: Kind,
    spec: ToolSpec,
    thread_key: String,
    log: Arc<dyn Turns>,
    hands: Option<Arc<crate::hands::ThreadHands>>,
}

/// A turn's Code Mode token and its expiry, in unix seconds. The brain keeps
/// it in the turn's own nanocode metadata, so it is stored, resumed, and
/// retired with that turn and no other.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnToken {
    pub token: String,
    pub expires_at: i64,
}

/// A verified hands token and the principal it was minted for. A hand belongs
/// to its thread and that principal; the token names no requester.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandsToken {
    pub token: String,
    pub expires_at: i64,
    pub principal: String,
}

impl HandsToken {
    /// Whether the token may still be presented to the lease API.
    pub fn live(&self) -> bool {
        self.expires_at > now_secs()
    }
}

/// The turn a Code Mode tool call belongs to, with its token if it was given
/// one.
#[derive(Clone, Debug)]
pub struct Turn {
    pub thread_key: String,
    pub request_id: String,
    pub token: Option<TurnToken>,
    pub hand: Option<HandTarget>,
}

/// The thread's running turn, as a tool call sees it.
#[derive(Clone, Debug)]
pub struct Running {
    pub request_id: String,
    /// The turn's Code Mode token, for the executor and proxy.
    pub token: Option<TurnToken>,
    /// The turn's verified hands token, for the lease API. It is a different
    /// token from `token`, so a token forwarded to the executor cannot lease a
    /// hand.
    pub hands_token: Option<HandsToken>,
}

type RunningFuture<'a> = Pin<Box<dyn Future<Output = Result<Option<Running>, String>> + Send + 'a>>;

/// Where a tool call finds the thread's running turn. nanocode does not tell a
/// tool which turn it runs in; tool calls happen only while the thread's one
/// turn runs, and a steer folds into that turn, so its calls use its token.
pub trait Turns: Send + Sync {
    fn running(&self) -> RunningFuture<'_>;
}

impl Turns for OneLog {
    fn running(&self) -> RunningFuture<'_> {
        Box::pin(async move {
            let pending = self.pending().await.map_err(|error| error.to_string())?;
            Ok(pending
                .into_iter()
                .find(|record| record.state == TurnState::Running)
                .map(Running::from))
        })
    }
}

impl From<TurnRecord> for Running {
    /// A turn's tokens, from the metadata the brain gave it. Metadata the
    /// brain did not write reads as no token.
    fn from(record: TurnRecord) -> Self {
        #[derive(Deserialize)]
        struct Metadata {
            #[serde(default)]
            tool_token: Option<TurnToken>,
            #[serde(default)]
            hands_token: Option<HandsToken>,
        }
        let metadata = serde_json::from_str::<Metadata>(record.metadata.get()).ok();
        Self {
            request_id: record.request_id,
            token: metadata
                .as_ref()
                .and_then(|metadata| metadata.tool_token.clone()),
            hands_token: metadata.and_then(|metadata| metadata.hands_token),
        }
    }
}

impl CentaurTool {
    #[cfg(test)]
    pub const fn kind(&self) -> Kind {
        self.kind
    }
}

impl Tool for CentaurTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::function(
            self.spec.name,
            self.spec.description,
            self.spec.input_schema.clone(),
        )
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        self.kind != Kind::Execute
    }

    fn execute<'life0, 'life1, 'async_trait>(
        &'life0 self,
        input: ToolInput,
        context: ToolContext<'life1>,
    ) -> Pin<Box<dyn Future<Output = ToolResult> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        let call_id = context.call_id().to_owned();
        let args = input.decode_json::<Value>();
        Box::pin(async move {
            // Read here, on nanocode's executor, where the session log lives.
            let running = match self.log.running().await {
                Ok(Some(running)) => running,
                Ok(None) => return Ok(output(Rendered::error(UNAVAILABLE))),
                Err(error) => {
                    warn!(thread_key = %self.thread_key, %error, "cannot read the running turn");
                    return Ok(output(Rendered::error(
                        "Code Mode could not load this turn's access; retry in a few seconds.",
                    )));
                }
            };
            let hand = (self.kind == Kind::Execute)
                .then(|| {
                    self.hands
                        .as_ref()
                        .and_then(|hands| hands.target_for(running.hands_token.as_ref()))
                })
                .flatten();
            let turn = Turn {
                thread_key: self.thread_key.clone(),
                request_id: running.request_id,
                token: running.token,
                hand,
            };
            let rendered = match args {
                Ok(args) => self.code_mode.run(self.kind, turn, &call_id, args).await,
                Err(error) => Rendered::error(format!(
                    "Invalid arguments for {}: {error}",
                    self.kind.name()
                )),
            };
            Ok(output(rendered))
        })
    }
}

/// A rendered result as nanocode output; an error result is a failure.
fn output(rendered: Rendered) -> ToolOutput {
    if rendered.is_error {
        ToolOutput::error(rendered.text)
    } else {
        ToolOutput::text(rendered.text)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use axum::{
        Json, Router,
        extract::State,
        http::{HeaderMap, StatusCode as AxumStatus},
        response::IntoResponse,
        routing::post,
    };
    use serde_json::json;
    use std::sync::Mutex;

    /// What a mock server saw: path, authorization, body.
    pub(crate) type Seen = Arc<Mutex<Vec<(String, String, Value)>>>;

    async fn mock(
        State((seen, path, status, reply)): State<(Seen, &'static str, u16, Value)>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> impl IntoResponse {
        let header = |name: &str| {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_owned()
        };
        seen.lock()
            .unwrap()
            .push((path.to_owned(), header("authorization"), body));
        (AxumStatus::from_u16(status).unwrap(), Json(reply))
    }

    /// A server answering `routes` (path, status, body); returns its base URL.
    pub(crate) async fn serve(routes: Vec<(&'static str, u16, Value)>, seen: &Seen) -> String {
        let mut router = Router::new();
        for (path, status, reply) in routes {
            router = router.route(
                path,
                post(mock).with_state((Arc::clone(seen), path, status, reply)),
            );
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await });
        format!("http://{address}/")
    }

    fn code_mode(executor_url: &str) -> Arc<CodeMode> {
        Arc::new(
            CodeMode::new(
                Endpoints {
                    executor_url: executor_url.trim_end_matches('/').to_owned(),
                },
                tokio::runtime::Handle::current(),
            )
            .unwrap(),
        )
    }

    /// A turn of `thread-1`, with a token when given one.
    fn turn(token: Option<(&str, i64)>) -> Turn {
        Turn {
            thread_key: "thread-1".into(),
            request_id: "exe_1".into(),
            token: token.map(|(token, expires_at)| TurnToken {
                token: token.into(),
                expires_at,
            }),
            hand: None,
        }
    }

    /// A thread whose running turn is fixed.
    struct Fixed(Option<Running>);

    impl Turns for Fixed {
        fn running(&self) -> RunningFuture<'_> {
            let running = self.0.clone();
            Box::pin(async move { Ok(running) })
        }
    }

    #[tokio::test]
    async fn forwards_the_tokens_and_renders_results() {
        let seen = Seen::default();
        let executor = serve(
            vec![
                (
                    "/v1/search",
                    200,
                    json!({"results": [{"tool": "slack"}], "catalog_revision": "r1"}),
                ),
                (
                    "/v1/load",
                    200,
                    json!({"tool": "slack", "description": "Slack", "brief": "declare const slack"}),
                ),
                (
                    "/v1/exec",
                    200,
                    json!({"ok": true, "result": {"n": 1}, "logs": ["hi"], "calls": 1, "ms": 3}),
                ),
            ],
            &seen,
        )
        .await;
        let code_mode = code_mode(&executor);

        let search = code_mode
            .call(
                Kind::Search,
                &turn(Some(("turn-token", now_secs() + 600))),
                "call-1",
                json!({"query": "slack", "limit": 3}),
            )
            .await;
        assert!(!search.is_error);
        assert!(search.text.contains("\"catalog_revision\": \"r1\""));

        let load = code_mode
            .call(
                Kind::Load,
                &turn(Some(("turn-token", now_secs() + 600))),
                "call-2",
                json!({"tool": "slack"}),
            )
            .await;
        assert_eq!(load.text, "Slack\n\ndeclare const slack");

        let exec = code_mode
            .call(
                Kind::Execute,
                &turn(Some(("turn-token", now_secs() + 600))),
                "call-3",
                json!({"code": "return 1"}),
            )
            .await;
        assert!(!exec.is_error);
        assert_eq!(exec.text, "{\n  \"n\": 1\n}\n\nlogs:\nhi");

        let seen = seen.lock().unwrap();
        assert_eq!(
            seen.iter()
                .map(|entry| entry.0.as_str())
                .collect::<Vec<_>>(),
            ["/v1/search", "/v1/load", "/v1/exec"]
        );
        for (_, authorization, _) in seen.iter() {
            assert_eq!(authorization, "Bearer turn-token");
        }
        assert_eq!(seen[0].2, json!({"query": "slack", "limit": 3}));
        assert_eq!(seen[2].2, json!({"code": "return 1", "cell_id": "call-3"}));
    }

    #[tokio::test]
    async fn maps_failures_to_error_results() {
        let seen = Seen::default();
        let executor = serve(
            vec![
                (
                    "/v1/search",
                    503,
                    json!({"error": "busy", "retryable": true}),
                ),
                ("/v1/load", 404, json!({"error": "unknown tool"})),
                (
                    "/v1/exec",
                    200,
                    json!({"ok": false, "error": {"message": "boom", "tool": "slack.post"}, "logs": []}),
                ),
            ],
            &seen,
        )
        .await;
        let code_mode = code_mode(&executor);

        let busy = code_mode
            .call(
                Kind::Search,
                &turn(Some(("t", now_secs() + 600))),
                "c",
                json!({"query": "x"}),
            )
            .await;
        assert!(busy.is_error);
        assert_eq!(busy.text, BUSY);

        let unknown = code_mode
            .call(
                Kind::Load,
                &turn(Some(("t", now_secs() + 600))),
                "c",
                json!({"tool": "nope"}),
            )
            .await;
        assert_eq!(unknown, tools::render_unknown_tool("nope"));

        let failed = code_mode
            .call(
                Kind::Execute,
                &turn(Some(("t", now_secs() + 600))),
                "c",
                json!({"code": "throw 1"}),
            )
            .await;
        assert!(failed.is_error);
        assert_eq!(failed.text, "boom\n\ntool: slack.post");

        let invalid = code_mode
            .call(
                Kind::Execute,
                &turn(Some(("t", now_secs() + 600))),
                "c",
                json!({"source": "x"}),
            )
            .await;
        assert!(invalid.is_error);
        assert!(
            invalid
                .text
                .starts_with("Invalid arguments for centaur_execute")
        );

        assert!(!output(failed).success, "an error result is a failure");
    }

    #[tokio::test]
    async fn a_refused_turn_token_reads_as_expired() {
        let seen = Seen::default();
        let server = serve(
            vec![(
                "/v1/exec",
                401,
                json!({"error": "invalid or expired turn token"}),
            )],
            &seen,
        )
        .await;
        let code_mode = code_mode(&server);
        let refused = code_mode
            .call(
                Kind::Execute,
                &turn(Some(("t", now_secs() + 600))),
                "c",
                json!({"code": "1"}),
            )
            .await;
        assert!(refused.is_error);
        assert_eq!(refused.text, EXPIRED);
    }

    #[tokio::test]
    async fn a_thread_without_a_live_token_gets_no_calls() {
        let seen = Seen::default();
        let server = serve(
            vec![
                ("/v1/search", 200, json!({})),
                ("/v1/load", 200, json!({})),
                ("/v1/exec", 200, json!({"ok": true})),
            ],
            &seen,
        )
        .await;

        let none = code_mode(&server);
        let missing = none
            .call(Kind::Execute, &turn(None), "c", json!({"code": "1"}))
            .await;
        assert!(missing.is_error);
        assert_eq!(missing.text, UNAVAILABLE);

        let expired = code_mode(&server);
        let late = expired
            .call(
                Kind::Execute,
                &turn(Some(("old", now_secs() - 1))),
                "c",
                json!({"code": "1"}),
            )
            .await;
        assert!(late.is_error);
        assert_eq!(late.text, EXPIRED);

        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn unreachable_services_and_oversized_answers_are_errors() {
        let seen = Seen::default();
        let huge = Value::String("x".repeat(MAX_RESPONSE_BYTES + 1));
        let server = serve(
            vec![
                ("/v1/search", 200, huge),
                ("/v1/exec", 200, json!({"ok": true})),
            ],
            &seen,
        )
        .await;
        let live = code_mode(&server);
        let large = live
            .call(
                Kind::Search,
                &turn(Some(("t", now_secs() + 60))),
                "c",
                json!({"query": "x"}),
            )
            .await;
        assert!(large.is_error);
        assert!(large.text.contains("larger than 24 MiB"), "{}", large.text);
        let down = code_mode("http://127.0.0.1:1")
            .call(
                Kind::Execute,
                &turn(Some(("t", now_secs() + 60))),
                "c",
                json!({"code": "1"}),
            )
            .await;
        assert!(down.is_error);
        assert!(
            down.text.starts_with("Code Mode is unreachable"),
            "{}",
            down.text
        );
        assert!(!down.text.contains("127.0.0.1"), "{}", down.text);
    }

    /// The tools run on nanocode's executor; the HTTP call runs on tokio.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_tool_runs_from_the_nanocode_executor() {
        let seen = Seen::default();
        let server = serve(
            vec![(
                "/v1/exec",
                200,
                json!({"ok": true, "result": 7, "logs": []}),
            )],
            &seen,
        )
        .await;
        let code_mode = code_mode(&server);
        let running: Arc<dyn Turns> = Arc::new(Fixed(Some(Running {
            request_id: "exe_1".into(),
            token: Some(TurnToken {
                token: "t".into(),
                expires_at: now_secs() + 60,
            }),
            hands_token: None,
        })));
        let output = execute_on_nanocode(&code_mode, running, "return 7").await;
        assert!(output.success);
        assert_eq!(output.output.structured_result(), json!("7"));
        assert_eq!(seen.lock().unwrap()[0].2["cell_id"], "call-9");
    }

    /// Runs `centaur_execute` the way nanocode does, on its own executor.
    async fn execute_on_nanocode(
        code_mode: &Arc<CodeMode>,
        turns: Arc<dyn Turns>,
        code: &str,
    ) -> ToolOutput {
        let tools = code_mode.tools("thread-1", &turns, None);
        let input =
            ToolInput::Function(serde_json::value::to_raw_value(&json!({ "code": code })).unwrap());
        let (sender, receiver) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let runtime = nanocode_executor::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let execute = tools
                .into_iter()
                .find(|tool| tool.kind() == Kind::Execute)
                .unwrap();
            let output = runtime.block_on(async move {
                let context = ToolContext::new("luna", "session-1", "call-9", &[], usize::MAX);
                execute.execute(input, context).await.unwrap()
            });
            let _ = sender.send(output);
        });
        receiver.await.unwrap()
    }

    /// Without a running turn, or when the running turn has no token, a call
    /// never reaches the executor: no other turn's token stands in.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_call_uses_only_the_running_turns_own_token() {
        let seen = Seen::default();
        let server = serve(vec![("/v1/exec", 200, json!({"ok": true}))], &seen).await;
        let code_mode = code_mode(&server);
        for turns in [
            Fixed(None),
            Fixed(Some(Running {
                request_id: "exe_2".into(),
                token: None,
                hands_token: None,
            })),
        ] {
            let output = execute_on_nanocode(&code_mode, Arc::new(turns), "1").await;
            assert!(!output.success);
            assert_eq!(output.output.structured_result(), json!(UNAVAILABLE));
        }
        assert!(seen.lock().unwrap().is_empty());
    }

    #[test]
    fn the_session_log_journals_only_cells() {
        use nanocode::turnlog::{MemoryLog, Policy};
        let runtime = nanocode_executor::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let policy = Policy {
                effects: effects(),
                ..Policy::default()
            };
            let session_id = uuid::Uuid::now_v7().to_string();
            let parts = nanocode::turnlog(Arc::new(MemoryLog::new()), &session_id, policy)
                .await
                .unwrap();
            assert_eq!(parts.gate.effect(tools::SEARCH), EffectClass::None);
            assert_eq!(parts.gate.effect(tools::LOAD), EffectClass::None);
            assert_eq!(parts.gate.effect(tools::EXECUTE), EffectClass::External);
            assert!(parts.gate.effect(tools::EXECUTE).needs_row());
            assert!(!parts.gate.effect(tools::SEARCH).needs_row());
            // The first store in the process starts nanocode's shared store
            // runtime from a task on this runtime. Wait for the store to answer
            // so that task runs before this runtime drops; otherwise later
            // stores in this test binary report "shared durability store
            // stopped".
            assert!(parts.store.summary(&session_id).await.unwrap().is_none());
        });
    }

    #[test]
    fn code_mode_must_be_fully_configured() {
        let (_, public) = keys::pair();
        let all = |name: &str| {
            Some(match name {
                TOKEN_PUBLIC_KEY_ENV => public.clone(),
                EXECUTOR_URL_ENV => "http://executor:8080/".to_owned(),
                _ => return None,
            })
        };
        let setup = Setup::from_lookup(all).unwrap();
        assert_eq!(setup.endpoints.executor_url, "http://executor:8080");

        let error = |lookup: &dyn Fn(&str) -> Option<String>| {
            Setup::from_lookup(lookup).err().unwrap().to_string()
        };
        assert_eq!(
            error(&|name| (name == TOKEN_PUBLIC_KEY_ENV).then(|| public.clone())),
            format!("Code Mode is required; set {EXECUTOR_URL_ENV}")
        );
        assert_eq!(
            error(&|name| (name == EXECUTOR_URL_ENV).then(|| all(name)).flatten()),
            format!("Code Mode is required; set {TOKEN_PUBLIC_KEY_ENV}")
        );
        assert_eq!(
            error(&|_| Some(" ".to_owned())),
            format!("Code Mode is required; set {TOKEN_PUBLIC_KEY_ENV} and {EXECUTOR_URL_ENV}")
        );
        assert!(
            error(&|name| match name {
                TOKEN_PUBLIC_KEY_ENV => Some("junk".to_owned()),
                _ => all(name),
            })
            .starts_with(TOKEN_PUBLIC_KEY_ENV)
        );
    }

    #[tokio::test]
    async fn execute_attaches_hand_only_when_cached_and_principal_matches() {
        use axum::{Router, routing::get};

        let hand_app = Router::new().route(
            "/tools",
            get(|| async {
                Json(json!([{"name": "exec_command", "description": "run", "input_schema": {}}]))
            }),
        );
        let hand_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hand_addr = hand_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(hand_listener, hand_app).await;
        });

        let api_seen = crate::hands::tests::Seen::default();
        let api_addr = crate::hands::tests::fake_api(
            Some(json!({
                "lease_id": "hls_cm",
                "hand_id": "hnd_cm",
                "size": "default",
                "principal": "prn_ok",
                "url": format!("http://{hand_addr}"),
                "token": "hand-tok",
                "expires_at": "2099-01-01T00:00:00Z"
            })),
            200,
            api_seen,
        )
        .await;

        let exec_seen = Seen::default();
        let executor = serve(
            vec![(EXEC_PATH, 200, json!({"ok": true, "result": 1, "logs": []}))],
            &exec_seen,
        )
        .await;
        let code_mode = code_mode(&executor);
        let hands = Arc::new(
            crate::hands::Hands::new(
                &format!("http://{api_addr}"),
                tokio::runtime::Handle::current(),
            )
            .unwrap(),
        );

        let running_state = Arc::new(Mutex::new(Some(Running {
            request_id: "exe_1".into(),
            token: Some(TurnToken {
                token: "cm-tok".into(),
                expires_at: now_secs() + 600,
            }),
            hands_token: Some(HandsToken {
                token: "h-tok".into(),
                expires_at: now_secs() + 600,
                principal: "prn_ok".into(),
            }),
        })));

        struct MutableTurns(Arc<Mutex<Option<Running>>>);
        impl Turns for MutableTurns {
            fn running(&self) -> RunningFuture<'_> {
                let value = self.0.lock().unwrap().clone();
                Box::pin(async move { Ok(value) })
            }
        }
        let log: Arc<dyn Turns> = Arc::new(MutableTurns(Arc::clone(&running_state)));
        let thread_hands = hands.thread("thread-1", Arc::clone(&log));
        let checkout = thread_hands.tool();
        let exec_tool = code_mode
            .tools("thread-1", &log, Some(Arc::clone(&thread_hands)))
            .into_iter()
            .find(|tool| tool.kind() == Kind::Execute)
            .unwrap();

        async fn call_exec(tool: &CentaurTool) {
            let input = ToolInput::Function(
                serde_json::value::to_raw_value(&json!({"code": "1"})).unwrap(),
            );
            let ctx = ToolContext::new("", "sess", "call-1", &[], usize::MAX);
            tool.execute(input, ctx).await.unwrap();
        }

        // Before checkout: ExecRequest has no `hand`.
        call_exec(&exec_tool).await;
        assert!(exec_seen.lock().unwrap()[0].2.get("hand").is_none());

        // Check out hand.
        let checkout_in = ToolInput::Function(serde_json::value::to_raw_value(&json!({})).unwrap());
        let ctx = ToolContext::new("", "sess", "call-co", &[], usize::MAX);
        assert!(checkout.execute(checkout_in, ctx).await.unwrap().success);

        // After checkout with matching principal: ExecRequest carries `hand`.
        call_exec(&exec_tool).await;
        let attached = exec_seen.lock().unwrap()[1].2["hand"].clone();
        assert_eq!(attached["url"], format!("http://{hand_addr}"));
        assert_eq!(attached["token"], "hand-tok");

        // Different principal on next turn: ExecRequest omits `hand`.
        running_state
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .hands_token
            .as_mut()
            .unwrap()
            .principal = "prn_other".into();
        call_exec(&exec_tool).await;
        assert!(exec_seen.lock().unwrap()[2].2.get("hand").is_none());
    }

    /// Ed25519 test keys, as PEM.
    pub(crate) mod keys {
        use aws_lc_rs::{
            encoding::AsDer,
            signature::{Ed25519KeyPair, KeyPair},
        };
        use base64::Engine as _;

        fn pem(label: &str, der: &[u8]) -> String {
            let encoded = base64::engine::general_purpose::STANDARD.encode(der);
            let lines = encoded
                .as_bytes()
                .chunks(64)
                .map(|line| std::str::from_utf8(line).unwrap())
                .collect::<Vec<_>>()
                .join("\n");
            format!("-----BEGIN {label}-----\n{lines}\n-----END {label}-----\n")
        }

        /// A fresh (private PEM, public PEM) pair.
        pub(crate) fn pair() -> (String, String) {
            let pkcs8 =
                Ed25519KeyPair::generate_pkcs8(&aws_lc_rs::rand::SystemRandom::new()).unwrap();
            let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
            let spki = pair.public_key().as_der().unwrap();
            (
                pem("PRIVATE KEY", pkcs8.as_ref()),
                pem("PUBLIC KEY", spki.as_ref()),
            )
        }
    }
}
