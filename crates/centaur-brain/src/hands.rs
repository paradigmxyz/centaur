//! Hands: a Linux machine a nanocode conversation checks out on demand.
//!
//! A hand is a pod from api-rs's warm pool, leased to one thread and bound
//! once to the thread's principal. It stays with the thread across turns,
//! workspace included, for as long as it is used: every checkout and every
//! turn that starts while it is attached extends the lease, and api-rs deletes
//! a hand whose lease expired without use. A hand is never rebound to another
//! identity and never reused by another thread.
//!
//! `centaur_hand_checkout` leases the thread's hand (api-rs returns the live
//! one if there is one, so this is also how a restarted brain finds it again),
//! connects to it through the runtime's runner pool, selects it for this
//! session's cells, and writes the lease's placeholder environment to
//! `~/.centaur/env.sh` on the hand. That is nanocode's own model: a session
//! attaches a hand and its `exec` cells run there.
//!
//! The tools run on nanocode's executor, which is not tokio, while reqwest
//! needs a tokio reactor; each HTTP call therefore runs as a task on the
//! brain's tokio runtime (see `codemode`). Everything the runner pool does
//! stays on nanocode's executor, where its reactor and timers live.

use std::{
    collections::BTreeMap,
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use nanocode::{
    ExecutorSelection, HandAuthorizer, HandCallDecision, HandRequestDecision, HostFuture, Runner,
    RunnerPool,
    tool_contract::{Tool, ToolContext, ToolDefinition, ToolInput, ToolOutput, ToolResult},
    turnlog::{EffectClass, Effects},
};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::codemode::{self, AbortOnDrop, HandsToken, Turns, error_message, without_url};

/// The api-rs base URL; hands are off when unset.
pub const URL_ENV: &str = "CENTAUR_HANDS_URL";
pub const CHECKOUT: &str = "centaur_hand_checkout";

/// Long enough for a pool miss, which may create and wait for a hand.
const LEASE_TIMEOUT: Duration = Duration::from_secs(120);
const TOUCH_TIMEOUT: Duration = Duration::from_secs(30);
/// How often a turn start may extend the thread's lease. Leases last much
/// longer than this, so a busy thread keeps its hand without a call per turn.
const TOUCH_INTERVAL: Duration = Duration::from_secs(60);
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

const LEASES_PATH: &str = "/api/hands/leases";

/// The environment file the hand image sources from every shell.
const ENV_FILE: &str = "$HOME/.centaur/env.sh";
const ENV_HEREDOC: &str = "CENTAUR_HAND_ENV_EOF";

pub const UNAVAILABLE: &str = "Hands are not available for this turn.";
pub const EXPIRED: &str = "This turn's hand access expired, so no hand was checked out.";
pub const NOT_READY: &str = "No hand is ready right now; try again in a few seconds.";

pub const INSTRUCTIONS: &str = "Hands: this conversation can check out a hand, a Linux machine with a shell, files, git, and network access whose credentials are injected for this conversation's principal, by calling `centaur_hand_checkout`. Once a hand is checked out, `exec` cells run on it, and its tools are called from inside a cell, for example `return await tools.exec_command({ cmd: \"pwd\" })`; `tools.hands()` lists the attached hand and its tools. The hand stays with this conversation across turns, files included, and is deleted after a while without use. If hand tools are missing or fail because no hand is attached, call `centaur_hand_checkout` again: it returns this conversation's hand while it lives, or a fresh one. Check one out only when the task needs a machine of its own.";

type Error = Box<dyn std::error::Error + Send + Sync>;

/// How the session log treats the hand tool. Checkout acts on the pool, whose
/// effects a crash cannot take back, so its call is committed before it runs
/// and an interrupted call is recorded as unknown. Checking out again is
/// always safe: it returns the thread's hand.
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

/// The api-rs base URL: `None` when hands are off.
fn settings(lookup: impl Fn(&str) -> Option<String>) -> Option<String> {
    lookup(URL_ENV)
        .filter(|value| !value.trim().is_empty())
        .map(|value| value.trim_end_matches('/').to_owned())
}

/// The lease API shared by every thread.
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
            base_url: base_url.to_owned(),
            client,
            runtime,
        })
    }

    /// One thread's hands, bound to the session whose cells they run.
    pub fn thread(
        self: &Arc<Self>,
        thread_key: &str,
        session_id: &str,
        log: Arc<dyn Turns>,
    ) -> Arc<ThreadHands> {
        Arc::new(ThreadHands {
            hands: Arc::clone(self),
            thread_key: thread_key.to_owned(),
            session_id: session_id.to_owned(),
            log,
            pool: OnceLock::new(),
            attached: Mutex::new(None),
            admitted: Arc::new(AtomicBool::new(false)),
            epoch: AtomicU64::new(0),
            generations: AtomicU64::new(0),
            checking_out: AtomicBool::new(false),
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

/// A live lease. `token` is the hand's bearer and `env` its placeholders:
/// neither is ever logged or returned to the model.
#[derive(Clone, Deserialize)]
pub struct Lease {
    lease_id: String,
    hand_id: String,
    principal: String,
    url: String,
    token: String,
    #[serde(default)]
    size: Option<Size>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    expires_at: Option<String>,
}

impl std::fmt::Debug for Lease {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Lease")
            .field("lease_id", &self.lease_id)
            .field("hand_id", &self.hand_id)
            .field("principal", &self.principal)
            .field("url", &self.url)
            .field("env", &self.env.keys().collect::<Vec<_>>())
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

#[derive(Serialize)]
struct LeaseRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<Size>,
}

#[derive(Deserialize)]
struct Touched {
    expires_at: String,
}

/// The hand a thread has attached, and the relay its connection runs through.
struct Attached {
    /// Unique per attachment, so a decision about one attachment never
    /// detaches a later one, even a reattachment of the same lease.
    generation: u64,
    lease_id: String,
    hand_id: String,
    /// The principal the hand is bound to. A turn may use the hand only with a
    /// hands token for this principal.
    principal: String,
    size: Option<Size>,
    expires_at: Option<String>,
    /// The hand's own description: platform, shell, working directory, tools.
    description: Option<Value>,
    /// When the lease was last extended.
    touched: Instant,
    /// Dropping it closes the hand's connection.
    _relay: Relay,
}

/// What a checkout reports, read from the attachment without holding it.
struct Summary {
    hand_id: String,
    size: Option<Size>,
    expires_at: Option<String>,
    description: Option<Value>,
}

/// One thread's hands: the runtime's runner pool and the thread's one hand.
pub struct ThreadHands {
    hands: Arc<Hands>,
    thread_key: String,
    session_id: String,
    log: Arc<dyn Turns>,
    /// The runtime's runner pool, bound once the runtime exists. The hand
    /// attaches to it like any nanocode hand.
    pool: OnceLock<RunnerPool>,
    /// The thread's attached hand. Never held across an await.
    attached: Mutex<Option<Attached>>,
    /// Whether the running turn may use the attached hand. Cleared the moment
    /// a turn starts and set again only once its access is confirmed, so a
    /// turn never reaches the hand before that check (fail closed).
    admitted: Arc<AtomicBool>,
    /// Bumped by every [`Self::suspend`]. An admission carries the epoch it
    /// was decided in and lands only if no turn has started since, so a slow
    /// check from one turn can never admit a later turn.
    epoch: AtomicU64,
    generations: AtomicU64,
    /// One checkout at a time; the tool is direct-only and not parallel, so
    /// this is defensive.
    checking_out: AtomicBool,
    touch_interval: Duration,
}

impl ThreadHands {
    /// The thread's checkout tool, as a native nanocode tool.
    pub fn tool(self: &Arc<Self>) -> HandTool {
        HandTool {
            hands: Arc::clone(self),
        }
    }

    /// Bind the runtime's runner pool, once the runtime is built. Explicit
    /// calls that name a hand go through the pool's authorizer, which refuses
    /// them while the running turn is not admitted to the hand.
    pub fn bind(&self, pool: RunnerPool) {
        pool.code_mode_executors()
            .set_authorizer(Some(Arc::new(Admission(Arc::clone(&self.admitted)))));
        if self.pool.set(pool).is_err() {
            warn!(thread_key = %self.thread_key, "the hand runtime was bound twice");
        }
    }

    /// The current turn epoch, for an admission decided in this turn.
    fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// Route this session's cells to the attachment `generation`, and admit
    /// calls that name it, if it is still attached and no turn has started
    /// since `epoch`. The check and the admission happen under the slot lock,
    /// which [`Self::suspend`] also takes, so the two never interleave.
    fn admit(&self, pool: &RunnerPool, generation: u64, epoch: u64) -> bool {
        let slot = self.slot();
        let Some(attached) = slot.as_ref() else {
            return false;
        };
        if attached.generation != generation || self.epoch() != epoch {
            return false;
        }
        self.admitted.store(true, Ordering::Release);
        pool.code_mode_executors().select(
            &self.session_id,
            Some(ExecutorSelection::Executor(Arc::from(
                attached.hand_id.as_str(),
            ))),
        );
        true
    }

    /// A turn is starting: stop routing anything to the hand until
    /// [`Self::turn_started`] confirms this turn may use it. Synchronous, so it
    /// takes effect before the turn runs. Returns the new turn's epoch, which
    /// that turn's check must present to admit it.
    pub fn suspend(&self) -> u64 {
        let slot = self.slot();
        let epoch = self.epoch.fetch_add(1, Ordering::AcqRel) + 1;
        self.admitted.store(false, Ordering::Release);
        if let (Some(pool), Some(attached)) = (self.pool.get(), slot.as_ref()) {
            let executors = pool.code_mode_executors();
            let hand = ExecutorSelection::Executor(Arc::from(attached.hand_id.as_str()));
            if executors.selection(&self.session_id) == hand {
                executors.select(&self.session_id, None);
            }
        }
        epoch
    }

    fn pool(&self) -> Result<&RunnerPool, String> {
        self.pool
            .get()
            .ok_or_else(|| "The hand runtime is not ready yet; retry in a few seconds.".to_owned())
    }

    fn slot(&self) -> std::sync::MutexGuard<'_, Option<Attached>> {
        self.attached
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The attachment's generation, lease, principal, and last touch, while
    /// its connection is still up. A hand whose pod is gone drops off the
    /// runner pool on its own.
    fn live_attachment(&self, pool: &RunnerPool) -> Option<LiveAttachment> {
        let slot = self.slot();
        let attached = slot.as_ref()?;
        pool.code_mode_executors()
            .get(attached.hand_id.as_str())
            .map(|_| LiveAttachment {
                generation: attached.generation,
                lease_id: attached.lease_id.clone(),
                principal: attached.principal.clone(),
                touched: attached.touched,
            })
    }

    /// The attached generation, connected or not.
    fn attached_generation(&self) -> Option<u64> {
        self.slot().as_ref().map(|attached| attached.generation)
    }

    /// `centaur_hand_checkout`.
    async fn checkout(&self, size: Option<Size>, token: &HandsToken) -> Result<String, String> {
        if !token.live() {
            return Err(EXPIRED.to_owned());
        }
        let _checking = CheckingOut::begin(&self.checking_out)?;
        let epoch = self.epoch();
        let pool = self.pool()?.clone();
        // api-rs answers with the thread's live hand when there is one, and
        // extends it; otherwise it leases a fresh one.
        let lease = self.lease(token, size).await?;
        if lease.principal != token.principal {
            return Err(
                "The hand service returned a hand for another principal; nothing was attached."
                    .to_owned(),
            );
        }
        // The same lease, for the same principal, still connected: reuse it.
        // The check and the update happen under one lock, so a concurrent
        // detach either happens before (and this attaches again) or after.
        let reused = {
            let mut slot = self.slot();
            match slot.as_mut() {
                Some(attached)
                    if attached.lease_id == lease.lease_id
                        && attached.principal == lease.principal
                        && pool
                            .code_mode_executors()
                            .get(attached.hand_id.as_str())
                            .is_some() =>
                {
                    attached.expires_at.clone_from(&lease.expires_at);
                    attached.touched = Instant::now();
                    Some((attached.generation, summary(attached)))
                }
                _ => None,
            }
        };
        if let Some((generation, summary)) = reused {
            self.admit(&pool, generation, epoch);
            return Ok(description(&summary, true));
        }
        // An attachment to an older lease, or one whose connection dropped,
        // is stale: let it go before attaching the thread's current hand.
        self.detach(&pool, None).await;
        let summary = self.attach(&pool, lease, epoch).await?;
        Ok(description(&summary, false))
    }

    /// Connect to a leased hand, route this session's cells to it, and give it
    /// the lease's placeholder environment.
    async fn attach(&self, pool: &RunnerPool, lease: Lease, epoch: u64) -> Result<Summary, String> {
        // nanocode refuses a plaintext attachment whose host is not literal
        // loopback, and a hand is addressed by its pod IP: relay through a
        // local listener.
        let relay = self.hands.relay(&lease.url).await?;
        let runner = Runner::connect(relay.endpoint.as_str())
            .token(lease.token.as_str())
            .name(lease.hand_id.as_str());
        if let Err(error) = pool.connect(runner).await {
            return Err(attach_error(&lease, &error));
        }
        let executors = pool.code_mode_executors();
        let Some(host) = executors.get(lease.hand_id.as_str()) else {
            // A runner that is not a Code Mode executor cannot run cells, and
            // a hand's tools live there; do not leave it registered.
            pool.disconnect(&lease.hand_id).await.ok();
            return Err(format!(
                "the hand at {} does not speak the hand protocol; nothing was attached",
                lease.url
            ));
        };
        if let Err(message) = self.write_env(host.as_ref(), &lease).await {
            pool.disconnect(&lease.hand_id).await.ok();
            return Err(message);
        }
        let description = host
            .describe()
            .and_then(|description| serde_json::to_value(description).ok());
        let attached = Attached {
            generation: self.generations.fetch_add(1, Ordering::Relaxed) + 1,
            lease_id: lease.lease_id.clone(),
            hand_id: lease.hand_id.clone(),
            principal: lease.principal.clone(),
            size: lease.size,
            expires_at: lease.expires_at.clone(),
            description,
            touched: Instant::now(),
            _relay: relay,
        };
        let summary = summary(&attached);
        let generation = attached.generation;
        *self.slot() = Some(attached);
        self.admit(pool, generation, epoch);
        info!(
            thread_key = %self.thread_key,
            hand_id = %lease.hand_id,
            lease_id = %lease.lease_id,
            principal = %lease.principal,
            size = lease.size.map_or("default", Size::as_str),
            "hand attached"
        );
        Ok(summary)
    }

    /// Write the lease's placeholders where the hand image's shells source
    /// them. Values are placeholders, never real credentials.
    async fn write_env(
        &self,
        host: &dyn nanocode::CodeModeHost,
        lease: &Lease,
    ) -> Result<(), String> {
        let definitions = host
            .tool_definitions(&self.session_id)
            .map_err(|error| error.to_string())?;
        let (name, argument) = shell_tool(&definitions).ok_or_else(|| {
            "The hand has no shell tool, so its environment could not be set up; nothing was attached."
                .to_owned()
        })?;
        let call_id = format!("{}-env", lease.lease_id);
        let context = ToolContext::new("centaur-hand", &self.session_id, &call_id, &[], usize::MAX);
        let output = host
            .call(name, json!({ argument: env_script(&lease.env) }), context)
            .await
            .map_err(|error| {
                format!("The hand could not write its environment: {error}; nothing was attached.")
            })?;
        if !output.success {
            return Err(format!(
                "The hand could not write its environment: {}; nothing was attached.",
                output_text(&output)
            ));
        }
        Ok(())
    }

    /// Let go of the attached hand locally: stop routing this session's cells
    /// to it, disconnect, and close its relay. The lease is untouched; it
    /// expires on its own when nothing uses it. With `only`, only that
    /// attachment generation is let go, so a stale decision never detaches a
    /// newer attachment, not even a reattachment of the same lease.
    async fn detach(&self, pool: &RunnerPool, only: Option<u64>) {
        let taken = {
            let mut slot = self.slot();
            match (slot.as_ref(), only) {
                (Some(attached), Some(generation)) if attached.generation != generation => None,
                _ => slot.take(),
            }
        };
        let Some(attached) = taken else {
            return;
        };
        self.admitted.store(false, Ordering::Release);
        let executors = pool.code_mode_executors();
        let name: Arc<str> = Arc::from(attached.hand_id.as_str());
        if executors.selection(&self.session_id) == ExecutorSelection::Executor(name) {
            executors.select(&self.session_id, None);
        }
        if let Err(error) = pool.disconnect(&attached.hand_id).await {
            // Already gone (for example its pod was deleted): nothing to do.
            info!(thread_key = %self.thread_key, hand_id = %attached.hand_id, %error, "hand was already disconnected");
        }
        drop(attached);
        info!(thread_key = %self.thread_key, "hand detached");
    }

    /// A turn started running, and [`Self::suspend`] already stopped routing to
    /// the hand. Admit the turn to the hand again only if it carries a live
    /// hands token for the principal the hand is bound to; otherwise, or when
    /// the hand's connection dropped, let the hand go locally (the next
    /// checkout attaches the thread's current hand or a new one). A permitted
    /// turn counts as use, extending the lease at most once per touch interval.
    /// Runs detached, so a turn never waits on the lease API.
    pub async fn turn_started(&self, epoch: u64) {
        let Ok(pool) = self.pool().cloned() else {
            return;
        };
        let Some(live) = self.live_attachment(&pool) else {
            if let Some(generation) = self.attached_generation() {
                self.detach(&pool, Some(generation)).await;
            }
            return;
        };
        let running = match self.log.running().await {
            Ok(Some(running)) => running,
            // The turn already ended: nothing to admit. The next turn decides.
            Ok(None) => return,
            Err(error) => {
                // The turn's access is unknown: stay suspended.
                warn!(thread_key = %self.thread_key, %error, "cannot read the running turn");
                return;
            }
        };
        let token = match running.hands_token {
            Some(token) if token.live() && token.principal == live.principal => token,
            _ => {
                info!(thread_key = %self.thread_key, lease_id = live.lease_id, "this turn may not use the hand");
                self.detach(&pool, Some(live.generation)).await;
                return;
            }
        };
        if !self.admit(&pool, live.generation, epoch) {
            // Another attachment, or a later turn already started: this check
            // is stale and admits nothing.
            return;
        }
        if live.touched.elapsed() < self.touch_interval {
            return;
        }
        match self.touch(&token, &live.lease_id).await {
            Ok(expires_at) => {
                if let Some(attached) = self.slot().as_mut()
                    && attached.generation == live.generation
                {
                    attached.expires_at = Some(expires_at);
                    attached.touched = Instant::now();
                }
            }
            Err(Touch::Gone) => {
                info!(thread_key = %self.thread_key, lease_id = live.lease_id, "hand lease is gone");
                self.detach(&pool, Some(live.generation)).await;
            }
            Err(Touch::Failed(message)) => {
                warn!(thread_key = %self.thread_key, lease_id = live.lease_id, %message, "hand lease touch failed");
            }
        }
    }

    async fn lease(&self, token: &HandsToken, size: Option<Size>) -> Result<Lease, String> {
        let url = format!("{}{LEASES_PATH}", self.hands.base_url);
        let body =
            serde_json::to_value(LeaseRequest { size }).map_err(|error| error.to_string())?;
        match self
            .hands
            .request(
                reqwest::Method::POST,
                &url,
                token,
                Some(body),
                LEASE_TIMEOUT,
            )
            .await?
        {
            Reply::Ok(body) => serde_json::from_value(body)
                .map_err(|error| format!("The hand service answered an unreadable lease: {error}")),
            Reply::Status(status, message) => Err(lease_failure(status, &message)),
        }
    }

    async fn touch(&self, token: &HandsToken, lease_id: &str) -> Result<String, Touch> {
        let url = format!(
            "{}{LEASES_PATH}/{}/touch",
            self.hands.base_url,
            urlencoding::encode(lease_id)
        );
        match self
            .hands
            .request(reqwest::Method::POST, &url, token, None, TOUCH_TIMEOUT)
            .await
            .map_err(Touch::Failed)?
        {
            Reply::Ok(body) => serde_json::from_value::<Touched>(body)
                .map(|touched| touched.expires_at)
                .map_err(|error| Touch::Failed(format!("unreadable touch answer: {error}"))),
            Reply::Status(StatusCode::NOT_FOUND, _) => Err(Touch::Gone),
            Reply::Status(status, message) => Err(Touch::Failed(lease_failure(status, &message))),
        }
    }
}

/// A snapshot of a connected attachment, read without holding the slot.
struct LiveAttachment {
    generation: u64,
    lease_id: String,
    principal: String,
    touched: Instant,
}

/// Refuses calls that name a hand, and capability requests, while the
/// running turn is not admitted to the thread's hand. Cells routed to the
/// hand are already held back by deselecting it.
struct Admission(Arc<AtomicBool>);

impl Admission {
    fn admitted(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

const NOT_ADMITTED: &str = "This turn may not use the hand yet; call centaur_hand_checkout first.";

impl HandAuthorizer for Admission {
    fn authorize_request<'a>(
        &'a self,
        _session_id: &'a str,
        _hand: &'a str,
        _capability: &'a str,
        _reason: &'a str,
    ) -> HostFuture<'a, HandRequestDecision> {
        let admitted = self.admitted();
        Box::pin(async move {
            if admitted {
                HandRequestDecision::Allow
            } else {
                HandRequestDecision::Deny(NOT_ADMITTED.to_owned())
            }
        })
    }

    fn authorize_call<'a>(
        &'a self,
        _session_id: &'a str,
        _hand: &'a str,
        _name: &'a str,
        _input: &'a Value,
    ) -> HostFuture<'a, HandCallDecision> {
        let admitted = self.admitted();
        Box::pin(async move {
            if admitted {
                HandCallDecision::Allow
            } else {
                HandCallDecision::Refuse(NOT_ADMITTED.to_owned())
            }
        })
    }
}

enum Touch {
    /// The lease expired or is unknown: the hand is gone.
    Gone,
    Failed(String),
}

fn summary(attached: &Attached) -> Summary {
    Summary {
        hand_id: attached.hand_id.clone(),
        size: attached.size,
        expires_at: attached.expires_at.clone(),
        description: attached.description.clone(),
    }
}

/// A checkout in progress, cleared even when checkout fails.
struct CheckingOut<'a>(&'a AtomicBool);

