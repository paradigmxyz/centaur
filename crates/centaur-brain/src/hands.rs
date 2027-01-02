//! Hands: a Linux machine a nanocode conversation checks out on demand and
//! drives from `centaur_execute` Code Mode cells via `tools.hand.*`.
//!
//! A hand is a pod from api-rs's warm pool, leased to one thread and bound
//! once to the thread's principal. `centaur_hand_checkout` leases the thread's
//! hand through api-rs and caches the lease on the thread. Each
//! `centaur_execute` cell gets the cached hand when the running turn's hands
//! token is live and matches the lease's principal, and that use extends the
//! lease at most once a minute without delaying the cell.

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
use serde::Deserialize;
use serde_json::json;
use tracing::{info, warn};

use crate::{
    codemode::{self, AbortOnDrop, HandsToken, Turns},
    http::{self, Reply},
};

/// The api-rs base URL; hands are off when unset.
const URL_ENV: &str = "CENTAUR_HANDS_URL";
pub const CHECKOUT: &str = "centaur_hand_checkout";

/// Long enough for a pool miss, which may create and wait for a hand.
const LEASE_TIMEOUT: Duration = Duration::from_secs(120);
const TOUCH_TIMEOUT: Duration = Duration::from_secs(30);
/// Extend a cached lease at most once a minute.
const TOUCH_INTERVAL: Duration = Duration::from_secs(60);
/// Refresh the cached principal-only egress token synchronously once it is
/// within 15 minutes of its 1-hour expiry, so long-idle threads never send an
/// expired egress token on their first cell back.
const EGRESS_REFRESH_AFTER: Duration = Duration::from_secs(45 * 60);

const SERVICE: http::Service = http::Service {
    name: "The hand service",
    max_response_bytes: 1024 * 1024,
    too_large: "The hand service's answer is larger than 1 MiB.",
};

const LEASES_PATH: &str = "/api/hands/leases";

const UNAVAILABLE: &str = "Hands are not available for this turn.";
const EXPIRED: &str = "This turn's hand access expired, so no hand was checked out.";
const NOT_READY: &str = "No hand is ready right now; try again in a few seconds.";

/// The `[Hands]` section of a thread's instructions when hands are on.
pub const INSTRUCTIONS: &str = r#"[Hands]
|For work that needs a machine, such as code, repositories, builds, tests, or shell commands, call `centaur_hand_checkout` once in this conversation. It gives you a hand: a Linux machine with a shell, git, `gh`, and internet access. The hand stays with this conversation across turns, files and running processes included, and is deleted after a long period without use. Checking out again returns the same hand, so if a cell says no hand is attached (for example after a restart), check out again.
|Use the hand from `centaur_execute` cells through `tools.hand`, alongside connectors in the same cell:
|- `tools.hand.exec_command({ cmd, workdir, yield_time_ms })` runs a shell command.
|- `tools.hand.write_stdin({ session_id, chars, yield_time_ms })` writes to or polls a running command; empty `chars` only polls.
|- `tools.hand.apply_patch({ input })` applies a patch in the `*** Begin Patch` format.
|- `tools.hand.job_start({ cmd, workdir })`, `tools.hand.job_wait({ session_id })`, and `tools.hand.job_kill({ session_id })` manage background jobs.
|- `tools.hand.pull_file({ hand_path, path })` streams a file from the hand's workspace into this cell's temporary files directory (returns `{ path, bytes }`) so connectors like `slack.upload_file` can upload it in the same cell.
|- `tools.hand.push_file({ path, hand_path })` streams a file from this cell's temporary files directory (e.g. from `slack.download_file`) into the hand's workspace (returns `{ path, bytes }`).
|Tool calls return `{ success, output }`. A command also reports `exit_code` once it exits, or a numeric `session_id` while it still runs.
|Commands start in `/home/agent/workspace`, which is writable and persists: clone repositories and keep work there, not under `/`.
|After checking out, read `~/AGENTS.md` on the hand once: it describes this hand's image, such as what is installed and how to use it. You are not root; if the task needs something the image lacks, install it under `$HOME` when that is quick, otherwise tell the user.
|A cell may run for 10 minutes and one hand call for 5. For builds, tests, installs, and anything else that may take more than a minute, pass `yield_time_ms` (at most 30000), then, while the result has a `session_id`, poll it with `write_stdin({ session_id, chars: "", yield_time_ms: 30000 })` in the same or later cells until it reports `exit_code`. Never block one call for minutes.
|Git uses HTTPS, and the hand's proxy adds this conversation's credentials on the wire. Never put tokens in commands or files."#;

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
    let Some(base_url) = std::env::var(URL_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty())
    else {
        return Ok(None);
    };
    Ok(Some(Arc::new(Hands::new(
        &base_url,
        tokio::runtime::Handle::current(),
    )?)))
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
            base_url: base_url.trim().trim_end_matches('/').to_owned(),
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

