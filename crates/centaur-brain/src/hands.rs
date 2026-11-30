//! Hands: a Linux machine a nanocode conversation checks out on demand and
//! drives from `centaur_execute` Code Mode cells via `tools.hand.*`.
//!
//! A hand is a pod from api-rs's warm pool, leased to one thread and bound
//! once to the thread's principal. `centaur_hand_checkout` leases the thread's
//! hand through api-rs, verifies it answers `GET /tools`, and caches the lease
//! in memory on the thread. Each `centaur_execute` cell attaches the cached
//! hand when the running turn's hands token is live and matches the lease's
//! principal, and touches the lease at most once a minute without delaying the
//! cell.

use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use centaur_codemode_protocol::wire::HandTarget;
use nanocode::{
    tool_contract::{Tool, ToolContext, ToolDefinition, ToolInput, ToolOutput, ToolResult},
    turnlog::{EffectClass, Effects},
};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::{
    codemode::{self, AbortOnDrop, HandsToken, Turns},
    http::{self, Reply},
};

/// The api-rs base URL; hands are off when unset.
pub const URL_ENV: &str = "CENTAUR_HANDS_URL";
pub const CHECKOUT: &str = "centaur_hand_checkout";

/// Long enough for a pool miss, which may create and wait for a hand.
const LEASE_TIMEOUT: Duration = Duration::from_secs(120);
const TOOLS_TIMEOUT: Duration = Duration::from_secs(15);
const TOUCH_TIMEOUT: Duration = Duration::from_secs(30);
/// Extend a cached lease at most once a minute.
const TOUCH_INTERVAL: Duration = Duration::from_secs(60);

const LEASE_SERVICE: http::Service = http::Service {
    name: "The hand service",
    max_response_bytes: 1024 * 1024,
    too_large: "The hand service's answer is larger than 1 MiB.",
};
const HAND_SERVICE: http::Service = http::Service {
    name: "The hand",
    max_response_bytes: 1024 * 1024,
    too_large: "The hand's answer is larger than 1 MiB.",
};

const LEASES_PATH: &str = "/api/hands/leases";

pub const UNAVAILABLE: &str = "Hands are not available for this turn.";
pub const EXPIRED: &str = "This turn's hand access expired, so no hand was checked out.";
pub const NOT_READY: &str = "No hand is ready right now; try again in a few seconds.";

pub const INSTRUCTIONS: &str = "Hands: when a task needs a Linux machine (shell, files, git, builds), call `centaur_hand_checkout` once per conversation. Then call `tools.hand.exec_command`, `tools.hand.write_stdin`, and `tools.hand.apply_patch` from `centaur_execute` cells, chaining multiple calls per cell (and mixing in connectors when useful). The hand keeps its files and running processes across turns and is deleted after 72 hours without use. If a cell fails because no hand is attached (for example after a restart), call `centaur_hand_checkout` again to reconnect to the same hand. For builds, tests, or any command that may take more than ~1 minute, pass `yield_time_ms` (e.g. `30000`) to `tools.hand.exec_command` so it returns a session id while the process keeps running, then poll with `tools.hand.write_stdin({ session_id, chars: \"\", yield_time_ms: 30000 })` in the same or later cells until it exits; never block a single call for minutes.";

type Error = Box<dyn std::error::Error + Send + Sync>;

/// How the session log treats the hand tool. Checkout acts on the pool, whose
/// effects a crash cannot take back, so its call is committed before it runs
/// and an interrupted call is recorded as unknown. Checking out again is
/// always safe: it returns the thread's live hand.
pub fn effects() -> Effects {
    codemode::effects().declare(CHECKOUT, EffectClass::External)
}

/// The brain's hand configuration, from its environment.
pub fn from_env() -> Result<Option<Arc<Hands>>, Error> {
    let Some(base_url) = settings(|name| std::env::var(name).ok()) else {
        return Ok(None);
    };
    Ok(Some(Arc::new(Hands::new(
        &base_url,
        tokio::runtime::Handle::current(),
    )?)))
}