impl<'a> CheckingOut<'a> {
    fn begin(flag: &'a AtomicBool) -> Result<Self, String> {
        if flag.swap(true, Ordering::AcqRel) {
            return Err("A hand is already being checked out; try again.".to_owned());
        }
        Ok(Self(flag))
    }
}

impl Drop for CheckingOut<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// The checkout tool of one thread, as a native nanocode tool.
pub struct HandTool {
    hands: Arc<ThreadHands>,
}

impl Tool for HandTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::function(CHECKOUT, CHECKOUT_DESCRIPTION, checkout_schema())
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        false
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
        let args = input.decode_json::<Value>();
        Box::pin(async move {
            // Read here, on nanocode's executor, where the session log lives.
            let token = match self.hands.log.running().await {
                Ok(Some(running)) => running.hands_token,
                Ok(None) => None,
                Err(error) => {
                    warn!(thread_key = %self.hands.thread_key, %error, "cannot read the running turn");
                    return Ok(ToolOutput::error(
                        "The hand tools could not load this turn's access; retry in a few seconds.",
                    ));
                }
            };
            // The lease API takes the hands token, never the Code Mode token
            // that goes to the executor and proxy.
            let Some(token) = token else {
                return Ok(ToolOutput::error(UNAVAILABLE));
            };
            let size = args
                .map_err(|error| error.to_string())
                .and_then(|args| {
                    serde_json::from_value::<CheckoutArgs>(args).map_err(|error| error.to_string())
                })
                .map(|args| args.size);
            let result = match size {
                Ok(size) => self.hands.checkout(size, &token).await,
                Err(error) => Err(format!("Invalid arguments for {CHECKOUT}: {error}")),
            };
            Ok(match result {
                Ok(text) => ToolOutput::text(text),
                Err(message) => ToolOutput::error(message),
            })
        })
    }
}