/// A live lease from api-rs. `token` and `egress_token` are never logged or
/// returned to the model.
#[derive(Clone, Deserialize)]
struct Lease {
    lease_id: String,
    hand_id: String,
    principal: String,
    url: String,
    token: String,
    #[serde(default)]
    egress_token: Option<String>,
    #[serde(default)]
    expires_at: Option<String>,
}

#[derive(Deserialize)]
struct TouchReply {
    #[serde(default)]
    egress_token: Option<String>,
}

struct CachedLease {
    lease_id: String,
    principal: String,
    target: HandTarget,
    touched: Instant,
    egress_refreshed: Instant,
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

    fn cached(&self) -> std::sync::MutexGuard<'_, Option<CachedLease>> {
        self.cached
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The hand to attach to a `centaur_execute` cell: the thread's cached
    /// lease, when `hands_token` is live and for the lease's principal. Using
    /// it extends the lease at most once per touch interval, in the
    /// background.
    pub fn target_for(self: &Arc<Self>, hands_token: Option<&HandsToken>) -> Option<HandTarget> {
        let token = hands_token.filter(|token| token.live())?;
        let (target, touch) = {
            let mut cached = self.cached();
            let cached = cached
                .as_mut()
                .filter(|cached| cached.principal == token.principal)?;
            let due = cached.touched.elapsed() >= self.touch_interval;
            if due {
                cached.touched = Instant::now();
            }
            (cached.target.clone(), due.then(|| cached.lease_id.clone()))
        };
        if let Some(lease_id) = touch {
            let thread = Arc::clone(self);
            let bearer = token.token.clone();
            self.hands
                .runtime
                .spawn(async move { thread.touch(&lease_id, &bearer).await });
        }
        Some(target)
    }

    /// Like [`Self::target_for`], but synchronously refreshes the cached
    /// principal-only egress token via `touch` if it has aged past
    /// `EGRESS_REFRESH_AFTER` (for example after a long-idle conversation).
    pub async fn target_for_cell(
        self: &Arc<Self>,
        hands_token: Option<&HandsToken>,
    ) -> Option<HandTarget> {
        let token = hands_token.filter(|token| token.live())?;
        let stale_lease_id = {
            let cached = self.cached();
            cached
                .as_ref()
                .filter(|cached| cached.principal == token.principal)
                .filter(|cached| {
                    cached.target.egress_token.is_some()
                        && cached.egress_refreshed.elapsed() >= EGRESS_REFRESH_AFTER
                })
                .map(|cached| cached.lease_id.clone())
        };
        if let Some(lease_id) = stale_lease_id {
            let thread = Arc::clone(self);
            let bearer = token.token.clone();
            let task = self
                .hands
                .runtime
                .spawn(async move { thread.touch(&lease_id, &bearer).await });
            let _ = AbortOnDrop(task).await;
            let cached = self.cached();
            return cached
                .as_ref()
                .filter(|cached| cached.principal == token.principal)
                .map(|cached| cached.target.clone());
        }
        self.target_for(Some(token))
    }