fn settings(lookup: impl Fn(&str) -> Option<String>) -> Option<String> {
    lookup(URL_ENV)
        .filter(|value| !value.trim().is_empty())
        .map(|value| value.trim_end_matches('/').to_owned())
}

/// The lease API client shared by every thread.
pub struct Hands {
    base_url: String,
    client: reqwest::Client,
    runtime: tokio::runtime::Handle,
}

impl Hands {
    pub fn new(base_url: &str, runtime: tokio::runtime::Handle) -> Result<Self, reqwest::Error> {
        // In-cluster calls: never through an ambient egress proxy.
        let client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_owned(),
            client,
            runtime,
        })
    }

    /// Per-thread hand state.
    pub fn thread(self: &Arc<Self>, thread_key: &str, log: Arc<dyn Turns>) -> Arc<ThreadHands> {
        Arc::new(ThreadHands {
            hands: Arc::clone(self),
            thread_key: thread_key.to_owned(),
            log,
            cached: Mutex::new(None),
            touch_interval: TOUCH_INTERVAL,
        })
    }
}

/// Which hand size to lease. A size applies when a new hand is created; the
/// thread's existing hand keeps its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Size {
    Default,
    Large,
}

impl Size {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Large => "large",
        }
    }
}

/// A live lease from api-rs. `token` is the hand's bearer and is never logged
/// or returned to the model.
#[derive(Clone, Deserialize)]
struct Lease {
    lease_id: String,
    hand_id: String,
    principal: String,
    url: String,
    token: String,
    #[serde(default)]
    size: Option<Size>,
    #[serde(default)]
    expires_at: Option<String>,
}

#[derive(Serialize)]
struct LeaseRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<Size>,
}

#[derive(Deserialize)]
struct ToolDescriptor {
    name: String,
}

#[derive(Deserialize)]
struct Touched {
    expires_at: String,
}

struct CachedLease {
    lease_id: String,
    principal: String,
    url: String,
    token: String,
    expires_at: Option<String>,
    touched: Instant,
}

/// One thread's cached hand lease.
pub struct ThreadHands {
    hands: Arc<Hands>,
    thread_key: String,
    log: Arc<dyn Turns>,
    cached: Mutex<Option<CachedLease>>,
    touch_interval: Duration,
}

impl ThreadHands {
    /// The `centaur_hand_checkout` tool, registered direct-only on the thread.
    pub fn tool(self: &Arc<Self>) -> CheckoutTool {
        CheckoutTool {
            thread: Arc::clone(self),
        }
    }

    /// Return the hand target to attach to a `centaur_execute` cell when the
    /// thread has a cached lease and `hands_token` is live for the same
    /// principal. Extends the lease at most once per `touch_interval` in the
    /// background without delaying the cell.
    pub fn target_for(self: &Arc<Self>, hands_token: Option<&HandsToken>) -> Option<HandTarget> {
        let token = hands_token.filter(|token| token.live())?;
        let (target, touch_lease_id) = {
            let mut guard = self.cached.lock().expect("hand cache lock");
            let cached = guard.as_mut()?;
            if cached.principal != token.principal {
                return None;
            }
            let target = HandTarget {
                url: cached.url.clone(),
                token: cached.token.clone(),
            };
            let touch_lease_id = if cached.touched.elapsed() >= self.touch_interval {
                cached.touched = Instant::now();
                Some(cached.lease_id.clone())
            } else {
                None
            };
            (target, touch_lease_id)
        };
        if let Some(lease_id) = touch_lease_id {
            let this = Arc::clone(self);
            let bearer = token.token.clone();
            self.hands.runtime.spawn(async move {
                this.touch(&lease_id, &bearer).await;
            });
        }
        Some(target)
    }