const CHECKOUT_DESCRIPTION: &str = "Checks out this conversation's hand: a Linux machine with a shell, files, git, and network access whose credentials are injected for this conversation's principal. Once checked out, `exec` cells run on it and its tools are called from inside a cell, for example `return await tools.exec_command({ cmd: \"pwd\" })`. The hand stays with this conversation across turns, files included, and is deleted after a while without use; calling this again returns the same hand while it lives, or a fresh one.";

fn checkout_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "size": {
                "type": "string",
                "enum": ["default", "large"],
                "description": "The machine's size when a new hand is created; `large` for heavy builds. Defaults to `default`. An existing hand keeps its size."
            }
        },
        "additionalProperties": false
    })
}

#[derive(Deserialize)]
struct CheckoutArgs {
    #[serde(default)]
    size: Option<Size>,
}

/// The shell tool to run the environment setup with, and the name of its
/// command argument.
fn shell_tool(definitions: &[ToolDefinition]) -> Option<(&'static str, &'static str)> {
    const CANDIDATES: [(&str, &str); 2] = [("exec_command", "cmd"), ("Bash", "command")];
    CANDIDATES.into_iter().find(|(name, _)| {
        definitions
            .iter()
            .any(|definition| definition.name() == *name)
    })
}

/// The shell script that writes the lease's placeholders to the hand's
/// environment file. A quoted heredoc keeps every value literal.
fn env_script(env: &BTreeMap<String, String>) -> String {
    let mut script =
        format!("mkdir -p \"$(dirname {ENV_FILE})\" && cat > {ENV_FILE} <<'{ENV_HEREDOC}'\n");
    for (name, value) in env {
        if !valid_name(name) {
            warn!(name, "skipping an environment name the hand cannot export");
            continue;
        }
        script.push_str(&format!("export {name}={}\n", quoted(value)));
    }
    script.push_str(ENV_HEREDOC);
    script.push('\n');
    script
}

