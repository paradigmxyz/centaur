//! Hands: a Linux machine that a nanocode turn checks out on demand.
//!
//! A hand is a single-use pod from a warm pool. api-rs leases one with the
//! turn's own hands token, and the brain connects to it over nanocode's hand
//! protocol. The hand belongs to exactly that turn: `centaur_hand_checkout`
//! connects through a private runner pool, selects the hand for this session's
//! cells, and writes the lease's placeholder environment to
//! `~/.centaur/env.sh` on the hand. When the turn ends the brain disconnects
//! the hand and deletes the lease; nothing about a hand survives its turn.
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
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use nanocode::{
    CodeModeExecution, CodeModeHost, CodeModeHostError, CodeModeObserver, ExecutorSelection,
    HandCapability, HandDescription, HandEnvironment, HandHostInfo, HandPermission, HostFuture,
    Runner, RunnerPool,
    tool_contract::{Tool, ToolContext, ToolDefinition, ToolInput, ToolOutput, ToolResult},
    turnlog::{EffectClass, Effects},
};
use nanocode_code_mode::embedded::{EmbeddedToolMode, JobNotices};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::codemode::{self, HandsToken, Turns};

/// The api-rs base URL; hands are off when unset.
pub const URL_ENV: &str = "CENTAUR_HANDS_URL";
pub const CHECKOUT: &str = "centaur_hand_checkout";

/// Long enough for a pool miss, which may create and wait for a hand.
const LEASE_TIMEOUT: Duration = Duration::from_secs(120);
const DELETE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

const LEASES_PATH: &str = "/api/hands/leases";

/// The environment file the hand image sources from every shell.
const ENV_FILE: &str = "$HOME/.centaur/env.sh";
const ENV_HEREDOC: &str = "CENTAUR_HAND_ENV_EOF";

pub const UNAVAILABLE: &str = "Hands are not available for this turn.";
pub const EXPIRED: &str = "This turn's hand access expired, so nothing was done to the hand.";
pub const NOT_READY: &str = "No hand is ready right now; try again in a few seconds.";
pub const STALE: &str = "This hand belongs to a different turn; nothing was done to the hand.";
pub const NO_HAND: &str = "No hand is checked out for this turn; call centaur_hand_checkout first.";

pub const INSTRUCTIONS: &str = "Hands: this turn can check out a hand, a Linux machine with a shell, files, git, and network access whose credentials are injected for the turn's principal, by calling `centaur_hand_checkout`. While this turn has a hand checked out, `exec` cells run on it, and its tools are called from inside a cell, for example `return await tools.exec_command({ cmd: \"pwd\" })`; `tools.hands()` lists the attached hand and its tools, and passing `hand: \"<name>\"` to a tool call runs that call on the hand. The hand is released automatically when the turn ends, and the next turn gets a new hand. Check one out only when the task needs a machine of its own.";

type Error = Box<dyn std::error::Error + Send + Sync>;

/// How the session log treats the hand tool. Checkout acts on the pool, whose
/// effects a crash cannot take back, so its call is committed before it runs
/// and an interrupted call is recorded as unknown.
pub fn effects() -> Effects {
    codemode::effects().declare(CHECKOUT, EffectClass::External)
}

/// The brain's hand configuration, from its environment.
pub fn from_env() -> Result<Option<Arc<Hands>>, Error> {
    let Some(base_url) = settings(|name| std::env::var(name).ok())? else {
        return Ok(None);
    };
    Ok(Some(Arc::new(Hands::new(
        &base_url,
        tokio::runtime::Handle::current(),
    )?)))
}

/// The api-rs base URL: `None` when hands are off.
fn settings(lookup: impl Fn(&str) -> Option<String>) -> Result<Option<String>, Error> {
    Ok(lookup(URL_ENV)
        .filter(|value| !value.trim().is_empty())
        .map(|value| value.trim_end_matches('/').to_owned()))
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
            runtime_executors: OnceLock::new(),
            attachment: Arc::new(Mutex::new(None)),
            running: Arc::new(Mutex::new(None)),
            checking_out: AtomicBool::new(false),
        })
    }
}

/// Which hand size to lease.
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
    #[serde(default)]
    execution_id: String,
    principal: String,
    #[serde(default)]
    requester: Option<String>,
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
            .field("execution_id", &self.execution_id)
            .field("principal", &self.principal)
            .field("requester", &self.requester)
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

/// The turn a hand tool call belongs to, with its verified hands token.
#[derive(Clone, Debug)]
pub struct Turn {
    pub thread_key: String,
    pub request_id: String,
    pub token: Option<HandsToken>,
}

/// The hand this turn has attached.
#[derive(Clone, Debug)]
struct Attached {
    lease_id: String,
    hand_id: String,
    execution_id: String,
    principal: String,
    requester: Option<String>,
    size: Option<Size>,
    expires_at: Option<String>,
    /// The hand's own description: platform, shell, working directory, tools.
    description: Option<Value>,
}

/// The one hand a thread has attached, with everything needed to tear it down.
struct Attachment {
    attached: Attached,
    token: HandsToken,
    /// The private pool this hand connects through. It is not the runtime's
    /// pool: the runtime only ever sees the gated host inserted for this hand.
    pool: RunnerPool,
    relay: Option<Relay>,
    host: Arc<GatedHost>,
}

/// One thread's hands: the runtime executors and the one attachment a turn may
/// have.
pub struct ThreadHands {
    hands: Arc<Hands>,
    thread_key: String,
    session_id: String,
    log: Arc<dyn Turns>,
    /// The runtime's Code Mode executors, bound once the runtime exists.
    runtime_executors: OnceLock<nanocode::CodeModeExecutors>,
    /// The thread's one attachment. Never held across an await.
    attachment: Arc<Mutex<Option<Attachment>>>,
    /// The execution last known to be running, for detach decisions that
    /// cannot await the session log.
    running: Arc<Mutex<Option<String>>>,
    /// Keeps two checkouts in one turn from racing, defensively; the tool is
    /// direct-only and not parallel, so normally there is only one.
    checking_out: AtomicBool,
}

impl ThreadHands {
    /// The tools of this thread, as native nanocode tools.
    pub fn tools(self: &Arc<Self>) -> Vec<HandTool> {
        vec![HandTool {
            hands: Arc::clone(self),
        }]
    }

    /// Bind the runtime's Code Mode executors, once the runtime is built.
    pub fn bind(&self, pool: &RunnerPool) {
        if self
            .runtime_executors
            .set(pool.code_mode_executors())
            .is_err()
        {
            warn!(thread_key = %self.thread_key, "the hand runtime was bound twice");
        }
    }

    fn runtime_executors(&self) -> Result<&nanocode::CodeModeExecutors, String> {
        self.runtime_executors
            .get()
            .ok_or_else(|| "The hand runtime is not ready yet; retry in a few seconds.".to_owned())
    }