    async fn checkout(self: &Arc<Self>, size: Option<Size>, token: &HandsToken) -> ToolOutput {
        let lease = match self.lease(size, &token.token).await {
            Ok(lease) => lease,
            Err(message) => return ToolOutput::error(message),
        };
        if lease.principal != token.principal {
            warn!(
                thread_key = %self.thread_key,
                hand_id = %lease.hand_id,
                lease_id = %lease.lease_id,
                lease_principal = %lease.principal,
                token_principal = %token.principal,
                "refusing hand lease bound to another principal"
            );
            return ToolOutput::error(
                "The hand service returned a lease for another principal; refusing to use it.",
            );
        }
        let base_url = lease.url.trim_end_matches('/').to_owned();
        if !base_url.starts_with("http://") && !base_url.starts_with("https://") {
            return ToolOutput::error("The hand lease returned an unsupported hand URL.");
        }
        let tool_names = match self.verify_hand(&base_url, &lease.token).await {
            Ok(names) => names,
            Err(message) => return ToolOutput::error(message),
        };
        {
            let mut guard = self.cached.lock().expect("hand cache lock");
            *guard = Some(CachedLease {
                lease_id: lease.lease_id.clone(),
                principal: lease.principal.clone(),
                url: base_url,
                token: lease.token.clone(),
                expires_at: lease.expires_at.clone(),
                touched: Instant::now(),
            });
        }
        info!(
            thread_key = %self.thread_key,
            hand_id = %lease.hand_id,
            lease_id = %lease.lease_id,
            principal = %lease.principal,
            tools = tool_names.len(),
            "hand checked out"
        );
        ToolOutput::text(format_checkout(&lease, &tool_names))
    }

    async fn lease(&self, size: Option<Size>, bearer: &str) -> Result<Lease, String> {
        let url = format!("{}{LEASES_PATH}", self.hands.base_url);
        let body = LeaseRequest { size };
        let reply = http::post_json(
            &self.hands.client,
            &LEASE_SERVICE,
            &url,
            bearer,
            &body,
            LEASE_TIMEOUT,
        )
        .await?;
        match reply {
            Reply::Ok(value) => serde_json::from_value(value)
                .map_err(|error| format!("The hand service answered an unreadable lease: {error}")),
            Reply::Status(StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN, _) => {
                Err(UNAVAILABLE.to_owned())
            }
            Reply::Status(StatusCode::SERVICE_UNAVAILABLE, message) => Err(if message.is_empty() {
                NOT_READY.to_owned()
            } else {
                message
            }),
            Reply::Status(status, message) => Err(if message.is_empty() {
                format!("Checking out a hand failed (HTTP {}).", status.as_u16())
            } else {
                format!("Checking out a hand failed: {message}")
            }),
        }
    }

    /// Call `GET /tools` on the hand directly to verify it answers and learn
    /// its advertised tool names.
    async fn verify_hand(&self, base_url: &str, hand_token: &str) -> Result<Vec<String>, String> {
        let url = format!("{base_url}/tools");
        let reply = http::get_json(
            &self.hands.client,
            &HAND_SERVICE,
            &url,
            hand_token,
            TOOLS_TIMEOUT,
        )
        .await?;
        match reply {
            Reply::Ok(value) => {
                let descriptors: Vec<ToolDescriptor> =
                    serde_json::from_value(value).map_err(|error| {
                        format!("The hand answered an unreadable tool list: {error}")
                    })?;
                Ok(descriptors.into_iter().map(|d| d.name).collect())
            }
            Reply::Status(StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN, _) => {
                Err("The hand rejected the lease token.".to_owned())
            }
            Reply::Status(status, message) => Err(if message.is_empty() {
                format!(
                    "The hand failed readiness check (HTTP {}).",
                    status.as_u16()
                )
            } else {
                format!("The hand failed readiness check: {message}")
            }),
        }
    }