fn valid_name(name: &str) -> bool {
    let mut characters = name.chars();
    characters
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && characters.all(|character| character.is_ascii_alphanumeric() || character == '_')
}

fn quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn output_text(output: &ToolOutput) -> &str {
    match &output.output {
        nanocode::tool_contract::ToolOutputBody::Text(text) => text,
        nanocode::tool_contract::ToolOutputBody::Content(_) => "non-text output",
    }
}

fn description(summary: &Summary, already_attached: bool) -> String {
    let mut text = format!(
        "Hand `{}` is {}",
        summary.hand_id,
        if already_attached {
            "already checked out"
        } else {
            "checked out"
        }
    );
    if let Some(size) = summary.size
        && size != Size::Default
    {
        text.push_str(&format!(" ({})", size.as_str()));
    }
    if let Some(expires_at) = &summary.expires_at {
        text.push_str(&format!(
            "; unless it is used, it is deleted at {expires_at}"
        ));
    }
    text.push_str(
        ".\nThis conversation's `exec` cells now run on it; call its tools from inside a cell, \
         for example `return await tools.exec_command({ cmd: \"ls\" })`. It keeps its files \
         across turns while it lives.",
    );
    if let Some(description) = &summary.description {
        if let Some(workspace) = description.get("workspace").and_then(Value::as_str) {
            text.push_str(&format!("\nWorking directory: {workspace}"));
        }
        if let Some(tools) = description.get("tools").and_then(Value::as_array) {
            let names = tools.iter().filter_map(Value::as_str).collect::<Vec<_>>();
            if !names.is_empty() {
                text.push_str(&format!("\nTools: {}", names.join(", ")));
            }
        }
        if let Some(environment) = description.get("environment")
            && let (Some(platform), Some(shell)) = (
                environment.get("platform").and_then(Value::as_str),
                environment.get("shell").and_then(Value::as_str),
            )
        {
            text.push_str(&format!("\n{platform}, {shell}"));
        }
    }
    text
}

fn attach_error(lease: &Lease, error: &nanocode::AttachmentError) -> String {
    match error {
        nanocode::AttachmentError::Authentication(_) => {
            "The hand refused this lease's token; it was not attached.".to_owned()
        }
        nanocode::AttachmentError::Transport(_) | nanocode::AttachmentError::Timeout { .. } => {
            format!(
                "The hand at {} is not reachable; it was not attached.",
                lease.url
            )
        }
        other => format!("The hand could not be attached: {other}"),
    }
}

fn lease_failure(status: StatusCode, message: &str) -> String {
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => EXPIRED.to_owned(),
        StatusCode::SERVICE_UNAVAILABLE => NOT_READY.to_owned(),
        StatusCode::NOT_FOUND => {
            "Hands are not enabled on the hand service, so no hand was checked out.".to_owned()
        }
        _ if message.is_empty() => {
            format!(
                "The hand service failed this request (HTTP {}).",
                status.as_u16()
            )
        }
        _ => format!(
            "The hand service failed this request (HTTP {}): {message}",
            status.as_u16()
        ),
    }
}