    async fn checkout(&self, token: &HandsToken) -> Result<String, String> {
        let lease = self.lease(&token.token).await?;
        if lease.principal != token.principal {
            warn!(
                thread_key = %self.thread_key,
                lease_id = %lease.lease_id,
                "refusing a hand lease bound to another principal"
            );
            return Err(
                "The hand service returned a lease for another principal; refusing to use it."
                    .to_owned(),
            );
        }
        let url = lease.url.trim_end_matches('/').to_owned();
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return Err("The hand lease returned an unsupported hand URL.".to_owned());
        }
        let now = Instant::now();
        *self.cached() = Some(CachedLease {
            lease_id: lease.lease_id.clone(),
            principal: lease.principal.clone(),
            target: HandTarget {
                url,
                token: lease.token.clone(),
                egress_token: lease.egress_token.clone(),
            },
            touched: now,
            egress_refreshed: now,
        });
        info!(
            thread_key = %self.thread_key,
            hand_id = %lease.hand_id,
            lease_id = %lease.lease_id,
            principal = %lease.principal,
            "hand checked out"
        );
        Ok(checkout_text(&lease))
    }

    async fn lease(&self, bearer: &str) -> Result<Lease, String> {
        let url = format!("{}{LEASES_PATH}", self.hands.base_url);
        match http::post_json(
            &self.hands.client,
            &SERVICE,
            &url,
            bearer,
            &json!({}),
            LEASE_TIMEOUT,
            None,
        )
        .await?
        {
            Reply::Ok(value) => serde_json::from_value(value)
                .map_err(|error| format!("The hand service answered an unreadable lease: {error}")),
            Reply::Status(StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN, _) => {
                Err(UNAVAILABLE.to_owned())
            }
            Reply::Status(StatusCode::SERVICE_UNAVAILABLE, message) if message.is_empty() => {
                Err(NOT_READY.to_owned())
            }
            Reply::Status(status, message) if message.is_empty() => Err(format!(
                "Checking out a hand failed (HTTP {}).",
                status.as_u16()
            )),
            Reply::Status(_, message) => Err(format!("Checking out a hand failed: {message}")),
        }
    }

    /// Extend the lease. A `404` means it expired: forget it, so cells stop
    /// getting the hand and the model checks out again.
    async fn touch(&self, lease_id: &str, bearer: &str) {
        let url = format!(
            "{}{LEASES_PATH}/{}/touch",
            self.hands.base_url,
            urlencoding::encode(lease_id)
        );
        match http::post_json(
            &self.hands.client,
            &SERVICE,
            &url,
            bearer,
            &json!({}),
            TOUCH_TIMEOUT,
            None,
        )
        .await
        {
            Ok(Reply::Ok(value)) => {
                if let Ok(reply) = serde_json::from_value::<TouchReply>(value)
                    && let Some(egress_token) = reply.egress_token
                {
                    let mut cached = self.cached();
                    if let Some(cached) =
                        cached.as_mut().filter(|cached| cached.lease_id == lease_id)
                    {
                        cached.target.egress_token = Some(egress_token);
                        cached.touched = Instant::now();
                        cached.egress_refreshed = Instant::now();
                    }
                }
            }
            Ok(Reply::Status(StatusCode::NOT_FOUND, _)) => {
                warn!(thread_key = %self.thread_key, lease_id, "hand lease expired; forgetting it");
                let mut cached = self.cached();
                if cached
                    .as_ref()
                    .is_some_and(|cached| cached.lease_id == lease_id)
                {
                    *cached = None;
                }
            }
            Ok(Reply::Status(status, message)) => {
                warn!(thread_key = %self.thread_key, lease_id, status = status.as_u16(), %message, "extending the hand lease failed");
            }
            Err(error) => {
                warn!(thread_key = %self.thread_key, lease_id, %error, "extending the hand lease failed");
            }
        }
    }
}