    async fn touch(&self, lease_id: &str, bearer: &str) {
        let url = format!(
            "{}{LEASES_PATH}/{}/touch",
            self.hands.base_url,
            urlencoding::encode(lease_id)
        );
        let reply = http::post_json(
            &self.hands.client,
            &LEASE_SERVICE,
            &url,
            bearer,
            &json!({}),
            TOUCH_TIMEOUT,
        )
        .await;
        match reply {
            Ok(Reply::Ok(value)) => {
                if let Ok(touched) = serde_json::from_value::<Touched>(value) {
                    let mut guard = self.cached.lock().expect("hand cache lock");
                    if let Some(cached) = guard.as_mut()
                        && cached.lease_id == lease_id
                    {
                        cached.expires_at = Some(touched.expires_at);
                    }
                }
            }
            Ok(Reply::Status(StatusCode::NOT_FOUND, _)) => {
                warn!(
                    thread_key = %self.thread_key,
                    lease_id,
                    "hand lease expired; clearing cached lease"
                );
                let mut guard = self.cached.lock().expect("hand cache lock");
                if guard
                    .as_ref()
                    .is_some_and(|cached| cached.lease_id == lease_id)
                {
                    *guard = None;
                }
            }
            Ok(Reply::Status(status, message)) => {
                warn!(
                    thread_key = %self.thread_key,
                    lease_id,
                    status = status.as_u16(),
                    %message,
                    "extending hand lease failed"
                );
            }
            Err(error) => {
                warn!(
                    thread_key = %self.thread_key,
                    lease_id,
                    %error,
                    "extending hand lease failed"
                );
            }
        }
    }
}

fn format_checkout(lease: &Lease, tool_names: &[String]) -> String {
    let mut details = Vec::new();
    if let Some(size) = lease.size {
        details.push(format!("size: {}", size.as_str()));
    }
    if let Some(expires_at) = lease.expires_at.as_deref() {
        details.push(format!("expires: {expires_at}"));
    }
    let meta = if details.is_empty() {
        String::new()
    } else {
        format!(" ({})", details.join(", "))
    };
    let tools = if tool_names.is_empty() {
        String::new()
    } else {
        format!(" Available tools: {}.", tool_names.join(", "))
    };
    format!(
        "Hand `{}` is ready{meta}. Call its tools from `centaur_execute` cells via `tools.hand.<name>(...)`.{tools}",
        lease.hand_id
    )
}

pub struct CheckoutTool {
    thread: Arc<ThreadHands>,
}