/// A loopback relay in front of a hand.
///
/// nanocode's plaintext attachment targets must be literal loopback hosts,
/// while the lease names the hand by its pod IP. The relay forwards the
/// WebSocket bytes unchanged; the hand token still authenticates the
/// handshake. It serves one connection; dropping it closes that connection.
struct Relay {
    /// `ws://127.0.0.1:<port>/`, what the runner pool connects to.
    endpoint: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Hands {
    /// Open a loopback relay to the hand at `url`.
    async fn relay(&self, url: &str) -> Result<Relay, String> {
        let (host, port) = endpoint_parts(url)?;
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let url = url.to_owned();
        let task = self.runtime.spawn(async move {
            let Ok(addresses) = tokio::net::lookup_host((host.as_str(), port)).await else {
                let _ = sender.send(Err(format!("The hand at {url} cannot be resolved.")));
                return;
            };
            let Some(upstream) = addresses.into_iter().next() else {
                let _ = sender.send(Err(format!("The hand at {url} has no address.")));
                return;
            };
            let listener =
                match tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await {
                    Ok(listener) => listener,
                    Err(error) => {
                        let _ = sender.send(Err(format!("The hand relay cannot listen: {error}")));
                        return;
                    }
                };
            let Ok(local) = listener.local_addr() else {
                let _ = sender.send(Err("The hand relay has no address.".to_owned()));
                return;
            };
            if sender.send(Ok(local)).is_err() {
                return;
            }
            // nanocode dials a hand once and never redials it (a reconnect is
            // a new checkout with a new relay), so the relay serves exactly
            // one connection: the listener closes as soon as it is accepted,
            // and the task ends with the connection.
            let Ok((mut downstream, _)) = listener.accept().await else {
                return;
            };
            drop(listener);
            let Ok(mut upstream) = tokio::net::TcpStream::connect(upstream).await else {
                return;
            };
            let _ = tokio::io::copy_bidirectional(&mut downstream, &mut upstream).await;
        });
        let local = receiver
            .await
            .map_err(|_| "The hand relay stopped before it listened.".to_owned())??;
        Ok(Relay {
            endpoint: format!("ws://{local}/"),
            task,
        })
    }
}

/// The host and port of a hand's `ws://` endpoint.
fn endpoint_parts(url: &str) -> Result<(String, u16), String> {
    let invalid = || format!("The lease names an unusable hand endpoint: {url}");
    let parsed = url::Url::parse(url).map_err(|_| invalid())?;
    if parsed.scheme() != "ws" {
        return Err(format!(
            "The lease's hand endpoint uses {}; the brain relays plaintext ws:// only.",
            parsed.scheme()
        ));
    }
    let host = parsed
        .host_str()
        .map(|host| {
            host.trim_start_matches('[')
                .trim_end_matches(']')
                .to_owned()
        })
        .ok_or_else(invalid)?;
    let port = parsed.port_or_known_default().ok_or_else(invalid)?;
    Ok((host, port))
}

enum Reply {
    /// A successful response, with its JSON body.
    Ok(Value),
    /// A non-2xx status and the body's error message.
    Status(StatusCode, String),
}

impl Hands {
    /// One lease API call, on the tokio runtime, from any executor.
    async fn request(
        &self,
        method: reqwest::Method,
        url: &str,
        token: &HandsToken,
        body: Option<Value>,
        timeout: Duration,
    ) -> Result<Reply, String> {
        let client = self.client.clone();
        let url = url.to_owned();
        let bearer = token.token.clone();
        let task = self.runtime.spawn(async move {
            let mut request = client
                .request(method, &url)
                .bearer_auth(&bearer)
                .timeout(timeout);
            if let Some(body) = body {
                request = request.json(&body);
            }
            let unreachable = |error: reqwest::Error| {
                if error.is_timeout() {
                    format!(
                        "The hand service did not answer within {} s.",
                        timeout.as_secs()
                    )
                } else {
                    format!("The hand service is unreachable: {}", without_url(&error))
                }
            };
            let mut response = request.send().await.map_err(unreachable)?;
            let status = response.status();
            if response
                .content_length()
                .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
            {
                return Err(too_large());
            }
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(unreachable)? {
                if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
                    return Err(too_large());
                }
                bytes.extend_from_slice(&chunk);
            }
            if !status.is_success() {
                return Ok(Reply::Status(status, error_message(&bytes)));
            }
            serde_json::from_slice(&bytes)
                .map(Reply::Ok)
                .map_err(|error| format!("The hand service answered unreadable JSON: {error}"))
        });
        AbortOnDrop(task)
            .await
            .map_err(|error| format!("The hand service call did not finish: {error}"))?
    }
}