    fn attached(&self) -> Option<Attached> {
        self.attachment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|attachment| attachment.attached.clone())
    }

    fn remember_running(&self, running: Option<&str>) {
        *self
            .running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = running.map(str::to_owned);
    }

    /// `centaur_hand_checkout`.
    async fn checkout(&self, size: Option<Size>, turn: &Turn) -> Result<String, String> {
        info!(
            thread_key = %turn.thread_key,
            request_id = %turn.request_id,
            "hand checkout requested"
        );
        let token = live_token(turn)?.clone();
        if token.execution_id.is_empty() {
            return Err(
                "This turn's hand access names no execution; nothing was checked out.".to_owned(),
            );
        }
        let execution_id = token.execution_id.clone();
        let _checking = CheckingOut::begin(&self.checking_out)?;

        if let Some(attached) = self.attached() {
            if attached.execution_id == execution_id
                && token.same_identity(&attached.principal, attached.requester.as_deref())
            {
                // Already attached to this turn: the same hand, without
                // leasing another.
                return Ok(description(&attached));
            }
            // A previous turn that never released (or, defensively, another
            // identity): tear it down locally. The lease API retires the old
            // hand when it leases a new one.
            self.remove_and_teardown(&attached.lease_id, &attached.execution_id)
                .await;
        }

        let lease = self.lease(&token, size).await?;
        if lease.execution_id != execution_id {
            let _ = self.delete(&token, &lease.lease_id).await;
            return Err(
                "The hand service returned a lease for another turn; nothing was attached."
                    .to_owned(),
            );
        }
        if !token.same_identity(&lease.principal, lease.requester.as_deref()) {
            let _ = self.delete(&token, &lease.lease_id).await;
            return Err(
                "The hand service returned a lease for another identity; nothing was attached."
                    .to_owned(),
            );
        }
        match self.attach(lease.clone(), token.clone()).await {
            Ok(attached) => Ok(description(&attached)),
            Err(message) => {
                // The hand is unusable; do not leave it leased.
                let _ = self.delete(&token, &lease.lease_id).await;
                Err(message)
            }
        }
    }

    /// Connect to a leased hand, route this session's cells to it, and give it
    /// the lease's placeholder environment.
    async fn attach(&self, lease: Lease, token: HandsToken) -> Result<Attached, String> {
        // nanocode refuses a plaintext attachment whose host is not literal
        // loopback, and a hand is addressed by its pod IP: relay through a
        // local listener.
        let relay = self.hands.relay(&lease.url).await?;
        let pool = RunnerPool::new();
        let runner = Runner::connect(relay.endpoint.as_str())
            .token(lease.token.as_str())
            .name(lease.hand_id.as_str());
        if let Err(error) = pool.connect(runner).await {
            let message = attach_error(&lease, &error);
            drop(relay);
            return Err(message);
        }
        let name: Arc<str> = Arc::from(lease.hand_id.as_str());
        let Some(host) = pool.code_mode_executors().get(&name) else {
            // A runner that is not a Code Mode executor cannot run cells, and
            // a hand's tools live there; do not leave it registered.
            pool.disconnect(&lease.hand_id).await.ok();
            drop(relay);
            return Err(format!(
                "the hand at {} does not speak the hand protocol; nothing was attached",
                lease.url
            ));
        };
        let description = host
            .describe()
            .and_then(|description| serde_json::to_value(description).ok());
        if let Err(message) = self.write_env(&pool, &lease).await {
            pool.disconnect(&lease.hand_id).await.ok();
            drop(relay);
            return Err(message);
        }
        let gate = Arc::new(Gate {
            thread_key: self.thread_key.clone(),
            log: Arc::clone(&self.log),
            attachment: Arc::downgrade(&self.attachment),
            running: Arc::clone(&self.running),
        });
        let gated = Arc::new(GatedHost {
            hand_id: lease.hand_id.clone(),
            inner: host,
            gate,
        });
        let attached = Attached {
            lease_id: lease.lease_id.clone(),
            hand_id: lease.hand_id.clone(),
            execution_id: lease.execution_id.clone(),
            principal: lease.principal.clone(),
            requester: lease.requester.clone(),
            size: lease.size,
            expires_at: lease.expires_at.clone(),
            description,
        };
        let attachment = Attachment {
            attached: attached.clone(),
            token,
            pool,
            relay: Some(relay),
            host: Arc::clone(&gated),
        };
        let (runtime, existing) = {
            let mut slot = self
                .attachment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if slot.is_some() {
                (self.runtime_executors()?.clone(), true)
            } else {
                *slot = Some(attachment);
                (self.runtime_executors()?.clone(), false)
            }
        };
        if existing {
            // Only reachable if a cleanup or another checkout raced this one;
            // the next checkout can try again.
            return Err(
                "Another hand was attached while this one connected; try again.".to_owned(),
            );
        }
        self.remember_running(Some(&attached.execution_id));
        runtime.insert(name.clone(), gated);
        runtime.select(&self.session_id, Some(ExecutorSelection::Executor(name)));
        info!(
            thread_key = %self.thread_key,
            hand_id = %attached.hand_id,
            lease_id = %attached.lease_id,
            execution_id = %attached.execution_id,
            size = attached.size.map_or("default", Size::as_str),
            principal = %attached.principal,
            requester = attached.requester.as_deref().unwrap_or(""),
            "hand checked out"
        );
        Ok(attached)
    }

    /// Write the lease's placeholders where the hand image's shells source
    /// them. Values are placeholders, never real credentials.
    async fn write_env(&self, pool: &RunnerPool, lease: &Lease) -> Result<(), String> {
        let executors = pool.code_mode_executors();
        let host = executors
            .connected(&lease.hand_id)
            .map_err(|error| error.to_string())?;
        let definitions = host
            .tool_definitions(&self.session_id)
            .map_err(|error| error.to_string())?;
        let (name, argument) = shell_tool(&definitions).ok_or_else(|| {
            "The hand has no shell tool, so its environment could not be set up; nothing was attached."
                .to_owned()
        })?;
        let call_id = format!("{}-env", lease.lease_id);
        let context = ToolContext::new("centaur-hand", &self.session_id, &call_id, &[], usize::MAX);
        // This is the brain's own attach step, not a model hand call: it
        // bypasses the model-call gate and runs directly on the private pool's
        // host.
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

    /// The turn ended: release its hand, if it is the one still attached.
    ///
    /// The lease API's expiry and sweeper are the backstop for a brain that
    /// died mid-turn, so this is best effort. It runs without any lock across
    /// its remote calls.
    pub async fn turn_ended(&self) {
        let Some(attached) = self.attached() else {
            return;
        };
        match self.log.running().await {
            Ok(running) => {
                self.remember_running(running.as_ref().map(|running| running.request_id.as_str()))
            }
            Err(error) => {
                warn!(
                    thread_key = %self.thread_key,
                    %error,
                    "cannot confirm the turn ended; leaving the hand to expire"
                );
                return;
            }
        }
        if self
            .running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_deref()
            == Some(attached.execution_id.as_str())
        {
            return;
        }
        self.remove_and_teardown(&attached.lease_id, &attached.execution_id)
            .await;
    }

    /// Remove the expected attachment and tear it down. Only the expected
    /// lease and execution are touched, so a slow cleanup cannot take down a
    /// newer hand.
    async fn remove_and_teardown(&self, lease_id: &str, execution_id: &str) {
        let removed = {
            let mut slot = self
                .attachment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if slot.as_ref().is_some_and(|attachment| {
                attachment.attached.lease_id == lease_id
                    && attachment.attached.execution_id == execution_id
            }) {
                slot.take()
            } else {
                None
            }
        };
        if let Some(attachment) = removed {
            self.teardown(attachment).await;
        }
    }

    /// Disconnect the hand, stop routing this session's cells to it, and
    /// delete its lease.
    async fn teardown(&self, attachment: Attachment) {
        let Attachment {
            attached,
            token,
            pool,
            relay,
            host,
        } = attachment;
        // Cancel the hand's turn work with no observer: nothing from this
        // ended turn is delivered anywhere.
        if let Err(error) = host.cancel_turn(&self.session_id).await {
            warn!(thread_key = %self.thread_key, hand_id = %attached.hand_id, %error, "hand cancel failed");
        }
        if let Ok(executors) = self.runtime_executors() {
            let name: Arc<str> = Arc::from(attached.hand_id.as_str());
            if executors.selection(&self.session_id) == ExecutorSelection::Executor(name.clone()) {
                executors.select(&self.session_id, None);
            }
            executors.remove(&name);
        }
        if let Err(error) = pool.disconnect(&attached.hand_id).await {
            warn!(thread_key = %self.thread_key, hand_id = %attached.hand_id, %error, "hand disconnect failed");
        }
        drop(relay);
        if let Err(message) = self.delete(&token, &attached.lease_id).await {
            warn!(
                thread_key = %self.thread_key,
                lease_id = %attached.lease_id,
                %message,
                "hand lease release failed; it expires on its own"
            );
        }
    }

    async fn lease(&self, token: &HandsToken, size: Option<Size>) -> Result<Lease, String> {
        let url = format!("{}{LEASES_PATH}", self.hands.base_url);
        let body =
            serde_json::to_value(LeaseRequest { size }).map_err(|error| error.to_string())?;
        let reply = self
            .hands
            .request(
                reqwest::Method::POST,
                &url,
                token,
                Some(body),
                LEASE_TIMEOUT,
            )
            .await?;
        match reply {
            Reply::Ok(body) => serde_json::from_value(body)
                .map_err(|error| format!("The hand service answered an unreadable lease: {error}")),
            Reply::Status(status, message) => Err(lease_failure(status, &message)),
            Reply::Accepted => {
                Err("The hand service answered a lease request with 202.".to_owned())
            }
        }
    }

    /// Delete a lease. Success is exactly api-rs's `202 Accepted`: the row is
    /// durably `deleting`, and cleanup continues in the background.
    async fn delete(&self, token: &HandsToken, lease_id: &str) -> Result<(), String> {
        let url = format!(
            "{}{LEASES_PATH}/{}",
            self.hands.base_url,
            urlencoding::encode(lease_id)
        );
        let result = match self
            .hands
            .request(reqwest::Method::DELETE, &url, token, None, DELETE_TIMEOUT)
            .await
        {
            Ok(Reply::Accepted) => Ok(()),
            Ok(Reply::Ok(_)) => {
                Err("the hand service answered the release with 200 instead of 202".to_owned())
            }
            Ok(Reply::Status(StatusCode::NOT_FOUND, _)) => {
                Err("the lease was unknown or already gone".to_owned())
            }
            Ok(Reply::Status(status, message)) => Err(lease_failure(status, &message)),
            Err(message) => Err(message),
        };
        match &result {
            Ok(()) => info!(thread_key = %self.thread_key, lease_id, "hand lease released"),
            Err(message) => warn!(
                thread_key = %self.thread_key,
                lease_id,
                %message,
                "hand lease release failed; it expires on its own"
            ),
        }
        result
    }
}

/// A checkout in progress, cleared even when checkout fails.
struct CheckingOut<'a>(&'a AtomicBool);

impl<'a> CheckingOut<'a> {
    fn begin(flag: &'a AtomicBool) -> Result<Self, String> {
        if flag.swap(true, Ordering::AcqRel) {
            return Err("A hand is already being checked out for this turn; try again.".to_owned());
        }
        Ok(Self(flag))
    }
}

impl Drop for CheckingOut<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// One hand tool of one thread, as a native nanocode tool.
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
            let running = match self.hands.log.running().await {
                Ok(Some(running)) => running,
                Ok(None) => return Ok(ToolOutput::error(UNAVAILABLE)),
                Err(error) => {
                    warn!(thread_key = %self.hands.thread_key, %error, "cannot read the running turn");
                    return Ok(ToolOutput::error(
                        "The hand tools could not load this turn's access; retry in a few seconds.",
                    ));
                }
            };
            let turn = Turn {
                thread_key: self.hands.thread_key.clone(),
                request_id: running.request_id,
                // The lease API takes the hands token, never the Code Mode
                // token that goes to the executor and proxy.
                token: running.hands_token,
            };
            let result = match args {
                Ok(args) => match serde_json::from_value::<CheckoutArgs>(args) {
                    Ok(args) => self.hands.checkout(args.size, &turn).await,
                    Err(error) => Err(format!("Invalid arguments for {CHECKOUT}: {error}")),
                },
                Err(error) => Err(format!("Invalid arguments for {CHECKOUT}: {error}")),
            };
            Ok(match result {
                Ok(text) => ToolOutput::text(text),
                Err(message) => ToolOutput::error(message),
            })
        })
    }
}