impl Tool for CheckoutTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::function(
            CHECKOUT,
            "Check out a Linux machine (hand) for this conversation, or reconnect to its existing live hand. Once checked out, call tools.hand.<name>(...) from centaur_execute cells.",
            json!({
                "type": "object",
                "properties": {
                    "size": {
                        "type": "string",
                        "enum": ["default", "large"],
                        "description": "Machine size when creating a new hand. Ignored if this conversation already has a live hand."
                    }
                },
                "additionalProperties": false
            }),
        )
    }

    fn execute<'life0, 'life1, 'async_trait>(
        &'life0 self,
        input: ToolInput,
        _context: ToolContext<'life1>,
    ) -> Pin<Box<dyn Future<Output = ToolResult> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            #[derive(Default, Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Args {
                #[serde(default)]
                size: Option<Size>,
            }
            let args: Value = match input.function_json() {
                Ok(raw) => match serde_json::from_str(raw.get()) {
                    Ok(value) => value,
                    Err(error) => {
                        return Ok(ToolOutput::error(format!(
                            "Invalid arguments for {CHECKOUT}: {error}"
                        )));
                    }
                },
                Err(error) => {
                    return Ok(ToolOutput::error(format!(
                        "Invalid arguments for {CHECKOUT}: {error}"
                    )));
                }
            };
            let Args { size } = match serde_json::from_value(args) {
                Ok(args) => args,
                Err(error) => {
                    return Ok(ToolOutput::error(format!(
                        "Invalid arguments for {CHECKOUT}: {error}"
                    )));
                }
            };
            let running = match self.thread.log.running().await {
                Ok(Some(running)) => running,
                Ok(None) => return Ok(ToolOutput::error(UNAVAILABLE)),
                Err(error) => {
                    return Ok(ToolOutput::error(format!(
                        "Could not read the running turn: {error}"
                    )));
                }
            };
            let Some(token) = running.hands_token else {
                return Ok(ToolOutput::error(UNAVAILABLE));
            };
            if !token.live() {
                return Ok(ToolOutput::error(EXPIRED));
            }
            let thread = Arc::clone(&self.thread);
            let task = self
                .thread
                .hands
                .runtime
                .spawn(async move { thread.checkout(size, &token).await });
            match AbortOnDrop(task).await {
                Ok(output) => Ok(output),
                Err(error) => Ok(ToolOutput::error(format!(
                    "Checking out a hand did not finish: {error}"
                ))),
            }
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::net::SocketAddr;

    use axum::{
        Json, Router,
        extract::{Path, State},
        http::{HeaderMap, header::AUTHORIZATION},
        routing::{get, post},
    };

    use crate::codemode::Running;

    pub(crate) type Seen = Arc<Mutex<Vec<(String, Option<String>, Option<Value>)>>>;

    struct FixedTurns(Option<Running>);

    impl Turns for FixedTurns {
        fn running(
            &self,
        ) -> Pin<Box<dyn Future<Output = Result<Option<Running>, String>> + Send + '_>> {
            let running = self.0.clone();
            Box::pin(async move { Ok(running) })
        }
    }

    pub(crate) async fn fake_api(
        lease: Option<Value>,
        touch_status: u16,
        seen: Seen,
    ) -> SocketAddr {
        #[derive(Clone)]
        struct ApiState {
            lease: Option<Value>,
            touch_status: u16,
            seen: Seen,
        }
        let state = ApiState {
            lease,
            touch_status,
            seen,
        };
        let app =
            Router::new()
                .route(
                    "/api/hands/leases",
                    post(
                        |State(state): State<ApiState>,
                         headers: HeaderMap,
                         Json(body): Json<Value>| async move {
                            let auth = headers
                                .get(AUTHORIZATION)
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_owned);
                            state
                                .seen
                                .lock()
                                .unwrap()
                                .push(("lease".into(), auth, Some(body)));
                            match state.lease {
                                Some(lease) => (StatusCode::OK, Json(lease)),
                                None => (
                                    StatusCode::SERVICE_UNAVAILABLE,
                                    Json(json!({"error": "pool empty"})),
                                ),
                            }
                        },
                    ),
                )
                .route(
                    "/api/hands/leases/{id}/touch",
                    post(
                        |State(state): State<ApiState>,
                         Path(id): Path<String>,
                         headers: HeaderMap| async move {
                            let auth = headers
                                .get(AUTHORIZATION)
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_owned);
                            state
                                .seen
                                .lock()
                                .unwrap()
                                .push((format!("touch:{id}"), auth, None));
                            let status = StatusCode::from_u16(state.touch_status)
                                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                            if status.is_success() {
                                (status, Json(json!({"expires_at": "2099-01-01T00:00:00Z"})))
                            } else {
                                (status, Json(json!({"error": "gone"})))
                            }
                        },
                    ),
                )
                .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    }

    async fn fake_hand(expected_token: &str, status: StatusCode, tools: Value) -> SocketAddr {
        let expected = format!("Bearer {expected_token}");
        let app = Router::new().route(
            "/tools",
            get(move |headers: HeaderMap| {
                let expected = expected.clone();
                let tools = tools.clone();
                async move {
                    let auth = headers
                        .get(AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default();
                    if auth != expected {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({"error": "unauthorized"})),
                        );
                    }
                    (status, Json(tools))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    }

    fn now_secs() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    fn hands_token(principal: &str, expires_at: i64) -> HandsToken {
        HandsToken {
            token: format!("tok-{principal}"),
            expires_at,
            principal: principal.to_owned(),
        }
    }

    #[tokio::test]
    async fn checkout_verifies_hand_caches_lease_and_gates_target_by_principal_and_expiry() {
        let hand_addr = fake_hand(
            "hand-secret",
            StatusCode::OK,
            json!([
                {"name": "apply_patch", "description": "patch", "input_schema": {}},
                {"name": "exec_command", "description": "exec", "input_schema": {}},
                {"name": "write_stdin", "description": "stdin", "input_schema": {}},
            ]),
        )
        .await;
        let seen = Seen::default();
        let api_addr = fake_api(
            Some(json!({
                "lease_id": "hls_1",
                "hand_id": "hnd_1",
                "size": "default",
                "principal": "prn_a",
                "url": format!("http://{hand_addr}"),
                "token": "hand-secret",
                "expires_at": "2099-01-01T00:00:00Z"
            })),
            200,
            seen.clone(),
        )
        .await;

        let hands = Arc::new(
            Hands::new(
                &format!("http://{api_addr}"),
                tokio::runtime::Handle::current(),
            )
            .unwrap(),
        );
        let token = hands_token("prn_a", now_secs() + 600);
        let log: Arc<dyn Turns> = Arc::new(FixedTurns(Some(Running {
            request_id: "exe_1".into(),
            token: None,
            hands_token: Some(token.clone()),
        })));
        let thread = hands.thread("slack:T:C:1", log);

        // Before checkout, no hand target is attached.
        assert!(thread.target_for(Some(&token)).is_none());

        let out = thread.checkout(None, &token).await;
        assert!(out.success);
        let text = match out.output {
            nanocode::tool_contract::ToolOutputBody::Text(text) => text,
            _ => panic!("expected text output"),
        };
        assert!(text.contains("hnd_1"), "{text}");
        assert!(text.contains("exec_command"), "{text}");
        assert!(text.contains("apply_patch"), "{text}");
        assert!(!text.contains("hand-secret"), "never leak hand token");

        // Matching live token gets the hand target.
        let target = thread.target_for(Some(&token)).expect("cached hand");
        assert_eq!(target.url, format!("http://{hand_addr}"));
        assert_eq!(target.token, "hand-secret");

        // Missing, expired, or different-principal token gets no hand.
        assert!(thread.target_for(None).is_none());
        assert!(
            thread
                .target_for(Some(&hands_token("prn_a", now_secs() - 10)))
                .is_none()
        );
        assert!(
            thread
                .target_for(Some(&hands_token("prn_b", now_secs() + 600)))
                .is_none()
        );
    }

    #[tokio::test]
    async fn touch_is_throttled_and_404_clears_cached_lease() {
        let hand_addr = fake_hand("hand-secret", StatusCode::OK, json!([])).await;
        let seen = Seen::default();
        let api_addr = fake_api(
            Some(json!({
                "lease_id": "hls_gone",
                "hand_id": "hnd_gone",
                "size": "default",
                "principal": "prn_a",
                "url": format!("http://{hand_addr}"),
                "token": "hand-secret",
                "expires_at": "2099-01-01T00:00:00Z"
            })),
            404,
            seen.clone(),
        )
        .await;

        let hands = Arc::new(
            Hands::new(
                &format!("http://{api_addr}"),
                tokio::runtime::Handle::current(),
            )
            .unwrap(),
        );
        let token = hands_token("prn_a", now_secs() + 600);
        let thread = Arc::new(ThreadHands {
            hands,
            thread_key: "slack:T:C:2".into(),
            log: Arc::new(FixedTurns(None)),
            cached: Mutex::new(None),
            touch_interval: Duration::from_millis(20),
        });

        let out = thread.checkout(None, &token).await;
        assert!(out.success);

        // Immediately after checkout, touch is throttled.
        assert!(thread.target_for(Some(&token)).is_some());
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert!(
            !seen
                .lock()
                .unwrap()
                .iter()
                .any(|(k, _, _)| k.starts_with("touch:")),
            "should not touch before interval"
        );

        // After the interval, target_for triggers a detached touch; 404 clears the cache.
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(thread.target_for(Some(&token)).is_some());
        for _ in 0..40 {
            if thread.target_for(Some(&token)).is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            thread.target_for(Some(&token)).is_none(),
            "404 from touch must clear cached lease"
        );
        assert_eq!(
            seen.lock()
                .unwrap()
                .iter()
                .filter(|(k, _, _)| k == "touch:hls_gone")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn checkout_does_not_cache_when_hand_tools_check_fails() {
        let hand_addr = fake_hand("different-token", StatusCode::OK, json!([])).await;
        let seen = Seen::default();
        let api_addr = fake_api(
            Some(json!({
                "lease_id": "hls_bad",
                "hand_id": "hnd_bad",
                "size": "default",
                "principal": "prn_a",
                "url": format!("http://{hand_addr}"),
                "token": "hand-secret",
                "expires_at": "2099-01-01T00:00:00Z"
            })),
            200,
            seen,
        )
        .await;

        let hands = Arc::new(
            Hands::new(
                &format!("http://{api_addr}"),
                tokio::runtime::Handle::current(),
            )
            .unwrap(),
        );
        let token = hands_token("prn_a", now_secs() + 600);
        let thread = hands.thread("slack:T:C:3", Arc::new(FixedTurns(None)));

        let out = thread.checkout(None, &token).await;
        assert!(!out.success);
        assert!(thread.target_for(Some(&token)).is_none());
    }

    #[tokio::test]
    async fn checkout_refuses_lease_for_another_principal_without_caching() {
        let hand_addr = fake_hand("hand-secret", StatusCode::OK, json!([])).await;
        let seen = Seen::default();
        let api_addr = fake_api(
            Some(json!({
                "lease_id": "hls_wrong_prn",
                "hand_id": "hnd_wrong_prn",
                "size": "default",
                "principal": "prn_other",
                "url": format!("http://{hand_addr}"),
                "token": "hand-secret",
                "expires_at": "2099-01-01T00:00:00Z"
            })),
            200,
            seen,
        )
        .await;

        let hands = Arc::new(
            Hands::new(
                &format!("http://{api_addr}"),
                tokio::runtime::Handle::current(),
            )
            .unwrap(),
        );
        let token = hands_token("prn_a", now_secs() + 600);
        let other_token = hands_token("prn_other", now_secs() + 600);
        let thread = hands.thread("slack:T:C:4", Arc::new(FixedTurns(None)));

        let out = thread.checkout(None, &token).await;
        assert!(!out.success);
        assert!(thread.target_for(Some(&token)).is_none());
        assert!(
            thread.target_for(Some(&other_token)).is_none(),
            "refused lease must not be cached"
        );
    }

    #[tokio::test]
    async fn touch_url_encodes_lease_id_in_path() {
        use axum::http::Uri;

        let raw_paths: Arc<Mutex<Vec<String>>> = Arc::default();
        let recorded = Arc::clone(&raw_paths);
        let app = Router::new().route(
            "/api/hands/leases/{id}/touch",
            post(move |uri: Uri| {
                let recorded = Arc::clone(&recorded);
                async move {
                    recorded.lock().unwrap().push(uri.path().to_owned());
                    (
                        StatusCode::OK,
                        Json(json!({"expires_at": "2099-01-01T00:00:00Z"})),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let hands = Arc::new(
            Hands::new(&format!("http://{addr}"), tokio::runtime::Handle::current()).unwrap(),
        );
        let thread = hands.thread("slack:T:C:5", Arc::new(FixedTurns(None)));
        thread.touch("hls_a/b?c#d", "tok").await;
        assert_eq!(
            raw_paths.lock().unwrap().as_slice(),
            &["/api/hands/leases/hls_a%2Fb%3Fc%23d/touch"]
        );
    }
}