fn too_large() -> String {
    format!(
        "The hand service's answer is larger than {} KiB.",
        MAX_RESPONSE_BYTES / 1024
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::codemode::Running;
    use axum::{
        Json, Router,
        extract::{Path as AxumPath, State},
        http::{HeaderMap, StatusCode as AxumStatus},
        response::IntoResponse,
        routing::post,
    };
    use nanocode::CodeModeHost as _;
    use std::path::PathBuf;

    /// A thread's running turn, fixed for a test.
    struct Fixed(Option<Running>);

    impl Turns for Fixed {
        fn running(
            &self,
        ) -> Pin<Box<dyn Future<Output = Result<Option<Running>, String>> + Send + '_>> {
            let running = self.0.clone();
            Box::pin(async move { Ok(running) })
        }
    }

    fn now_secs() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs() as i64)
    }

    fn hands_token(token: &str, expires_at: i64) -> HandsToken {
        HandsToken {
            token: token.into(),
            expires_at,
            principal: "prn_channel".into(),
        }
    }

    fn running(request_id: &str, hands_token: Option<HandsToken>) -> Running {
        Running {
            request_id: request_id.into(),
            token: None,
            hands_token,
        }
    }

    fn executor() -> nanocode_executor::Runtime {
        nanocode_executor::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn the_environment_script_is_literal_and_shell_quoted() {
        let env = BTreeMap::from([
            ("GITHUB_TOKEN".to_owned(), "ghp_placeholder".to_owned()),
            ("ODD".to_owned(), "it's".to_owned()),
            ("not-a-name".to_owned(), "x".to_owned()),
        ]);
        let script = env_script(&env);
        assert!(
            script.starts_with("mkdir -p \"$(dirname $HOME/.centaur/env.sh)\" && cat > $HOME/.centaur/env.sh <<'CENTAUR_HAND_ENV_EOF'\n"),
            "{script}"
        );
        assert!(script.contains("export GITHUB_TOKEN='ghp_placeholder'\n"));
        assert!(script.contains("export ODD='it'\\''s'\n"));
        assert!(!script.contains("not-a-name"), "{script}");
        assert!(script.ends_with("CENTAUR_HAND_ENV_EOF\n"));
    }

    #[test]
    fn the_shell_tool_is_found_by_name() {
        let definitions = |names: &[&str]| {
            names
                .iter()
                .map(|name| ToolDefinition::function(*name, "", json!({"type": "object"})))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            shell_tool(&definitions(&["Read", "exec_command", "Bash"])),
            Some(("exec_command", "cmd"))
        );
        assert_eq!(
            shell_tool(&definitions(&["Read", "Bash"])),
            Some(("Bash", "command"))
        );
        assert_eq!(shell_tool(&definitions(&["Read"])), None);
    }

    #[test]
    fn hands_are_off_when_the_url_is_unset() {
        assert_eq!(settings(|_| None), None);
        assert_eq!(settings(|_| Some("  ".into())), None);
        assert_eq!(
            settings(|_| Some("http://api-rs:8080/".into())).as_deref(),
            Some("http://api-rs:8080")
        );
    }

    #[test]
    fn lease_failures_are_readable() {
        assert_eq!(lease_failure(StatusCode::UNAUTHORIZED, ""), EXPIRED);
        assert_eq!(
            lease_failure(StatusCode::SERVICE_UNAVAILABLE, ""),
            NOT_READY
        );
        assert!(lease_failure(StatusCode::INTERNAL_SERVER_ERROR, "boom").contains("boom"));
    }

    /// Checkout needs the running turn's live hands token; without one it
    /// refuses before calling the lease API.
    #[test]
    fn checkout_needs_a_running_turn_with_a_live_hands_token() {
        let tokio_runtime = tokio::runtime::Runtime::new().unwrap();
        let seen = Seen::default();
        let api = tokio_runtime.block_on(fake_api(None, 503, seen.clone()));
        let hands =
            Arc::new(Hands::new(&format!("http://{api}"), tokio_runtime.handle().clone()).unwrap());
        let executor = executor();
        for (running, expected) in [
            (None, UNAVAILABLE),
            (Some(running("exe_1", None)), UNAVAILABLE),
            (
                Some(running(
                    "exe_1",
                    Some(hands_token("hands-token", now_secs() - 1)),
                )),
                EXPIRED,
            ),
        ] {
            let thread = hands.thread("thread-1", "session-1", Arc::new(Fixed(running)));
            thread.bind(RunnerPool::new());
            let tool = thread.tool();
            let output = executor.block_on(async {
                tool.execute(
                    ToolInput::Function(serde_json::value::to_raw_value(&json!({})).unwrap()),
                    ToolContext::new("luna", "session-1", "call-1", &[], usize::MAX),
                )
                .await
                .unwrap()
            });
            assert!(!output.success);
            assert_eq!(output_text(&output), expected);
        }
        assert!(seen.calls().is_empty(), "no lease call: {seen:?}");
    }

    /// The whole path against a real nanocode hand on localhost: checkout
    /// attaches through the runtime's runner pool and selects the hand for the
    /// session; a cell runs there; a later turn's checkout returns the same
    /// hand over the same connection; and a restarted brain (a new runtime)
    /// finds the same hand, files included, through the lease API.
    #[test]
    fn a_threads_hand_persists_across_turns_and_restarts() {
        let tokio_runtime = tokio::runtime::Runtime::new().unwrap();
        let executor = executor();
        let (endpoint, workspace, home) = start_hand(&executor);
        let seen = Seen::default();
        let api = tokio_runtime.block_on(fake_api(Some(lease_json(&endpoint)), 200, seen.clone()));
        let hands =
            Arc::new(Hands::new(&format!("http://{api}"), tokio_runtime.handle().clone()).unwrap());
        let token = hands_token("hands-token", now_secs() + 600);
        let log: Arc<dyn Turns> = Arc::new(Fixed(Some(running("exe_1", Some(token.clone())))));

        let first_pool = RunnerPool::new();
        let thread = hands.thread("thread-1", "session-1", Arc::clone(&log));
        thread.bind(first_pool.clone());
        executor.block_on(async {
            let checked_out = thread.checkout(None, &token).await.unwrap();
            assert!(
                checked_out.contains("Hand `hnd_1` is checked out"),
                "{checked_out}"
            );
            assert!(checked_out.contains("exec_command"), "{checked_out}");
            assert_eq!(
                first_pool.code_mode_executors().selection("session-1"),
                ExecutorSelection::Executor("hnd_1".into())
            );
            run_cell(&first_pool, "touch kept").await;

            // A later turn checks out again: the same hand, no reconnect.
            let again = thread.checkout(None, &token).await.unwrap();
            assert!(again.contains("already checked out"), "{again}");
            assert_eq!(first_pool.code_mode_executors().names().len(), 1);

            // The brain process goes away.
            thread.detach(&first_pool, None).await;
        });

        // A restarted brain: a new runtime pool and thread state. Checkout
        // finds the thread's live hand through the lease API.
        let second_pool = RunnerPool::new();
        let restarted = hands.thread("thread-1", "session-1", log);
        restarted.bind(second_pool.clone());
        executor.block_on(async {
            let checked_out = restarted.checkout(None, &token).await.unwrap();
            assert!(checked_out.contains("hnd_1"), "{checked_out}");
            let listing = run_cell(&second_pool, "ls").await;
            assert!(
                listing.contains("kept"),
                "the workspace survived: {listing}"
            );
        });

        // The lease's placeholders are on the hand, and nothing secret is.
        let env = std::fs::read_to_string(home.path().join(".centaur/env.sh")).unwrap();
        assert!(
            env.contains("export GITHUB_TOKEN='ghp_placeholder'"),
            "{env}"
        );
        assert!(!env.contains("hand-token"), "{env}");
        assert!(workspace.path().join("kept").exists());
        let posts = seen
            .calls()
            .into_iter()
            .filter(|call| call.0 == format!("POST {LEASES_PATH}"))
            .collect::<Vec<_>>();
        assert_eq!(posts.len(), 3, "every checkout asks the lease API");
        assert!(posts.iter().all(|call| call.1 == "Bearer hands-token"));
    }

    /// A turn start extends the lease once per interval, and lets go of the
    /// hand locally when the lease API says the lease is gone.
    #[test]
    fn turn_start_touches_the_lease_and_drops_a_gone_hand() {
        let tokio_runtime = tokio::runtime::Runtime::new().unwrap();
        let executor = executor();
        let (endpoint, _workspace, _home) = start_hand(&executor);
        let seen = Seen::default();
        let touch_status = Arc::new(Mutex::new(200u16));
        let api = tokio_runtime.block_on(fake_api_with_touch(
            Some(lease_json(&endpoint)),
            200,
            Arc::clone(&touch_status),
            seen.clone(),
        ));
        let hands =
            Arc::new(Hands::new(&format!("http://{api}"), tokio_runtime.handle().clone()).unwrap());
        let token = hands_token("hands-token", now_secs() + 600);
        let pool = RunnerPool::new();
        let mut thread = hands.thread(
            "thread-1",
            "session-1",
            Arc::new(Fixed(Some(running("exe_2", Some(token.clone()))))),
        );
        Arc::get_mut(&mut thread).unwrap().touch_interval = Duration::ZERO;
        thread.bind(pool.clone());
        executor.block_on(async {
            thread.checkout(None, &token).await.unwrap();
            thread.turn_started(thread.epoch()).await;
            assert!(thread.slot().is_some(), "a live lease stays attached");

            *touch_status.lock().unwrap() = 404;
            thread.turn_started(thread.epoch()).await;
            assert!(thread.slot().is_none(), "a gone lease is let go");
            assert!(pool.code_mode_executors().names().is_empty());
            assert_eq!(
                pool.code_mode_executors().selection("session-1"),
                ExecutorSelection::Local
            );
        });
        let touches = seen
            .calls()
            .into_iter()
            .filter(|call| call.0 == "POST /api/hands/leases/{lease_id}/touch")
            .collect::<Vec<_>>();
        assert_eq!(touches.len(), 2, "{seen:?}");
        assert_eq!(touches[0].1, "Bearer hands-token");
        assert_eq!(touches[0].2, json!("hls_1"));
    }

    /// A running turn that may not use the hand (no hands token, an expired
    /// one, or one for another principal) lets it go, and leaves the lease
    /// alone.
    #[test]
    fn a_turn_without_access_to_the_hand_lets_it_go() {
        let tokio_runtime = tokio::runtime::Runtime::new().unwrap();
        let executor = executor();
        let (endpoint, _workspace, _home) = start_hand(&executor);
        let seen = Seen::default();
        let api = tokio_runtime.block_on(fake_api(Some(lease_json(&endpoint)), 200, seen.clone()));
        let hands =
            Arc::new(Hands::new(&format!("http://{api}"), tokio_runtime.handle().clone()).unwrap());
        let token = hands_token("hands-token", now_secs() + 600);
        let other_principal = HandsToken {
            principal: "prn_other".into(),
            ..token.clone()
        };
        let expired = hands_token("hands-token", now_secs() - 1);
        for turn in [
            Some(running("exe_2", None)),
            Some(running("exe_2", Some(expired))),
            Some(running("exe_2", Some(other_principal))),
        ] {
            let pool = RunnerPool::new();
            let log = Arc::new(Mutex::new(Some(running("exe_1", Some(token.clone())))));
            let thread = hands.thread("thread-1", "session-1", Arc::new(Shared(Arc::clone(&log))));
            thread.bind(pool.clone());
            executor.block_on(async {
                thread.checkout(None, &token).await.unwrap();
                *log.lock().unwrap() = turn.clone();
                thread.turn_started(thread.epoch()).await;
                assert!(thread.slot().is_none(), "{turn:?} kept the hand");
                assert!(pool.code_mode_executors().names().is_empty());
                assert_eq!(
                    pool.code_mode_executors().selection("session-1"),
                    ExecutorSelection::Local
                );
            });
        }
        assert!(
            seen.calls()
                .iter()
                .all(|call| call.0 == format!("POST {LEASES_PATH}")),
            "letting a hand go locally never releases or touches its lease: {seen:?}"
        );
    }

    /// From the moment a turn starts until its access is confirmed, nothing
    /// reaches the hand: cells are not routed to it, and a call that names it
    /// is refused. A confirmed turn restores both; when the turn already ended
    /// the hand stays attached and held back for the next turn.
    #[test]
    fn a_starting_turn_is_held_back_until_its_access_is_confirmed() {
        let tokio_runtime = tokio::runtime::Runtime::new().unwrap();
        let executor = executor();
        let (endpoint, workspace, _home) = start_hand(&executor);
        let seen = Seen::default();
        let api = tokio_runtime.block_on(fake_api(Some(lease_json(&endpoint)), 200, seen.clone()));
        let hands =
            Arc::new(Hands::new(&format!("http://{api}"), tokio_runtime.handle().clone()).unwrap());
        let token = hands_token("hands-token", now_secs() + 600);
        let log = Arc::new(Mutex::new(Some(running("exe_1", Some(token.clone())))));
        let pool = RunnerPool::new();
        let thread = hands.thread("thread-1", "session-1", Arc::new(Shared(Arc::clone(&log))));
        thread.bind(pool.clone());
        executor.block_on(async {
            thread.checkout(None, &token).await.unwrap();
            let hand = ExecutorSelection::Executor("hnd_1".into());
            assert_eq!(pool.code_mode_executors().selection("session-1"), hand);

            // The next turn starts: held back before anything else runs.
            let epoch = thread.suspend();
            assert_eq!(
                pool.code_mode_executors().selection("session-1"),
                ExecutorSelection::Local
            );
            let named = pool
                .code_mode_executors()
                .call_on(
                    "hnd_1",
                    "exec_command",
                    json!({"cmd": "touch named"}),
                    ToolContext::new("luna", "session-1", "call", &[], usize::MAX),
                )
                .await;
            assert!(
                !named.success,
                "a call naming the hand ran: {}",
                output_text(&named)
            );
            assert!(
                output_text(&named).contains("may not use the hand"),
                "{}",
                output_text(&named)
            );
            assert!(!workspace.path().join("named").exists());

            // Its access is confirmed: routed and callable again.
            thread.turn_started(epoch).await;
            assert_eq!(pool.code_mode_executors().selection("session-1"), hand);
            run_cell(&pool, "touch confirmed").await;
            assert!(workspace.path().join("confirmed").exists());

            // A turn that already ended by the time of the check: the hand
            // stays attached but held back.
            let epoch = thread.suspend();
            *log.lock().unwrap() = None;
            thread.turn_started(epoch).await;
            assert!(thread.slot().is_some());
            assert_eq!(
                pool.code_mode_executors().selection("session-1"),
                ExecutorSelection::Local
            );
        });
    }

    /// A slow check from an earlier turn never admits a later one: only the
    /// check for the turn that is running now can route to the hand.
    #[test]
    fn a_stale_check_from_an_earlier_turn_admits_nothing() {
        let tokio_runtime = tokio::runtime::Runtime::new().unwrap();
        let executor = executor();
        let (endpoint, _workspace, _home) = start_hand(&executor);
        let seen = Seen::default();
        let api = tokio_runtime.block_on(fake_api(Some(lease_json(&endpoint)), 200, seen.clone()));
        let hands =
            Arc::new(Hands::new(&format!("http://{api}"), tokio_runtime.handle().clone()).unwrap());
        let token = hands_token("hands-token", now_secs() + 600);
        let pool = RunnerPool::new();
        let thread = hands.thread(
            "thread-1",
            "session-1",
            Arc::new(Fixed(Some(running("exe_1", Some(token.clone()))))),
        );
        thread.bind(pool.clone());
        executor.block_on(async {
            thread.checkout(None, &token).await.unwrap();
            // Turn N starts; its check is slow. Turn N+1 starts before it
            // lands.
            let turn_n = thread.suspend();
            let turn_next = thread.suspend();

            // Turn N's check finally lands: stale, so nothing is admitted.
            thread.turn_started(turn_n).await;
            assert_eq!(
                pool.code_mode_executors().selection("session-1"),
                ExecutorSelection::Local
            );
            assert!(!thread.admitted.load(Ordering::Acquire));

            // Turn N+1's own check admits it.
            thread.turn_started(turn_next).await;
            assert_eq!(
                pool.code_mode_executors().selection("session-1"),
                ExecutorSelection::Executor("hnd_1".into())
            );
            assert!(thread.admitted.load(Ordering::Acquire));
        });
    }

    /// A session log whose running turn a test changes.
    struct Shared(Arc<Mutex<Option<Running>>>);

    impl Turns for Shared {
        fn running(
            &self,
        ) -> Pin<Box<dyn Future<Output = Result<Option<Running>, String>> + Send + '_>> {
            let running = self.0.lock().unwrap().clone();
            Box::pin(async move { Ok(running) })
        }
    }

    /// A hand whose connection dropped is reattached by the next checkout.
    #[test]
    fn checkout_reattaches_a_dropped_hand() {
        let tokio_runtime = tokio::runtime::Runtime::new().unwrap();
        let executor = executor();
        let (endpoint, _workspace, _home) = start_hand(&executor);
        let seen = Seen::default();
        let api = tokio_runtime.block_on(fake_api(Some(lease_json(&endpoint)), 200, seen.clone()));
        let hands =
            Arc::new(Hands::new(&format!("http://{api}"), tokio_runtime.handle().clone()).unwrap());
        let token = hands_token("hands-token", now_secs() + 600);
        let pool = RunnerPool::new();
        let thread = hands.thread("thread-1", "session-1", Arc::new(Fixed(None)));
        thread.bind(pool.clone());
        executor.block_on(async {
            thread.checkout(None, &token).await.unwrap();
            let stale = thread.attached_generation().unwrap();
            pool.disconnect("hnd_1").await.unwrap();
            assert!(pool.code_mode_executors().get("hnd_1").is_none());
            let again = thread.checkout(None, &token).await.unwrap();
            assert!(again.contains("Hand `hnd_1` is checked out"), "{again}");
            // A decision about the dropped attachment of the same lease never
            // detaches the reattachment.
            thread.detach(&pool, Some(stale)).await;
            assert!(
                thread.slot().is_some(),
                "the stale detach left the new attachment"
            );
            let output = run_cell(&pool, "echo reattached").await;
            assert!(output.contains("reattached"), "{output}");
        });
    }

    /// Checkout is a direct tool only: a Code Mode cell cannot call it.
    #[test]
    fn checkout_is_not_callable_from_a_code_mode_cell() {
        use nanocode::{Tools, code_mode::runtime::ToolRuntime, tools::ToolExposure};

        let tokio_runtime = tokio::runtime::Runtime::new().unwrap();
        let hands =
            Arc::new(Hands::new("http://127.0.0.1:1", tokio_runtime.handle().clone()).unwrap());
        let thread = hands.thread("thread-1", "session-1", Arc::new(Fixed(None)));
        let tool = thread.tool();
        let tools = Tools::builder()
            .without_defaults()
            .exposure(ToolExposure::DirectAndCodeMode)
            .tool_with_exposure(tool, ToolExposure::DirectOnly)
            .build()
            .unwrap();
        let workspace = tempfile::tempdir().unwrap();
        executor().block_on(async {
            let runtime =
                ToolRuntime::new_with_tools(workspace.path().to_path_buf(), Vec::new(), &tools);
            let execution = runtime
                .execute_code(
                    "await tools.centaur_hand_checkout({}); 'done'",
                    ToolContext::new("luna", "session-1", "cell-1", &[], usize::MAX),
                )
                .await
                .unwrap();
            assert!(
                !execution.success,
                "checkout ran from a cell: {:?}",
                execution.output
            );
        });
    }

    /// Dropping the relay closes an open connection, not just its listener.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_the_relay_closes_an_open_connection() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_address = upstream.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = upstream.accept().await.unwrap();
            socket.write_all(b"hello").await.unwrap();
            let mut byte = [0u8; 1];
            let _ = socket.read(&mut byte).await;
        });
        let hands = Hands::new("http://127.0.0.1:1", tokio::runtime::Handle::current()).unwrap();
        let relay = hands
            .relay(&format!("ws://{upstream_address}/"))
            .await
            .unwrap();
        let local = relay
            .endpoint
            .trim_start_matches("ws://")
            .trim_end_matches('/')
            .to_owned();
        let mut client = tokio::net::TcpStream::connect(local).await.unwrap();
        let mut greeting = [0u8; 5];
        client.read_exact(&mut greeting).await.unwrap();
        assert_eq!(&greeting, b"hello");

        drop(relay);
        let closed = tokio::time::timeout(Duration::from_secs(2), client.read(&mut greeting)).await;
        match closed {
            Ok(Ok(0)) | Ok(Err(_)) => {}
            Ok(Ok(read)) => panic!("the dropped relay left the connection open ({read} bytes)"),
            Err(_) => panic!("the dropped relay did not close the connection"),
        }
    }

    /// The lease API is called with the turn's hands token, and the hand's
    /// own bearer never shows in debug output.
    #[test]
    fn the_lease_api_carries_the_hands_token() {
        let tokio_runtime = tokio::runtime::Runtime::new().unwrap();
        let seen = Seen::default();
        let address = tokio_runtime.block_on(fake_api(
            Some(lease_json("ws://127.0.0.1:1")),
            200,
            seen.clone(),
        ));
        let hands = Arc::new(
            Hands::new(&format!("http://{address}"), tokio_runtime.handle().clone()).unwrap(),
        );
        let thread = hands.thread("thread-1", "session-1", Arc::new(Fixed(None)));
        let lease = executor().block_on(async {
            thread
                .lease(
                    &hands_token("turn-token", now_secs() + 600),
                    Some(Size::Large),
                )
                .await
                .unwrap()
        });
        assert_eq!(lease.lease_id, "hls_1");
        assert_eq!(lease.principal, "prn_channel");
        assert_eq!(lease.env["GITHUB_TOKEN"], "ghp_placeholder");
        assert!(
            !format!("{lease:?}").contains("hand-token"),
            "the debug form hides the hand token"
        );
        let calls = seen.calls();
        assert_eq!(calls[0].0, format!("POST {LEASES_PATH}"));
        assert_eq!(calls[0].1, "Bearer turn-token");
        assert_eq!(calls[0].2, json!({"size": "large"}));
    }

    /// A refused lease reads as a tool error, not a panic.
    #[test]
    fn a_refused_lease_is_a_tool_error() {
        let tokio_runtime = tokio::runtime::Runtime::new().unwrap();
        let seen = Seen::default();
        let address = tokio_runtime.block_on(fake_api(None, 503, seen.clone()));
        let hands = Arc::new(
            Hands::new(&format!("http://{address}"), tokio_runtime.handle().clone()).unwrap(),
        );
        let thread = hands.thread("thread-1", "session-1", Arc::new(Fixed(None)));
        thread.bind(RunnerPool::new());
        let message = executor().block_on(async {
            thread
                .checkout(None, &hands_token("turn-token", now_secs() + 600))
                .await
                .unwrap_err()
        });
        assert_eq!(message, NOT_READY);
        assert_eq!(seen.calls()[0].2, json!({}));
    }

    /// Run one shell command in a cell routed to the session's hand, and
    /// return the cell's output as text.
    async fn run_cell(pool: &RunnerPool, command: &str) -> String {
        let context = ToolContext::new("luna", "session-1", "cell", &[], usize::MAX);
        let source = format!(
            "return await tools.exec_command({{ cmd: {} }});",
            serde_json::to_string(command).unwrap()
        );
        let cell = pool
            .code_mode_executors()
            .execute(&source, context)
            .await
            .unwrap();
        assert!(cell.success, "the cell ran on the hand: {:?}", cell.output);
        format!("{:?}", cell.output)
    }

    /// Start a real nanocode hand on localhost. Its shell runs with `HOME`
    /// pointed at a temp directory so the environment file lands there.
    fn start_hand(
        executor: &nanocode_executor::Runtime,
    ) -> (String, tempfile::TempDir, tempfile::TempDir) {
        let workspace = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let home_path = home.path().to_path_buf();

        // nanocode's process tools refuse to spawn until a shell is chosen;
        // the hand daemon selects bash, so the test hand does the same.
        let shell = if std::path::Path::new("/bin/bash").exists() {
            PathBuf::from("/bin/bash")
        } else {
            PathBuf::from("/bin/sh")
        };
        let _ = nanocode_home::shell::choose(nanocode_home::shell::Shell::psh(shell, Vec::new()));

        let (address_sender, address_receiver) = std::sync::mpsc::channel();
        let tools = nanocode::hand::tools_with(
            workspace.path().to_path_buf(),
            nanocode::hand::HandFiles::Machine,
        )
        .unwrap()
        .into_builder()
        .process_environment([("HOME", home_path.as_os_str())])
        .build()
        .unwrap();
        let hand =
            nanocode::hand::Hand::listen("127.0.0.1:0".parse().unwrap(), "hand-token", tools)
                .name("hand-test")
                .directory(workspace.path().to_path_buf());
        executor.spawn(async move {
            let _ = hand
                .run(move |event| {
                    if let nanocode::hand::HandEvent::Listening { endpoint } = event {
                        let _ = address_sender.send(endpoint);
                    }
                })
                .await;
        });
        let endpoint = address_receiver
            .recv_timeout(Duration::from_secs(30))
            .expect("the hand listens");
        (endpoint, workspace, home)
    }

    /// What the fake lease API saw: route, authorization, and body.
    #[derive(Clone, Debug, Default)]
    pub(crate) struct Seen(Arc<Mutex<Vec<(String, String, Value)>>>);

    impl Seen {
        fn push(&self, route: &str, headers: &HeaderMap, body: Value) {
            let authorization = headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            self.0
                .lock()
                .unwrap()
                .push((route.to_owned(), authorization, body));
        }

        pub(crate) fn calls(&self) -> Vec<(String, String, Value)> {
            self.0.lock().unwrap().clone()
        }
    }

    /// The fake lease API's settings, shared by its handlers.
    #[derive(Clone)]
    struct Api {
        lease: Option<Value>,
        status: u16,
        touch_status: Arc<Mutex<u16>>,
        seen: Seen,
    }

    pub(crate) async fn fake_api(
        lease: Option<Value>,
        status: u16,
        seen: Seen,
    ) -> std::net::SocketAddr {
        fake_api_with_touch(lease, status, Arc::new(Mutex::new(200)), seen).await
    }

    async fn fake_api_with_touch(
        lease: Option<Value>,
        status: u16,
        touch_status: Arc<Mutex<u16>>,
        seen: Seen,
    ) -> std::net::SocketAddr {
        async fn checkout(
            State(api): State<Api>,
            headers: HeaderMap,
            body: Option<Json<Value>>,
        ) -> impl IntoResponse {
            api.seen.push(
                &format!("POST {LEASES_PATH}"),
                &headers,
                body.map(|Json(body)| body).unwrap_or(Value::Null),
            );
            (
                AxumStatus::from_u16(api.status).unwrap(),
                Json(
                    api.lease
                        .unwrap_or_else(|| json!({"error": "no hand is ready"})),
                ),
            )
        }
        async fn touch(
            State(api): State<Api>,
            AxumPath(lease_id): AxumPath<String>,
            headers: HeaderMap,
        ) -> impl IntoResponse {
            api.seen.push(
                "POST /api/hands/leases/{lease_id}/touch",
                &headers,
                json!(lease_id),
            );
            let status = *api.touch_status.lock().unwrap();
            let body = if status == 200 {
                json!({"expires_at": "2026-11-25T20:00:00Z"})
            } else {
                json!({"error": "no such hand lease"})
            };
            (AxumStatus::from_u16(status).unwrap(), Json(body))
        }
        let router = Router::new()
            .route(LEASES_PATH, post(checkout))
            .route("/api/hands/leases/{lease_id}/touch", post(touch))
            .with_state(Api {
                lease,
                status,
                touch_status,
                seen,
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        address
    }

    pub(crate) fn lease_json(url: &str) -> Value {
        json!({
            "lease_id": "hls_1",
            "hand_id": "hnd_1",
            "principal": "prn_channel",
            "size": "default",
            "url": url,
            "token": "hand-token",
            "env": {"GITHUB_TOKEN": "ghp_placeholder"},
            "expires_at": "2026-11-25T19:00:00Z",
        })
    }
}