const CHECKOUT_DESCRIPTION: &str = "Checks out a hand: a Linux machine with a shell, files, git, and network access whose credentials are injected for this turn's principal. While the hand is checked out, `exec` cells run on it and its tools are called from inside a cell, for example `return await tools.exec_command({ cmd: \"pwd\" })`. The hand belongs to this turn and is released automatically when the turn ends; a turn has at most one, and checking out again in the same turn returns the one already attached.";

fn checkout_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "size": {
                "type": "string",
                "enum": ["default", "large"],
                "description": "The machine's size; `large` for heavy builds. Defaults to `default`."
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

/// The single gate for every hand call. It reads the session's currently
/// running turn at call time: the attached hand belongs to exactly that turn's
/// execution. Cancel paths bypass it; they must always work.
struct Gate {
    thread_key: String,
    log: Arc<dyn Turns>,
    /// Weak so the host inside the attachment does not keep its own slot
    /// alive.
    attachment: Weak<Mutex<Option<Attachment>>>,
    /// The execution last seen as running, for synchronous detach decisions.
    running: Arc<Mutex<Option<String>>>,
}

impl Gate {
    fn attached(&self) -> Option<Attached> {
        self.attachment
            .upgrade()?
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|attachment| attachment.attached.clone())
    }

    async fn decide(&self, hand: &str) -> Result<(), String> {
        let Some(attached) = self.attached() else {
            return Err(NO_HAND.to_owned());
        };
        if attached.hand_id != hand {
            return Err(format!(
                "Hand `{hand}` is not checked out for this turn; call {CHECKOUT} first."
            ));
        }
        let running = match self.log.running().await {
            Ok(Some(running)) => running,
            Ok(None) => {
                *self
                    .running
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                return Err(STALE.to_owned());
            }
            Err(error) => {
                warn!(thread_key = %self.thread_key, %error, "cannot read the running turn");
                return Err(
                    "The hand tools could not load this turn's access; retry in a few seconds."
                        .to_owned(),
                );
            }
        };
        *self
            .running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(running.request_id.clone());
        if running.request_id != attached.execution_id {
            return Err(STALE.to_owned());
        }
        Ok(())
    }

    /// Wrap the local callbacks handed to a hand's cell so a callback from an
    /// ended turn is refused rather than run against the brain.
    fn wrap_tools(&self, hand: &str, tools: Vec<Arc<dyn Tool>>) -> Vec<Arc<dyn Tool>> {
        tools
            .into_iter()
            .map(|inner| {
                Arc::new(GatedTool {
                    hand_id: hand.to_owned(),
                    gate: Arc::new(GatedGate {
                        thread_key: self.thread_key.clone(),
                        log: Arc::clone(&self.log),
                        attachment: Weak::clone(&self.attachment),
                        running: Arc::clone(&self.running),
                    }),
                    inner,
                }) as Arc<dyn Tool>
            })
            .collect()
    }
}

/// The gate a local callback wrapper owns. It is separate only so a wrapper
/// does not need the whole `GatedHost`.
struct GatedGate {
    thread_key: String,
    log: Arc<dyn Turns>,
    attachment: Weak<Mutex<Option<Attachment>>>,
    running: Arc<Mutex<Option<String>>>,
}

impl GatedGate {
    async fn decide(&self, hand: &str) -> Result<(), String> {
        Gate {
            thread_key: self.thread_key.clone(),
            log: Arc::clone(&self.log),
            attachment: Weak::clone(&self.attachment),
            running: Arc::clone(&self.running),
        }
        .decide(hand)
        .await
    }
}

/// A local tool passed into a hand's cell, gated by the execution that
/// originated the cell.
struct GatedTool {
    hand_id: String,
    gate: Arc<GatedGate>,
    inner: Arc<dyn Tool>,
}

impl Tool for GatedTool {
    fn definition(&self) -> ToolDefinition {
        self.inner.definition()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        self.inner.supports_parallel_tool_calls()
    }

    fn running_tasks(&self) -> Vec<nanocode::tool_contract::RunningTask> {
        self.inner.running_tasks()
    }

    fn end_turn<'life0, 'life1, 'life2, 'life3, 'async_trait>(
        &'life0 self,
        session_id: &'life1 str,
        turn_id: &'life2 str,
        hook_event_name: &'life3 str,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<(), nanocode::tool_contract::ToolError>>
                + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
        Self: 'async_trait,
    {
        self.inner.end_turn(session_id, turn_id, hook_event_name)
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
        Box::pin(async move {
            if let Err(message) = self.gate.decide(&self.hand_id).await {
                return Ok(ToolOutput::error(message));
            }
            self.inner.execute(input, context).await
        })
    }

    fn recover<'life0, 'life1, 'async_trait>(
        &'life0 self,
        input: ToolInput,
        context: ToolContext<'life1>,
    ) -> Option<Pin<Box<dyn Future<Output = Option<ToolOutput>> + Send + 'async_trait>>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        let inner = Arc::clone(&self.inner);
        let gate = Arc::clone(&self.gate);
        let hand = self.hand_id.clone();
        Some(Box::pin(async move {
            if let Err(message) = gate.decide(&hand).await {
                return Some(ToolOutput::error(message));
            }
            match inner.recover(input, context) {
                Some(future) => future.await,
                None => None,
            }
        }))
    }
}

/// The only hand host the runtime ever sees. Every method nanocode can use to
/// send work to, or read results from, the hand passes through the running
/// turn's authorization first. Cancelling stays ungated: a cancel must always
/// work.
struct GatedHost {
    hand_id: String,
    inner: Arc<dyn CodeModeHost>,
    gate: Arc<Gate>,
}

impl GatedHost {
    async fn admit(&self) -> Result<(), CodeModeHostError> {
        self.gate
            .decide(&self.hand_id)
            .await
            .map_err(CodeModeHostError::new)
    }

    fn wrap(&self, tools: Vec<Arc<dyn Tool>>) -> Vec<Arc<dyn Tool>> {
        self.gate.wrap_tools(&self.hand_id, tools)
    }
}

impl CodeModeHost for GatedHost {
    fn tool_mode(&self) -> EmbeddedToolMode {
        self.inner.tool_mode()
    }

    fn supports_cells(&self) -> bool {
        self.inner.supports_cells()
    }

    fn carries_barrier(&self) -> bool {
        self.inner.carries_barrier()
    }

    fn tool_definitions(&self, session_id: &str) -> Result<Vec<ToolDefinition>, CodeModeHostError> {
        self.inner.tool_definitions(session_id)
    }