fn checkout_text(lease: &Lease) -> String {
    let meta = lease
        .expires_at
        .as_deref()
        .map(|expires_at| format!(" (expires: {expires_at})"))
        .unwrap_or_default();
    format!(
        "Hand `{}` is ready{meta}. Call its tools from `centaur_execute` cells via `tools.hand.<name>(...)`: `exec_command`, `write_stdin`, `apply_patch`, `job_start`, `job_wait`, `job_kill`.",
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
            json!({ "type": "object", "properties": {}, "additionalProperties": false }),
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
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Args {}
            if let Err(error) = input.decode_json::<Args>() {
                return Ok(ToolOutput::error(format!(
                    "Invalid arguments for {CHECKOUT}: {error}"
                )));
            }
            let token = match self.thread.log.running().await {
                Ok(Some(running)) => running.hands_token,
                Ok(None) => None,
                Err(error) => {
                    return Ok(ToolOutput::error(format!(
                        "Could not read the running turn: {error}"
                    )));
                }
            };
            let Some(token) = token else {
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
                .spawn(async move { thread.checkout(&token).await });
            Ok(match AbortOnDrop(task).await {
                Ok(Ok(text)) => ToolOutput::text(text),
                Ok(Err(message)) => ToolOutput::error(message),
                Err(error) => {
                    ToolOutput::error(format!("Checking out a hand did not finish: {error}"))
                }
            })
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
        routing::post,
    };
    use serde_json::Value;

    use crate::codemode::Running;

    pub(crate) type Seen = Arc<Mutex<Vec<(String, Option<String>)>>>;

    /// A fake lease API: `POST /api/hands/leases` answers `lease` (or 503),
    /// and touch answers `touch_status`. Every call is recorded with its
    /// bearer; a touch is recorded as `touch:<decoded lease id>`.
    pub(crate) async fn fake_api(
        lease: Option<Value>,
        touch_status: u16,
        seen: Seen,
    ) -> SocketAddr {
        #[derive(Clone)]
        struct Api {
            lease: Option<Value>,
            touch_status: StatusCode,
            seen: Seen,
        }
        fn bearer(headers: &HeaderMap) -> Option<String> {
            headers
                .get(AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        }
        let app = Router::new()
            .route(
                LEASES_PATH,
                post(|State(api): State<Api>, headers: HeaderMap| async move {
                    api.seen.lock().unwrap().push(("lease".into(), bearer(&headers)));
                    match api.lease {
                        Some(lease) => (StatusCode::OK, Json(lease)),
                        None => (StatusCode::SERVICE_UNAVAILABLE, Json(json!({}))),
                    }
                }),
            )
            .route(
                "/api/hands/leases/{id}/touch",
                post(
                    |State(api): State<Api>, Path(id): Path<String>, headers: HeaderMap| async move {
                        api.seen
                            .lock()
                            .unwrap()
                            .push((format!("touch:{id}"), bearer(&headers)));
                        (api.touch_status, Json(json!({"expires_at": "2099-01-01T00:00:00Z"})))
                    },
                ),
            )
            .with_state(Api {
                lease,
                touch_status: StatusCode::from_u16(touch_status).unwrap(),
                seen,
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    }

    pub(crate) fn lease_json(principal: &str) -> Value {
        json!({
            "lease_id": "hls_1",
            "hand_id": "hnd_1",
            "principal": principal,
            "url": "http://hand.test:7070/",
            "token": "hand-secret",
            "egress_token": "hand-egress-secret",
            "expires_at": "2099-01-01T00:00:00Z"
        })
    }

    fn now_secs() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    pub(crate) fn hands_token(principal: &str, expires_at: i64) -> HandsToken {
        HandsToken {
            token: format!("tok-{principal}"),
            expires_at,
            principal: principal.to_owned(),
        }
    }

    struct NoTurn;

    impl Turns for NoTurn {
        fn running(
            &self,
        ) -> Pin<Box<dyn Future<Output = Result<Option<Running>, String>> + Send + '_>> {
            Box::pin(async { Ok(None) })
        }
    }

    async fn thread(lease: Value, touch_status: u16, seen: &Seen) -> Arc<ThreadHands> {
        let api = fake_api(Some(lease), touch_status, Arc::clone(seen)).await;
        let hands = Arc::new(
            Hands::new(&format!("http://{api}"), tokio::runtime::Handle::current()).unwrap(),
        );
        hands.thread("slack:T:C:1", Arc::new(NoTurn))
    }

    #[tokio::test]
    async fn checkout_caches_the_lease_for_cells_of_its_principal() {
        let seen = Seen::default();
        let thread = thread(lease_json("prn_a"), 200, &seen).await;
        let token = hands_token("prn_a", now_secs() + 600);
        assert!(
            thread.target_for(Some(&token)).is_none(),
            "nothing before checkout"
        );

        let text = thread.checkout(&token).await.unwrap();
        assert!(
            text.contains("hnd_1") && text.contains("exec_command"),
            "{text}"
        );
        assert!(!text.contains("hand-secret"), "{text}");
        assert_eq!(
            seen.lock().unwrap()[0],
            ("lease".into(), Some("Bearer tok-prn_a".into()))
        );

        let target = thread.target_for(Some(&token)).expect("cached hand");
        assert_eq!(target.url, "http://hand.test:7070");
        assert_eq!(target.token, "hand-secret");
        assert_eq!(target.egress_token.as_deref(), Some("hand-egress-secret"));
        for other in [
            None,
            Some(hands_token("prn_a", now_secs() - 10)),
            Some(hands_token("prn_b", now_secs() + 600)),
        ] {
            assert!(thread.target_for(other.as_ref()).is_none(), "{other:?}");
        }
    }

    #[tokio::test]
    async fn checkout_refuses_a_lease_for_another_principal() {
        let seen = Seen::default();
        let thread = thread(lease_json("prn_other"), 200, &seen).await;
        let token = hands_token("prn_a", now_secs() + 600);
        assert!(thread.checkout(&token).await.is_err());
        let other = hands_token("prn_other", now_secs() + 600);
        assert!(thread.target_for(Some(&other)).is_none(), "nothing cached");
    }

    /// Use extends the lease once per interval, with the lease id encoded in
    /// the path, and a `404` forgets the lease.
    #[tokio::test]
    async fn use_touches_the_lease_and_a_gone_lease_is_forgotten() {
        let seen = Seen::default();
        let mut lease = lease_json("prn_a");
        lease["lease_id"] = json!("hls_a/b?c#d");
        let api = fake_api(Some(lease), 404, Arc::clone(&seen)).await;
        let hands = Arc::new(
            Hands::new(&format!("http://{api}"), tokio::runtime::Handle::current()).unwrap(),
        );
        let thread = Arc::new(ThreadHands {
            hands,
            thread_key: "slack:T:C:2".into(),
            log: Arc::new(NoTurn),
            cached: Mutex::new(None),
            touch_interval: Duration::from_millis(50),
        });
        let token = hands_token("prn_a", now_secs() + 600);
        thread.checkout(&token).await.unwrap();
        let touches = || {
            seen.lock()
                .unwrap()
                .iter()
                .filter(|(call, _)| call.starts_with("touch:"))
                .cloned()
                .collect::<Vec<_>>()
        };

        assert!(thread.target_for(Some(&token)).is_some());
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(touches().is_empty(), "not due yet");

        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(
            thread.target_for(Some(&token)).is_some(),
            "due: still attached"
        );
        for _ in 0..50 {
            if thread.target_for(Some(&token)).is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            thread.target_for(Some(&token)).is_none(),
            "a gone lease is forgotten"
        );
        assert_eq!(
            touches(),
            [(
                "touch:hls_a/b?c#d".to_owned(),
                Some("Bearer tok-prn_a".to_owned())
            )]
        );
    }
}