    fn execute<'a>(
        &'a self,
        source: &'a str,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
        Box::pin(async move {
            self.admit().await?;
            self.inner.execute(source, context).await
        })
    }

    fn execute_with_updates<'a>(
        &'a self,
        source: &'a str,
        context: ToolContext<'a>,
        observer: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
        Box::pin(async move {
            self.admit().await?;
            self.inner
                .execute_with_updates(source, context, observer)
                .await
        })
    }

    fn execute_with_local_tools<'a>(
        &'a self,
        source: &'a str,
        context: ToolContext<'a>,
        tools: Vec<Arc<dyn Tool>>,
        observer: Option<&'a mut dyn CodeModeObserver>,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
        Box::pin(async move {
            self.admit().await?;
            let tools = self.wrap(tools);
            self.inner
                .execute_with_local_tools(source, context, tools, observer)
                .await
        })
    }

    fn wait_with_updates<'a>(
        &'a self,
        input: &'a str,
        context: ToolContext<'a>,
        observer: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
        Box::pin(async move {
            self.admit().await?;
            self.inner.wait_with_updates(input, context, observer).await
        })
    }

    fn execute_tool<'a>(
        &'a self,
        name: &'a str,
        input: ToolInput,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, Result<ToolOutput, CodeModeHostError>> {
        Box::pin(async move {
            if let Err(error) = self.admit().await {
                return Ok(ToolOutput::error(error.message()));
            }
            self.inner.execute_tool(name, input, context).await
        })
    }

    fn call<'a>(
        &'a self,
        name: &'a str,
        input: Value,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, Result<ToolOutput, CodeModeHostError>> {
        Box::pin(async move {
            if let Err(error) = self.admit().await {
                return Ok(ToolOutput::error(error.message()));
            }
            self.inner.call(name, input, context).await
        })
    }

    fn recover<'a>(
        &'a self,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, Result<Option<CodeModeExecution>, CodeModeHostError>> {
        Box::pin(async move {
            self.admit().await?;
            self.inner.recover(context).await
        })
    }

    fn recover_call<'a>(
        &'a self,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, Result<Option<ToolOutput>, CodeModeHostError>> {
        Box::pin(async move {
            self.admit().await?;
            self.inner.recover_call(context).await
        })
    }

    fn adopt<'a>(
        &'a self,
        context: ToolContext<'a>,
        tools: Vec<Arc<dyn Tool>>,
    ) -> HostFuture<'a, ()> {
        Box::pin(async move {
            if self.admit().await.is_err() {
                return;
            }
            let tools = self.wrap(tools);
            self.inner.adopt(context, tools).await;
        })
    }

    fn recover_with_local_tools<'a>(
        &'a self,
        context: ToolContext<'a>,
        tools: Vec<Arc<dyn Tool>>,
    ) -> HostFuture<'a, Result<Option<CodeModeExecution>, CodeModeHostError>> {
        Box::pin(async move {
            self.admit().await?;
            let tools = self.wrap(tools);
            self.inner.recover_with_local_tools(context, tools).await
        })
    }

    fn route_hands(&self, name: &str, hands: Arc<dyn nanocode_code_mode::embedded::HandCalls>) {
        self.inner.route_hands(name, hands);
    }

    fn describe(&self) -> Option<HandDescription> {
        self.inner.describe()
    }

    fn working_directory(&self, session_id: &str) -> Option<String> {
        self.inner.working_directory(session_id)
    }

    fn shell(&self, session_id: &str) -> Option<String> {
        self.inner.shell(session_id)
    }

    fn environment(&self, session_id: &str) -> Option<HandEnvironment> {
        self.inner.environment(session_id)
    }

    fn runs_cells(&self) -> bool {
        self.inner.runs_cells()
    }

    fn quiet(&self, session_id: &str) -> bool {
        // nanocode's `CodeModeHost for Arc<T>` impl omits `quiet`, so calling
        // it through the Arc would silently use the default. Go through the
        // trait object instead.
        self.inner.as_ref().quiet(session_id)
    }

    fn capabilities(&self) -> HostFuture<'_, Result<Vec<HandCapability>, CodeModeHostError>> {
        self.inner.capabilities()
    }

    fn notices<'a>(
        &'a self,
        session_id: &'a str,
        wait: Duration,
    ) -> HostFuture<'a, Result<JobNotices, CodeModeHostError>> {
        self.inner.notices(session_id, wait)
    }

    fn host_info(&self) -> HostFuture<'_, Result<Option<HandHostInfo>, CodeModeHostError>> {
        self.inner.host_info()
    }

    fn request_capability<'a>(
        &'a self,
        name: &'a str,
        reason: &'a str,
    ) -> HostFuture<'a, Result<HandPermission, CodeModeHostError>> {
        Box::pin(async move {
            self.admit().await?;
            self.inner.request_capability(name, reason).await
        })
    }

    fn bind_session(&self, session_id: &str, backend: &str) {
        self.inner.bind_session(session_id, backend);
    }

    fn link_session(&self, session_id: &str, root_session_id: &str) {
        self.inner.link_session(session_id, root_session_id);
    }

    fn begin_turn(&self, session_id: &str) {
        self.inner.begin_turn(session_id);
    }

    fn detach_turn(
        &self,
        session_id: &str,
        observer: &mut (dyn FnMut(&str) -> Box<dyn CodeModeObserver> + Send),
    ) {
        // A detach for a hand whose turn has already gone must not deliver any
        // output. With no attachment, or with another execution running, there
        // is no observer.
        let attached = self.gate.attached();
        let running = self
            .gate
            .running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if attached
            .as_ref()
            .is_some_and(|attached| running.as_deref() == Some(attached.execution_id.as_str()))
        {
            self.inner.detach_turn(session_id, observer);
        }
    }

    fn preempt_turn<'a>(
        &'a self,
        session_id: &'a str,
    ) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        self.inner.preempt_turn(session_id)
    }

    fn settle_preempt(&self, session_id: &str) {
        self.inner.settle_preempt(session_id);
    }

    fn cancel_turn<'a>(
        &'a self,
        session_id: &'a str,
    ) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        self.inner.cancel_turn(session_id)
    }

    fn cancel_turn_with_updates<'a>(
        &'a self,
        session_id: &'a str,
        observer: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        self.inner.cancel_turn_with_updates(session_id, observer)
    }

    fn cancel_with_updates<'a>(
        &'a self,
        session_id: &'a str,
        observer: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        self.inner.cancel_with_updates(session_id, observer)
    }

    fn cancel<'a>(&'a self, session_id: &'a str) -> HostFuture<'a, Result<(), CodeModeHostError>> {
        self.inner.cancel(session_id)
    }
}

/// A live token for the lease API.
fn live_token(turn: &Turn) -> Result<&HandsToken, String> {
    let token = turn.token.as_ref().ok_or_else(|| UNAVAILABLE.to_owned())?;
    if !token.live() {
        return Err(EXPIRED.to_owned());
    }
    Ok(token)
}

#[cfg(test)]
fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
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

fn description(attached: &Attached) -> String {
    let mut text = format!("Hand `{}` is checked out", attached.hand_id);
    if let Some(size) = attached.size
        && size != Size::Default
    {
        text.push_str(&format!(" ({})", size.as_str()));
    }
    if let Some(expires_at) = &attached.expires_at {
        text.push_str(&format!("; its lease expires at {expires_at}"));
    }
    text.push_str(
        ".\nThis turn's `exec` cells now run on it; call its tools from inside a cell, for \
         example `return await tools.exec_command({ cmd: \"ls\" })`, or name it with \
         `hand: \"",
    );
    text.push_str(&attached.hand_id);
    text.push_str("\"` to run one call there. The hand is released when this turn ends.");
    if let Some(description) = &attached.description {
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
/// handshake. Dropping it closes the listener and every open connection.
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
            // The relay owns every connection: dropping it drops this
            // JoinSet, which aborts each pump and closes the socket.
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let Ok((mut downstream, _)) = listener.accept().await else {
                    break;
                };
                connections.spawn(async move {
                    let Ok(mut upstream) = tokio::net::TcpStream::connect(upstream).await else {
                        return;
                    };
                    let _ = tokio::io::copy_bidirectional(&mut downstream, &mut upstream).await;
                });
                while connections.try_join_next().is_some() {}
            }
            connections.abort_all();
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
    /// A successful response other than 202, with its JSON body.
    Ok(Value),
    /// A `202 Accepted`: the request is durably queued, cleanup continues in
    /// the background.
    Accepted,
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
                    format!("The hand service is unreachable: {error}")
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
            let body = if bytes.iter().all(u8::is_ascii_whitespace) {
                Value::Null
            } else {
                serde_json::from_slice(&bytes).map_err(|error| {
                    format!("The hand service answered unreadable JSON: {error}")
                })?
            };
            if status == StatusCode::ACCEPTED {
                Ok(Reply::Accepted)
            } else {
                Ok(Reply::Ok(body))
            }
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

/// The `error` of a JSON error body, or its text, shortened.
fn error_message(bytes: &[u8]) -> String {
    let text = serde_json::from_slice::<Value>(bytes)
        .ok()
        .and_then(|body| body.get("error").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| String::from_utf8_lossy(bytes).into_owned());
    let text = text.trim();
    match text.char_indices().nth(500) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.to_owned(),
    }
}

/// A tokio task the dropped future cancels.
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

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

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::codemode::Running;
    use axum::{
        Json, Router,
        extract::{Path as AxumPath, State},
        http::{HeaderMap, StatusCode as AxumStatus},
        response::IntoResponse,
        routing::{delete, post},
    };
    use std::{path::PathBuf, sync::atomic::AtomicUsize};

    /// A thread's running turn, fixed so the tools always see a live token.
    struct Fixed(Option<Running>);

    impl Turns for Fixed {
        fn running(
            &self,
        ) -> Pin<Box<dyn Future<Output = Result<Option<Running>, String>> + Send + '_>> {
            let running = self.0.clone();
            Box::pin(async move { Ok(running) })
        }
    }

    /// A session log whose running turn changes during a test.
    struct Changing(Arc<Mutex<Option<Running>>>);

    impl Turns for Changing {
        fn running(
            &self,
        ) -> Pin<Box<dyn Future<Output = Result<Option<Running>, String>> + Send + '_>> {
            let running = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            Box::pin(async move { Ok(running) })
        }
    }

    fn hands_token(token: &str, expires_at: i64) -> HandsToken {
        hands_token_for(token, expires_at, "exe_1")
    }

    fn hands_token_for(token: &str, expires_at: i64, execution_id: &str) -> HandsToken {
        HandsToken {
            token: token.into(),
            expires_at,
            principal: "prn_channel".into(),
            requester: None,
            execution_id: execution_id.into(),
        }
    }

    fn turn(thread_key: &str, token: Option<(&str, i64)>) -> Turn {
        Turn {
            thread_key: thread_key.to_owned(),
            request_id: "exe_1".into(),
            token: token.map(|(token, expires_at)| hands_token(token, expires_at)),
        }
    }

    fn running(request_id: &str, hands_token: Option<HandsToken>) -> Running {
        Running {
            request_id: request_id.into(),
            token: None,
            hands_token,
        }
    }

    fn hands() -> Arc<Hands> {
        Arc::new(Hands::new("http://127.0.0.1:1", tokio::runtime::Handle::current()).unwrap())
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
                .map(|name| ToolDefinition::function(*name, "test", json!({"type": "object"})))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            shell_tool(&definitions(&["Read", "Bash"])),
            Some(("Bash", "command"))
        );
        assert_eq!(
            shell_tool(&definitions(&["exec_command"])),
            Some(("exec_command", "cmd"))
        );
        assert_eq!(shell_tool(&definitions(&["Read"])), None);
    }

    #[test]
    fn hands_are_off_when_the_url_is_unset() {
        assert!(settings(|_| None).unwrap().is_none());
        assert_eq!(
            settings(|name| (name == URL_ENV).then(|| "http://api/".to_owned()))
                .unwrap()
                .unwrap(),
            "http://api"
        );
        assert!(
            settings(|name| (name == URL_ENV).then(|| "   ".to_owned()))
                .unwrap()
                .is_none()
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

    #[test]
    fn a_dead_token_is_refused_before_any_call() {
        let expired = turn("thread-1", Some(("t", now_secs() - 1)));
        assert_eq!(live_token(&expired).unwrap_err(), EXPIRED);
        assert_eq!(
            live_token(&turn("thread-1", None)).unwrap_err(),
            UNAVAILABLE
        );
        assert!(live_token(&turn("thread-1", Some(("t", now_secs() + 60)))).is_ok());
    }

    /// A release is successful only on `202 Accepted`.
    #[test]
    fn a_202_release_is_a_success() {
        let tokio_runtime = tokio::runtime::Runtime::new().unwrap();
        let seen = Seen::default();
        let address = tokio_runtime.block_on(fake_release(202, seen.clone()));
        let hands = Arc::new(
            Hands::new(&format!("http://{address}"), tokio_runtime.handle().clone()).unwrap(),
        );
        let token = hands_token("hands-token", now_secs() + 600);
        tokio_runtime.block_on(async {
            hands
                .thread("thread-1", "session-1", Arc::new(Fixed(None)))
                .delete(&token, "hls_1")
                .await
                .unwrap();
        });
        assert_eq!(seen.calls()[0].0, "DELETE /api/hands/leases/{lease_id}");
    }

    /// The hand tools read this turn's hands token, never its Code Mode token,
    /// and a turn without one gets the unavailable message without a call.
    #[test]
    fn hand_tools_use_the_hands_token_and_refuse_a_turn_without_one() {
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
        let executor = nanocode_executor::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let token = |token: &str| codemode::TurnToken {
            token: token.into(),
            expires_at: now_secs() + 600,
        };
        let thread = hands.thread(
            "thread-1",
            "session-1",
            Arc::new(Fixed(Some(running(
                "exe_1",
                Some(hands_token("hands-token", now_secs() + 600)),
            )))),
        );
        let pool = RunnerPool::new();
        thread.bind(&pool);
        let tool = thread.tools().into_iter().next().unwrap();
        let output = executor.block_on(async {
            tool.execute(
                ToolInput::Function(serde_json::value::to_raw_value(&json!({})).unwrap()),
                ToolContext::new("luna", "session-1", "call-1", &[], usize::MAX),
            )
            .await
            .unwrap()
        });
        assert!(!output.success);
        let calls = seen.calls();
        assert!(
            calls.iter().all(|call| call.1 == "Bearer hands-token"),
            "every lease call uses the hands token: {calls:?}"
        );
        assert!(calls.iter().any(|call| call.0.starts_with("POST")));

        let before = calls.len();
        let thread = hands.thread(
            "thread-1",
            "session-1",
            Arc::new(Fixed(Some(running(
                "exe_1",
                Some(codemode::HandsToken {
                    token: "tool-token".into(),
                    expires_at: now_secs() + 600,
                    principal: "prn_channel".into(),
                    requester: None,
                    execution_id: "exe_1".into(),
                }),
            )))),
        );
        thread.bind(&pool);
        let tool = thread.tools().into_iter().next().unwrap();
        let output = executor.block_on(async {
            tool.execute(
                ToolInput::Function(serde_json::value::to_raw_value(&json!({})).unwrap()),
                ToolContext::new("luna", "session-1", "call-1", &[], usize::MAX),
            )
            .await
            .unwrap()
        });
        assert!(!output.success);
        assert!(!calls.iter().any(|call| call.1 == "Bearer tool-token"));
        assert!(seen.calls().len() > before);

        let before = seen.calls().len();
        let thread = hands.thread(
            "thread-1",
            "session-1",
            Arc::new(Fixed(Some(Running {
                request_id: "exe_1".into(),
                token: Some(token("tool-token")),
                hands_token: None,
            }))),
        );
        thread.bind(&pool);
        let tool = thread.tools().into_iter().next().unwrap();
        let output = executor.block_on(async {
            tool.execute(
                ToolInput::Function(serde_json::value::to_raw_value(&json!({})).unwrap()),
                ToolContext::new("luna", "session-1", "call-1", &[], usize::MAX),
            )
            .await
            .unwrap()
        });
        assert!(!output.success);
        assert_eq!(output.output.structured_result(), json!(UNAVAILABLE));
        assert_eq!(seen.calls().len(), before, "no call without a hands token");
    }

    /// Checkout is refused outside a running turn before any lease call.
    #[test]
    fn checkout_outside_a_running_turn_is_refused() {
        let tokio_runtime = tokio::runtime::Runtime::new().unwrap();
        let seen = Seen::default();
        let address = tokio_runtime.block_on(fake_api(None, 503, seen.clone()));
        let hands = Arc::new(
            Hands::new(&format!("http://{address}"), tokio_runtime.handle().clone()).unwrap(),
        );
        let executor = nanocode_executor::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let thread = hands.thread("thread-1", "session-1", Arc::new(Fixed(None)));
        thread.bind(&RunnerPool::new());
        let tool = thread.tools().into_iter().next().unwrap();
        let output = executor.block_on(async {
            tool.execute(
                ToolInput::Function(serde_json::value::to_raw_value(&json!({})).unwrap()),
                ToolContext::new("luna", "session-1", "call-1", &[], usize::MAX),
            )
            .await
            .unwrap()
        });
        assert_eq!(output.output.structured_result(), json!(UNAVAILABLE));
        assert!(seen.calls().is_empty(), "no lease call without a turn");
    }

    /// A checkout for the same turn returns its attached hand and does not
    /// lease another.
    #[test]
    fn a_second_checkout_in_the_same_turn_returns_the_same_hand() {
        let tokio_runtime = tokio::runtime::Runtime::new().unwrap();
        let executor = nanocode_executor::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let (endpoint, workspace, home) = start_hand(&executor);
        let seen = Seen::default();
        let api = tokio_runtime.block_on(fake_api(Some(lease_json(&endpoint)), 200, seen.clone()));
        let hands =
            Arc::new(Hands::new(&format!("http://{api}"), tokio_runtime.handle().clone()).unwrap());
        let token = hands_token("hands-token", now_secs() + 600);
        let thread = hands.thread(
            "thread-1",
            "session-1",
            Arc::new(Fixed(Some(running("exe_1", Some(token.clone()))))),
        );
        let pool = RunnerPool::new();
        thread.bind(&pool);
        let turn = Turn {
            thread_key: "thread-1".into(),
            request_id: "exe_1".into(),
            token: Some(token),
        };
        executor.block_on(async {
            let first = thread.checkout(None, &turn).await.unwrap();
            let second = thread.checkout(None, &turn).await.unwrap();
            assert_eq!(first, second);
            thread.turn_ended().await;
        });
        let posts = seen
            .calls()
            .iter()
            .filter(|call| call.0 == format!("POST {LEASES_PATH}"))
            .count();
        assert_eq!(posts, 1, "the same turn leases one hand: {seen:?}");
        assert!(workspace.path().exists());
        assert!(home.path().exists());
    }

    /// The whole turn-scoped path: a real nanocode hand on localhost, a lease
    /// from a fake API, checkout through the brain's tool, a cell routed to the
    /// hand, and turn end removing the host, disconnecting the pool, and
    /// deleting the lease. The hand's shell runs with `HOME` pointed at a temp
    /// directory so the environment file lands there.
    #[test]
    fn checkout_attaches_runs_a_cell_and_turn_end_tears_down() {
        let tokio_runtime = tokio::runtime::Runtime::new().unwrap();
        let executor = nanocode_executor::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let (endpoint, workspace, home) = start_hand(&executor);
        let home_path = home.path().to_path_buf();
        let seen = Seen::default();
        let api = tokio_runtime.block_on(fake_api(Some(lease_json(&endpoint)), 200, seen.clone()));
        let hands =
            Arc::new(Hands::new(&format!("http://{api}"), tokio_runtime.handle().clone()).unwrap());
        let token = hands_token("hands-token", now_secs() + 600);
        let log = Arc::new(Mutex::new(Some(running("exe_1", Some(token.clone())))));
        let thread = hands.thread(
            "thread-1",
            "session-1",
            Arc::new(Changing(Arc::clone(&log))),
        );
        let runtime_pool = RunnerPool::new();
        thread.bind(&runtime_pool);
        let workspace_path = workspace.path().to_path_buf();

        executor.block_on(async {
            let turn = Turn {
                thread_key: "thread-1".into(),
                request_id: "exe_1".into(),
                token: Some(token),
            };
            let checked_out = thread.checkout(None, &turn).await.unwrap();
            assert!(checked_out.contains("hnd_1"), "{checked_out}");
            assert!(checked_out.contains("exec_command"), "{checked_out}");
            assert_eq!(
                runtime_pool.code_mode_executors().selection("session-1"),
                ExecutorSelection::Executor("hnd_1".into())
            );
            let private = thread
                .attachment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .unwrap()
                .pool
                .clone();

            // A cell, exactly as the model's `exec` would run on the hand.
            let context = ToolContext::new("luna", "session-1", "cell-1", &[], usize::MAX);
            let cell = runtime_pool
                .code_mode_executors()
                .execute(
                    "await tools.exec_command({ cmd: 'touch ran' }); 'done'",
                    context,
                )
                .await
                .unwrap();
            assert!(cell.success, "the cell ran on the hand: {:?}", cell.output);

            // The turn ends. Its hand must go: no host, no connection, no
            // lease.
            *log.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            thread.turn_ended().await;
            assert!(thread.attached().is_none());
            assert!(runtime_pool.code_mode_executors().names().is_empty());
            assert_eq!(
                runtime_pool.code_mode_executors().selection("session-1"),
                ExecutorSelection::Local
            );
            assert!(
                private.code_mode_executors().names().is_empty(),
                "the private hand pool stayed connected"
            );
        });

        // The lease's placeholders are on the hand, and nothing secret is.
        let env = std::fs::read_to_string(home_path.join(".centaur/env.sh")).unwrap();
        assert!(
            env.contains("export GITHUB_TOKEN='ghp_placeholder'"),
            "{env}"
        );
        assert!(!env.contains("hand-token"), "{env}");
        assert!(workspace_path.join("ran").exists());

        let calls = seen.calls();
        assert_eq!(calls[0].0, format!("POST {LEASES_PATH}"));
        let released = calls
            .iter()
            .find(|call| call.0.starts_with("DELETE"))
            .expect("the lease is deleted when the turn ends");
        assert_eq!(released.1, "Bearer hands-token");
        assert_eq!(released.2, json!("hls_1"));
    }

    /// The runtime's executors dispatch through the GatedHost, so no cell can
    /// reach the hand unless the running turn's execution owns it. This goes
    /// through the same `CodeModeExecutors` path nanocode uses for a
    /// selected-hand cell.
    #[test]
    fn a_selected_hand_cell_is_gated_by_the_running_execution() {
        let tokio_runtime = tokio::runtime::Runtime::new().unwrap();
        let executor = nanocode_executor::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let (endpoint, workspace, _home) = start_hand(&executor);
        let seen = Seen::default();
        let api = tokio_runtime.block_on(fake_api(Some(lease_json(&endpoint)), 200, seen.clone()));
        let hands =
            Arc::new(Hands::new(&format!("http://{api}"), tokio_runtime.handle().clone()).unwrap());
        let token = hands_token("hands-token", now_secs() + 600);
        let log = Arc::new(Mutex::new(Some(running("exe_1", Some(token.clone())))));
        let thread = hands.thread(
            "thread-1",
            "session-1",
            Arc::new(Changing(Arc::clone(&log))),
        );
        let runtime_pool = RunnerPool::new();
        thread.bind(&runtime_pool);
        let workspace_path = workspace.path().to_path_buf();

        executor.block_on(async {
            let turn = Turn {
                thread_key: "thread-1".into(),
                request_id: "exe_1".into(),
                token: Some(token),
            };
            thread
                .checkout(None, &turn)
                .await
                .expect("the matching turn checks out");

            // A different execution is running: nothing reaches the hand.
            *log.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(running("exe_2", None));
            let context = ToolContext::new("luna", "session-1", "blocked", &[], usize::MAX);
            let cell = runtime_pool
                .code_mode_executors()
                .execute(
                    "await tools.exec_command({ cmd: 'touch blocked' }); 'done'",
                    context,
                )
                .await
                .unwrap();
            assert!(
                !cell.success,
                "a stale execution ran on the hand: {:?}",
                cell.output
            );
            assert!(format!("{:?}", cell.output).contains(STALE));
            assert!(!workspace_path.join("blocked").exists());

            // The owning execution runs normally.
            *log.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(running(
                "exe_1",
                Some(hands_token("hands-token", now_secs() + 600)),
            ));
            let context = ToolContext::new("luna", "session-1", "allowed", &[], usize::MAX);
            let cell = runtime_pool
                .code_mode_executors()
                .execute(
                    "await tools.exec_command({ cmd: 'touch allowed' }); 'done'",
                    context,
                )
                .await
                .unwrap();
            assert!(
                cell.success,
                "the owning turn runs on the hand: {:?}",
                cell.output
            );
            assert!(workspace_path.join("allowed").exists());

            *log.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            thread.turn_ended().await;
        });
    }

    /// A local callback retained from a turn that has ended is refused before
    /// it reaches the wrapped tool.
    #[tokio::test]
    async fn a_retained_callback_from_an_ended_turn_is_refused() {
        struct Probe(Arc<AtomicUsize>);

        impl Tool for Probe {
            fn definition(&self) -> ToolDefinition {
                ToolDefinition::function("probe", "test", json!({"type": "object"}))
            }

            fn execute<'life0, 'life1, 'async_trait>(
                &'life0 self,
                _input: ToolInput,
                _context: ToolContext<'life1>,
            ) -> Pin<Box<dyn Future<Output = ToolResult> + Send + 'async_trait>>
            where
                'life0: 'async_trait,
                'life1: 'async_trait,
                Self: 'async_trait,
            {
                self.0.fetch_add(1, Ordering::AcqRel);
                Box::pin(async { Ok(ToolOutput::text("ran")) })
            }
        }

        let hands = hands();
        let log = Arc::new(Mutex::new(Some(running(
            "exe_1",
            Some(hands_token("hands-token", now_secs() + 600)),
        ))));
        let thread = hands.thread(
            "thread-1",
            "session-1",
            Arc::new(Changing(Arc::clone(&log))),
        );
        attach_for_test(&thread, "hls_1", "hnd_1", "exe_1", "prn_channel", None);
        let gate = make_gate_log(&thread, Arc::new(Changing(Arc::clone(&log))));
        let calls = Arc::new(AtomicUsize::new(0));
        let wrapped = gate.wrap_tools("hnd_1", vec![Arc::new(Probe(Arc::clone(&calls)))]);
        let context = || ToolContext::new("luna", "session-1", "call-1", &[], usize::MAX);

        wrapped[0]
            .execute(
                ToolInput::Function(serde_json::value::to_raw_value(&json!({})).unwrap()),
                context(),
            )
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::Acquire), 1);

        *log.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        let output = wrapped[0]
            .execute(
                ToolInput::Function(serde_json::value::to_raw_value(&json!({})).unwrap()),
                context(),
            )
            .await
            .unwrap();
        assert!(!output.success);
        assert_eq!(output.output.structured_result(), json!(STALE));
        assert_eq!(
            calls.load(Ordering::Acquire),
            1,
            "the ended turn's callback reached its tool"
        );
    }

    /// Checkout is a direct tool only: a Code Mode cell cannot re-enter the
    /// hand lifecycle.
    #[test]
    fn checkout_is_not_callable_from_a_code_mode_cell() {
        use nanocode::{Tools, code_mode::runtime::ToolRuntime, tools::ToolExposure};

        let tokio_runtime = tokio::runtime::Runtime::new().unwrap();
        let hands =
            Arc::new(Hands::new("http://127.0.0.1:1", tokio_runtime.handle().clone()).unwrap());
        let thread = hands.thread("thread-1", "session-1", Arc::new(Fixed(None)));
        let tool = thread.tools().into_iter().next().unwrap();
        let tools = Tools::builder()
            .without_defaults()
            .exposure(ToolExposure::DirectAndCodeMode)
            .tool_with_exposure(tool, ToolExposure::DirectOnly)
            .build()
            .unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let executor = nanocode_executor::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        executor.block_on(async {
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
            let output = format!("{:?}", execution.output);
            assert!(
                output.contains("unsupported nested tool call") || output.contains("not available"),
                "{output}"
            );
        });
    }

    fn attach_for_test(
        thread: &ThreadHands,
        lease_id: &str,
        hand_id: &str,
        execution_id: &str,
        principal: &str,
        requester: Option<&str>,
    ) {
        thread.remember_running(Some(execution_id));
        let gate = Gate {
            thread_key: thread.thread_key.clone(),
            log: Arc::clone(&thread.log),
            attachment: Arc::downgrade(&thread.attachment),
            running: Arc::clone(&thread.running),
        };
        let host = Arc::new(GatedHost {
            hand_id: hand_id.into(),
            inner: Arc::new(Counting(Arc::new(Mutex::new(Vec::new())))),
            gate: Arc::new(gate),
        });
        *thread
            .attachment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Attachment {
            attached: Attached {
                lease_id: lease_id.into(),
                hand_id: hand_id.into(),
                execution_id: execution_id.into(),
                principal: principal.into(),
                requester: requester.map(str::to_owned),
                size: None,
                expires_at: None,
                description: None,
            },
            token: hands_token_for("hands-token", now_secs() + 600, execution_id),
            pool: RunnerPool::new(),
            relay: None,
            host,
        });
    }

    fn make_gate(thread: &ThreadHands, running: Option<Running>) -> Gate {
        make_gate_log(thread, Arc::new(Fixed(running)))
    }

    fn make_gate_log(thread: &ThreadHands, log: Arc<dyn Turns>) -> Gate {
        Gate {
            thread_key: thread.thread_key.clone(),
            log,
            attachment: Arc::downgrade(&thread.attachment),
            running: Arc::clone(&thread.running),
        }
    }

    /// The gate is the single authorization for hand calls: no running turn or
    /// another execution's turn is refused; the attached execution is allowed.
    #[tokio::test]
    async fn the_hand_gate_requires_the_attached_execution() {
        let hands = hands();
        let thread = hands.thread("thread-1", "session-1", Arc::new(Fixed(None)));
        attach_for_test(
            &thread,
            "hls_1",
            "hnd_1",
            "exe_1",
            "prn_channel",
            Some("prn_user"),
        );
        let live = hands_token("hands-token", now_secs() + 600);

        for (name, running, expected) in [
            ("no running turn", None, STALE),
            ("another execution", Some(running("exe_2", None)), STALE),
        ] {
            let gate = make_gate(&thread, running);
            assert_eq!(gate.decide("hnd_1").await.unwrap_err(), expected, "{name}");
        }

        // A call on a hand this thread does not have attached is refused too.
        let gate = make_gate(&thread, Some(running("exe_1", Some(live))));
        assert!(gate.decide("hnd_other").await.is_err());
        gate.decide("hnd_1")
            .await
            .expect("the attached execution is allowed");
    }

    /// Every CodeModeHost method delegates to the wrapped host. The recorder
    /// returns values no default produces, so a method GatedHost leaves on its
    /// default both misses the recorder and returns the wrong value.
    #[tokio::test]
    async fn the_gated_host_delegates_every_method() {
        use nanocode::CodeModeUpdate;

        struct Sink;

        impl CodeModeObserver for Sink {
            fn update(&mut self, _update: CodeModeUpdate<'_>) {}
        }

        #[derive(Default)]
        struct Recorder {
            calls: Mutex<Vec<&'static str>>,
        }

        impl Recorder {
            fn hit(&self, name: &'static str) {
                self.calls.lock().unwrap().push(name);
            }

            fn took(&self, name: &str) -> bool {
                self.calls.lock().unwrap().contains(&name)
            }
        }

        impl CodeModeHost for Recorder {
            fn tool_mode(&self) -> EmbeddedToolMode {
                self.hit("tool_mode");
                EmbeddedToolMode::Direct
            }

            fn supports_cells(&self) -> bool {
                self.hit("supports_cells");
                true
            }

            fn carries_barrier(&self) -> bool {
                self.hit("carries_barrier");
                true
            }

            fn tool_definitions(
                &self,
                _session_id: &str,
            ) -> Result<Vec<ToolDefinition>, CodeModeHostError> {
                self.hit("tool_definitions");
                Ok(vec![ToolDefinition::function("probe", "test", json!({}))])
            }

            fn execute<'a>(
                &'a self,
                _source: &'a str,
                _context: ToolContext<'a>,
            ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
                self.hit("execute");
                Box::pin(async { Err(CodeModeHostError::new("recorded execute")) })
            }

            fn execute_with_updates<'a>(
                &'a self,
                _source: &'a str,
                _context: ToolContext<'a>,
                _observer: &'a mut dyn CodeModeObserver,
            ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
                self.hit("execute_with_updates");
                Box::pin(async { Err(CodeModeHostError::new("recorded execute_with_updates")) })
            }

            fn execute_with_local_tools<'a>(
                &'a self,
                _source: &'a str,
                _context: ToolContext<'a>,
                _tools: Vec<Arc<dyn Tool>>,
                _observer: Option<&'a mut dyn CodeModeObserver>,
            ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
                self.hit("execute_with_local_tools");
                Box::pin(async { Err(CodeModeHostError::new("recorded execute_with_local_tools")) })
            }

            fn wait_with_updates<'a>(
                &'a self,
                _input: &'a str,
                _context: ToolContext<'a>,
                _observer: &'a mut dyn CodeModeObserver,
            ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
                self.hit("wait_with_updates");
                Box::pin(async { Err(CodeModeHostError::new("recorded wait_with_updates")) })
            }

            fn execute_tool<'a>(
                &'a self,
                _name: &'a str,
                _input: ToolInput,
                _context: ToolContext<'a>,
            ) -> HostFuture<'a, Result<ToolOutput, CodeModeHostError>> {
                self.hit("execute_tool");
                Box::pin(async { Ok(ToolOutput::text("recorded execute_tool")) })
            }

            fn call<'a>(
                &'a self,
                _name: &'a str,
                _input: Value,
                _context: ToolContext<'a>,
            ) -> HostFuture<'a, Result<ToolOutput, CodeModeHostError>> {
                self.hit("call");
                Box::pin(async { Ok(ToolOutput::text("recorded call")) })
            }

            fn recover<'a>(
                &'a self,
                _context: ToolContext<'a>,
            ) -> HostFuture<'a, Result<Option<CodeModeExecution>, CodeModeHostError>> {
                self.hit("recover");
                Box::pin(async { Err(CodeModeHostError::new("recorded recover")) })
            }

            fn recover_call<'a>(
                &'a self,
                _context: ToolContext<'a>,
            ) -> HostFuture<'a, Result<Option<ToolOutput>, CodeModeHostError>> {
                self.hit("recover_call");
                Box::pin(async { Err(CodeModeHostError::new("recorded recover_call")) })
            }

            fn adopt<'a>(
                &'a self,
                _context: ToolContext<'a>,
                _tools: Vec<Arc<dyn Tool>>,
            ) -> HostFuture<'a, ()> {
                self.hit("adopt");
                Box::pin(async {})
            }

            fn recover_with_local_tools<'a>(
                &'a self,
                _context: ToolContext<'a>,
                _tools: Vec<Arc<dyn Tool>>,
            ) -> HostFuture<'a, Result<Option<CodeModeExecution>, CodeModeHostError>> {
                self.hit("recover_with_local_tools");
                Box::pin(async { Err(CodeModeHostError::new("recorded recover_with_local_tools")) })
            }

            fn route_hands(
                &self,
                _name: &str,
                _hands: Arc<dyn nanocode_code_mode::embedded::HandCalls>,
            ) {
                self.hit("route_hands");
            }

            fn describe(&self) -> Option<HandDescription> {
                self.hit("describe");
                Some(HandDescription {
                    workspace: Some("recorded describe".into()),
                    ..HandDescription::default()
                })
            }

            fn working_directory(&self, _session_id: &str) -> Option<String> {
                self.hit("working_directory");
                Some("recorded working_directory".into())
            }

            fn shell(&self, _session_id: &str) -> Option<String> {
                self.hit("shell");
                Some("recorded shell".into())
            }

            fn environment(&self, _session_id: &str) -> Option<HandEnvironment> {
                self.hit("environment");
                Some(HandEnvironment {
                    shell: Some("recorded environment".into()),
                    ..HandEnvironment::default()
                })
            }

            fn runs_cells(&self) -> bool {
                self.hit("runs_cells");
                false
            }

            fn quiet(&self, _session_id: &str) -> bool {
                self.hit("quiet");
                true
            }

            fn capabilities(
                &self,
            ) -> HostFuture<'_, Result<Vec<HandCapability>, CodeModeHostError>> {
                self.hit("capabilities");
                Box::pin(async {
                    Ok(vec![HandCapability {
                        name: "recorded capabilities".into(),
                        description: String::new(),
                        tools: Vec::new(),
                        permission: HandPermission::Granted,
                    }])
                })
            }

            fn notices<'a>(
                &'a self,
                _session_id: &'a str,
                _wait: Duration,
            ) -> HostFuture<'a, Result<JobNotices, CodeModeHostError>> {
                self.hit("notices");
                Box::pin(async {
                    Ok(JobNotices {
                        busy: true,
                        notices: vec!["recorded notices".into()],
                    })
                })
            }

            fn host_info(&self) -> HostFuture<'_, Result<Option<HandHostInfo>, CodeModeHostError>> {
                self.hit("host_info");
                Box::pin(async {
                    Ok(Some(HandHostInfo {
                        os_name: Some("recorded host_info".into()),
                        ..HandHostInfo::default()
                    }))
                })
            }

            fn request_capability<'a>(
                &'a self,
                _name: &'a str,
                _reason: &'a str,
            ) -> HostFuture<'a, Result<HandPermission, CodeModeHostError>> {
                self.hit("request_capability");
                Box::pin(async { Ok(HandPermission::Prompt) })
            }

            fn bind_session(&self, _session_id: &str, _backend: &str) {
                self.hit("bind_session");
            }

            fn link_session(&self, _session_id: &str, _root_session_id: &str) {
                self.hit("link_session");
            }

            fn begin_turn(&self, _session_id: &str) {
                self.hit("begin_turn");
            }

            fn detach_turn(
                &self,
                _session_id: &str,
                _observer: &mut (dyn FnMut(&str) -> Box<dyn CodeModeObserver> + Send),
            ) {
                self.hit("detach_turn");
            }

            fn preempt_turn<'a>(
                &'a self,
                _session_id: &'a str,
            ) -> HostFuture<'a, Result<(), CodeModeHostError>> {
                self.hit("preempt_turn");
                Box::pin(async { Err(CodeModeHostError::new("recorded preempt_turn")) })
            }

            fn settle_preempt(&self, _session_id: &str) {
                self.hit("settle_preempt");
            }

            fn cancel_turn<'a>(
                &'a self,
                _session_id: &'a str,
            ) -> HostFuture<'a, Result<(), CodeModeHostError>> {
                self.hit("cancel_turn");
                Box::pin(async { Err(CodeModeHostError::new("recorded cancel_turn")) })
            }

            fn cancel_turn_with_updates<'a>(
                &'a self,
                _session_id: &'a str,
                _observer: &'a mut dyn CodeModeObserver,
            ) -> HostFuture<'a, Result<(), CodeModeHostError>> {
                self.hit("cancel_turn_with_updates");
                Box::pin(async { Err(CodeModeHostError::new("recorded cancel_turn_with_updates")) })
            }

            fn cancel_with_updates<'a>(
                &'a self,
                _session_id: &'a str,
                _observer: &'a mut dyn CodeModeObserver,
            ) -> HostFuture<'a, Result<(), CodeModeHostError>> {
                self.hit("cancel_with_updates");
                Box::pin(async { Err(CodeModeHostError::new("recorded cancel_with_updates")) })
            }

            fn cancel<'a>(
                &'a self,
                _session_id: &'a str,
            ) -> HostFuture<'a, Result<(), CodeModeHostError>> {
                self.hit("cancel");
                Box::pin(async { Err(CodeModeHostError::new("recorded cancel")) })
            }
        }

        let hands = hands();
        let running = running("exe_1", Some(hands_token("hands-token", now_secs() + 600)));
        let thread = hands.thread(
            "thread-1",
            "session-1",
            Arc::new(Fixed(Some(running.clone()))),
        );
        attach_for_test(&thread, "hls_1", "hnd_1", "exe_1", "prn_channel", None);
        let recorder = Arc::new(Recorder::default());
        let inner: Arc<dyn CodeModeHost> = recorder.clone();
        let gate = Arc::new(make_gate(&thread, Some(running)));
        let host = GatedHost {
            hand_id: "hnd_1".into(),
            inner,
            gate,
        };
        let context = || ToolContext::new("luna", "session-1", "call-1", &[], usize::MAX);
        let mut sink = Sink;
        let mut factory = |_: &str| -> Box<dyn CodeModeObserver> { Box::new(Sink) };

        assert_eq!(host.tool_mode(), EmbeddedToolMode::Direct);
        assert!(host.supports_cells());
        assert!(host.carries_barrier());
        assert_eq!(
            host.tool_definitions("session-1").unwrap()[0].name(),
            "probe"
        );
        assert_eq!(
            host.execute("1", context()).await.unwrap_err().message(),
            "recorded execute"
        );
        assert_eq!(
            host.execute_with_updates("1", context(), &mut sink)
                .await
                .unwrap_err()
                .message(),
            "recorded execute_with_updates"
        );
        assert_eq!(
            host.execute_with_local_tools("1", context(), Vec::new(), Some(&mut sink))
                .await
                .unwrap_err()
                .message(),
            "recorded execute_with_local_tools"
        );
        assert_eq!(
            host.wait_with_updates("1", context(), &mut sink)
                .await
                .unwrap_err()
                .message(),
            "recorded wait_with_updates"
        );
        assert_eq!(
            output_text(
                &host
                    .execute_tool("probe", ToolInput::Freeform("1".into()), context())
                    .await
                    .unwrap()
            ),
            "recorded execute_tool"
        );
        assert_eq!(
            output_text(&host.call("probe", json!({}), context()).await.unwrap()),
            "recorded call"
        );
        assert_eq!(
            host.recover(context()).await.unwrap_err().message(),
            "recorded recover"
        );
        assert_eq!(
            host.recover_call(context()).await.err().unwrap().message(),
            "recorded recover_call"
        );
        host.adopt(context(), Vec::new()).await;
        assert_eq!(
            host.recover_with_local_tools(context(), Vec::new())
                .await
                .unwrap_err()
                .message(),
            "recorded recover_with_local_tools"
        );
        host.route_hands("hnd_1", nanocode::CodeModeExecutors::new().calls());
        assert_eq!(
            host.describe().unwrap().workspace.as_deref(),
            Some("recorded describe")
        );
        assert_eq!(
            host.working_directory("session-1").as_deref(),
            Some("recorded working_directory")
        );
        assert_eq!(host.shell("session-1").as_deref(), Some("recorded shell"));
        assert_eq!(
            host.environment("session-1").unwrap().shell.as_deref(),
            Some("recorded environment")
        );
        assert!(!host.runs_cells());
        assert!(host.quiet("session-1"));
        assert_eq!(
            host.capabilities().await.unwrap()[0].name,
            "recorded capabilities"
        );
        assert_eq!(
            host.notices("session-1", Duration::ZERO)
                .await
                .unwrap()
                .notices,
            ["recorded notices"]
        );
        assert_eq!(
            host.host_info().await.unwrap().unwrap().os_name.as_deref(),
            Some("recorded host_info")
        );
        assert_eq!(
            host.request_capability("camera", "test").await.unwrap(),
            HandPermission::Prompt
        );
        host.bind_session("session-1", "backend");
        host.link_session("session-1", "root");
        host.begin_turn("session-1");
        host.detach_turn("session-1", &mut factory);
        assert_eq!(
            host.preempt_turn("session-1").await.unwrap_err().message(),
            "recorded preempt_turn"
        );
        host.settle_preempt("session-1");
        assert_eq!(
            host.cancel_turn("session-1").await.unwrap_err().message(),
            "recorded cancel_turn"
        );
        assert_eq!(
            host.cancel_turn_with_updates("session-1", &mut sink)
                .await
                .unwrap_err()
                .message(),
            "recorded cancel_turn_with_updates"
        );
        assert_eq!(
            host.cancel_with_updates("session-1", &mut sink)
                .await
                .unwrap_err()
                .message(),
            "recorded cancel_with_updates"
        );
        assert_eq!(
            host.cancel("session-1").await.unwrap_err().message(),
            "recorded cancel"
        );

        for method in [
            "tool_mode",
            "supports_cells",
            "carries_barrier",
            "tool_definitions",
            "execute",
            "execute_with_updates",
            "execute_with_local_tools",
            "wait_with_updates",
            "execute_tool",
            "call",
            "recover",
            "recover_call",
            "adopt",
            "recover_with_local_tools",
            "route_hands",
            "describe",
            "working_directory",
            "shell",
            "environment",
            "runs_cells",
            "quiet",
            "capabilities",
            "notices",
            "host_info",
            "request_capability",
            "bind_session",
            "link_session",
            "begin_turn",
            "detach_turn",
            "preempt_turn",
            "settle_preempt",
            "cancel_turn",
            "cancel_turn_with_updates",
            "cancel_with_updates",
            "cancel",
        ] {
            assert!(
                recorder.took(method),
                "GatedHost did not delegate `{method}`"
            );
        }
    }

    /// A GatedHost refuses before it touches the wrapped host when the running
    /// turn is not the attached execution.
    #[tokio::test]
    async fn the_gated_host_sends_nothing_for_another_execution() {
        let hands = hands();
        for (name, running) in [
            ("no running turn", None),
            ("another execution", Some(running("exe_2", None))),
        ] {
            let thread = hands.thread("thread-1", "session-1", Arc::new(Fixed(running.clone())));
            attach_for_test(&thread, "hls_1", "hnd_1", "exe_1", "prn_channel", None);
            let recorder = Arc::new(Mutex::new(Vec::<&'static str>::new()));
            let inner: Arc<dyn CodeModeHost> = Arc::new(Counting(Arc::clone(&recorder)));
            let host = GatedHost {
                hand_id: "hnd_1".into(),
                inner,
                gate: Arc::new(make_gate(&thread, running)),
            };
            let context = ToolContext::new("luna", "session-1", "call-1", &[], usize::MAX);
            assert_eq!(
                host.execute("1", context).await.unwrap_err().message(),
                STALE,
                "{name}"
            );
            assert!(
                recorder
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_empty(),
                "{name} reached the hand"
            );
        }
    }

    /// A host that only records whether anything was dispatched to it.
    struct Counting(Arc<Mutex<Vec<&'static str>>>);

    impl CodeModeHost for Counting {
        fn tool_definitions(
            &self,
            _session_id: &str,
        ) -> Result<Vec<ToolDefinition>, CodeModeHostError> {
            Ok(Vec::new())
        }

        fn execute<'a>(
            &'a self,
            _source: &'a str,
            _context: ToolContext<'a>,
        ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
            self.0.lock().unwrap().push("execute");
            Box::pin(async { Err(CodeModeHostError::new("reached the hand")) })
        }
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

        let hand_token = "hand-token";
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
        let hand = nanocode::hand::Hand::listen("127.0.0.1:0".parse().unwrap(), hand_token, tools)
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

    /// What the fake lease API saw.
    #[derive(Clone, Debug, Default)]
    pub(crate) struct Seen(Arc<Mutex<Vec<(String, String, Value)>>>);

    impl Seen {
        fn push(&self, method: &str, path: &str, headers: &HeaderMap, body: Value) {
            let authorization = headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            self.0
                .lock()
                .unwrap()
                .push((format!("{method} {path}"), authorization, body));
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
        seen: Seen,
    }

    pub(crate) async fn fake_api(
        lease: Option<Value>,
        status: u16,
        seen: Seen,
    ) -> std::net::SocketAddr {
        async fn checkout(
            State(api): State<Api>,
            headers: HeaderMap,
            body: Option<Json<Value>>,
        ) -> impl IntoResponse {
            api.seen.push(
                "POST",
                LEASES_PATH,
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
        async fn release(
            State(api): State<Api>,
            AxumPath(lease_id): AxumPath<String>,
            headers: HeaderMap,
        ) -> impl IntoResponse {
            api.seen.push(
                "DELETE",
                "/api/hands/leases/{lease_id}",
                &headers,
                json!(lease_id),
            );
            // A release has no body: api-rs durably queues cleanup and answers
            // 202 Accepted.
            AxumStatus::ACCEPTED
        }
        let router = Router::new()
            .route(LEASES_PATH, post(checkout))
            .route("/api/hands/leases/{lease_id}", delete(release))
            .with_state(Api {
                lease,
                status,
                seen: seen.clone(),
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        address
    }

    /// A fake lease API whose release answers one fixed status.
    pub(crate) async fn fake_release(status: u16, seen: Seen) -> std::net::SocketAddr {
        #[derive(Clone)]
        struct ReleaseApi {
            status: u16,
            seen: Seen,
        }
        async fn release(
            State(api): State<ReleaseApi>,
            AxumPath(lease_id): AxumPath<String>,
            headers: HeaderMap,
        ) -> impl IntoResponse {
            api.seen.push(
                "DELETE",
                "/api/hands/leases/{lease_id}",
                &headers,
                json!(lease_id),
            );
            (
                AxumStatus::from_u16(api.status).unwrap(),
                Json(json!({"error": "release failed"})),
            )
        }
        let router = Router::new()
            .route("/api/hands/leases/{lease_id}", delete(release))
            .with_state(ReleaseApi { status, seen });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        address
    }

    pub(crate) fn lease_json(url: &str) -> Value {
        lease_json_for(url, "prn_channel", None, "exe_1")
    }

    pub(crate) fn lease_json_for(
        url: &str,
        principal: &str,
        requester: Option<&str>,
        execution_id: &str,
    ) -> Value {
        json!({
            "lease_id": "hls_1",
            "hand_id": "hnd_1",
            "execution_id": execution_id,
            "principal": principal,
            "requester": requester,
            "size": "default",
            "url": url,
            "token": "hand-token",
            "env": {"GITHUB_TOKEN": "ghp_placeholder"},
            "expires_at": "2026-11-25T19:00:00Z",
        })
    }

    /// The lease API is called with the turn's own token, and failures become
    /// tool messages rather than panics.
    #[test]
    fn the_lease_api_carries_the_turn_token() {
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
        let executor = nanocode_executor::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let lease = executor.block_on(async {
            thread
                .lease(
                    &hands_token("turn-token", now_secs() + 600),
                    Some(Size::Large),
                )
                .await
                .unwrap()
        });
        assert_eq!(lease.lease_id, "hls_1");
        assert_eq!(lease.hand_id, "hnd_1");
        assert_eq!(lease.execution_id, "exe_1");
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
        let executor = nanocode_executor::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let message = executor.block_on(async {
            thread
                .lease(&hands_token("turn-token", now_secs() + 600), None)
                .await
                .unwrap_err()
        });
        assert_eq!(message, NOT_READY);
        assert_eq!(seen.calls()[0].2, json!({}));
    }
}
