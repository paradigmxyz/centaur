pub mod brain;
mod cleanup;
mod codemode;
#[cfg(test)]
mod fake_brain;
mod retention;
mod title_generator;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    future::Future,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};

pub use centaur_codemode_protocol::token::TurnTokenSigner;
use centaur_codemode_protocol::token::{HANDS_AUDIENCE, ToolPolicy, TurnGrant};
use centaur_iron_control::{
    IronControlError, LinkedRequesterAttribution, Principal, SessionRegistrar,
};
use centaur_sandbox_core::{
    Mount, ObservedSandbox, RepoCacheAccess, ResourceRequirements, SANDBOX_AGENT_HOME,
    SandboxBackend, SandboxCapabilities as BackendSandboxCapabilities, SandboxError, SandboxFile,
    SandboxId, SandboxIoGuard, SandboxRead, SandboxSpec, SandboxStatus, SandboxWrite,
};
use centaur_sandbox_manager::{
    SandboxManager, SandboxReaper, SandboxReaperConfig, WarmClaim, WarmPool, WarmPoolConfig,
    WarmPoolManager,
};
use centaur_session_core::{
    ChatDestination, ExecutionStatus, HarnessType, MessageRole,
    SandboxCapabilities as SessionSandboxCapabilities,
    SandboxRepoCacheAccess as SessionRepoCacheAccess, Session, SessionEvent, SessionExecution,
    SessionMessageInput, ThreadKey,
};
use centaur_session_sqlx::{
    PgSessionStore, ProxyBindingLock, SessionEventListener, SessionStoreError, default_metadata,
};
use centaur_telemetry::{
    record_sandbox_warm_pool_claim, record_session_execution_finished,
    record_session_execution_started, record_session_failure, record_session_first_token_latency,
    record_session_stdout_line_dropped, set_span_parent_from_traceparent,
};
use dashmap::{DashMap, DashSet};
use futures_util::{FutureExt, SinkExt, Stream, StreamExt, future::BoxFuture, stream};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::{
    io,
    sync::{Mutex, RwLock},
    time::{Instant, Interval, MissedTickBehavior, interval_at, sleep},
};
use tokio_util::codec::{FramedRead, FramedWrite, LinesCodec, LinesCodecError};
use tracing::{Instrument, Span, debug, error, info, info_span, warn};

pub use brain::{
    BotBrainConfig, BrainByteStream, BrainClient, BrainError, BrainEventStream, PromptSkill,
    SystemPromptSource, ThreadStatus, TurnInterrupt, TurnSubmitted,
};
pub use cleanup::SessionSandboxCleanupConfig;
pub use codemode::CodemodeEndpoint;
pub use retention::SessionEventRetentionConfig;
pub use title_generator::SessionTitleGenerationError;
use title_generator::{
    OpenAiSessionTitleGenerator, sanitize_session_title, session_title_source_from_parts,
};

pub const SESSION_OUTPUT_LINE_EVENT: &str = "session.output.line";
pub const SESSION_FIRST_TOKEN_EVENT: &str = "session.first_token";

const EVENT_STREAM_SAFETY_POLL_INTERVAL: Duration = Duration::from_secs(30);
const STEERING_STARTUP_RETRY_INTERVAL: Duration = Duration::from_millis(250);
const STEERING_STARTUP_RETRY_TIMEOUT: Duration = Duration::from_secs(15);
/// Waits before each retry of a failed end-of-turn requester unbind.
#[cfg(not(test))]
const REQUESTER_RELEASE_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(2),
    Duration::from_secs(10),
    Duration::from_secs(30),
];
#[cfg(test)]
const REQUESTER_RELEASE_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_millis(20),
    Duration::from_millis(20),
    Duration::from_millis(20),
];
const SESSION_PIPE_MAX_REATTACH_ATTEMPTS: u32 = 3;
const SESSION_PIPE_REATTACH_DELAY: Duration = Duration::from_millis(500);
const SESSION_PIPE_CREATED_REATTACH_TIMEOUT: Duration = Duration::from_secs(15);
const STDOUT_OWNER_LEASE: Duration = Duration::from_secs(45);
const STDOUT_OWNER_RENEW_INTERVAL: Duration = Duration::from_secs(10);
const EXECUTION_HANDOFF_POLL_INTERVAL: Duration = Duration::from_millis(500);
const EXECUTION_HANDOFF_DB_TIMEOUT: Duration = Duration::from_secs(5);
/// A running execution can briefly have no sandbox while it moves through
/// warm-sandbox assignment. A periodic adoption scan must not fail a young row
/// it observes in that window.
const PRE_SANDBOX_ORPHAN_GRACE: Duration = Duration::from_secs(120);
const COMPONENT_SESSION_RUNTIME: &str = "session_runtime";
/// The Code Mode connector that reads the Console skills a `nanocode` turn
/// lists in its system prompt.
const SKILLS_CONNECTOR: &str = "centaur_skills";
const SANDBOX_REPOS_MOUNT_PATH: &str = "/home/agent/github";
const PUBLIC_REPO_CACHE_SUBPATH: &str = "public";
const CENTAUR_SKILL_DIRS_ENV: &str = "CENTAUR_SKILL_DIRS";
const CENTAUR_PUBLIC_SKILL_DIRS_ENV: &str = "CENTAUR_PUBLIC_SKILL_DIRS";
const SANDBOX_REPO_CACHE_LABEL: &str = "centaur.sandbox_repo_cache";

type SandboxSpecFactory = Arc<
    dyn Fn(&ThreadKey, &str, &HarnessType, Option<&PersonaContext>) -> SandboxSpec + Send + Sync,
>;
type SessionInputSink = FramedWrite<SandboxWrite, LinesCodec>;
type ExecutionSpanRegistry = Arc<Mutex<HashMap<String, Span>>>;
type SessionPipeMap = Arc<DashMap<String, SessionPipe>>;
/// Executions this process has claimed but not yet written to a sandbox.
type DispatchingExecutions = Arc<DashSet<String>>;
type SessionPipeOpenLocks = Arc<DashMap<String, Arc<Mutex<()>>>>;
type SessionTitleThreadSet = Arc<DashSet<ThreadKey>>;
type SessionTitleGenerator = Arc<
    dyn Fn(String) -> BoxFuture<'static, Result<String, SessionTitleGenerationError>> + Send + Sync,
>;

#[async_trait::async_trait]
pub trait SessionPrincipalRegistrar: Send + Sync {
    async fn register_session(
        &self,
        thread_key: &str,
        metadata: Option<&Value>,
        create_if_missing: bool,
    ) -> Result<Principal, IronControlError>;

    async fn register_requester(
        &self,
        thread_key: &str,
        metadata: Option<&Value>,
        create_if_missing: bool,
    ) -> Result<Option<Principal>, IronControlError>;

    async fn get_principal(&self, principal: &str) -> Result<Principal, IronControlError>;

    /// Who to credit for a turn whose requester is a linked account (for
    /// Linear, the person who delegated or commented). Registrars without a
    /// Console have no linked accounts to credit.
    async fn linked_requester_attribution(
        &self,
        _thread_key: &str,
        _metadata: Option<&Value>,
    ) -> Result<Option<LinkedRequesterAttribution>, IronControlError> {
        Ok(None)
    }
}

#[async_trait::async_trait]
impl SessionPrincipalRegistrar for SessionRegistrar {
    async fn register_session(
        &self,
        thread_key: &str,
        metadata: Option<&Value>,
        create_if_missing: bool,
    ) -> Result<Principal, IronControlError> {
        SessionRegistrar::resolve_session(self, thread_key, metadata, create_if_missing).await
    }

    async fn register_requester(
        &self,
        thread_key: &str,
        metadata: Option<&Value>,
        create_if_missing: bool,
    ) -> Result<Option<Principal>, IronControlError> {
        SessionRegistrar::resolve_requester(self, thread_key, metadata, create_if_missing).await
    }

    async fn get_principal(&self, principal: &str) -> Result<Principal, IronControlError> {
        SessionRegistrar::get_principal(self, principal).await
    }

    async fn linked_requester_attribution(
        &self,
        thread_key: &str,
        metadata: Option<&Value>,
    ) -> Result<Option<LinkedRequesterAttribution>, IronControlError> {
        SessionRegistrar::linked_requester_attribution(self, thread_key, metadata).await
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SessionPrincipalAdmission {
    #[default]
    Automatic,
    Preapproved,
}

impl SessionPrincipalAdmission {
    fn create_if_missing(self) -> bool {
        matches!(self, Self::Automatic)
    }
}

/// What a turn does when its ingress names a linked requester (today, the
/// triggering Linear user) whom no Console user has linked.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LinkedRequesterPolicy {
    /// Run without a requester, on the conversation principal's grants alone.
    #[default]
    Optional,
    /// Refuse the turn, so it never runs without that person's own credentials.
    Required,
}

#[derive(Clone)]
pub struct SessionRuntime {
    store: PgSessionStore,
    sandbox_runtime: SandboxRuntime,
    sandbox_pipes: SessionPipeMap,
    sandbox_pipe_open_locks: SessionPipeOpenLocks,
    dispatching_executions: DispatchingExecutions,
    execution_spans: ExecutionSpanRegistry,
    iron_control: Arc<dyn SessionPrincipalRegistrar>,
    session_principal_admission: SessionPrincipalAdmission,
    /// The out-of-sandbox `nanocode` brain, when configured. `nanocode` turns
    /// run there instead of in a sandbox; without it they are rejected at
    /// admission.
    brain: Option<Arc<BrainClient>>,
    /// Signs the Code Mode turn token handed to the brain with each
    /// `nanocode` turn. Without it, `nanocode` turns get no Code Mode tools.
    codemode_token_signer: Option<Arc<TurnTokenSigner>>,
    /// Whether `nanocode` turns also get a hands token, signed with the same
    /// key for the `centaur-hands` audience. Set when hands are enabled.
    hands_tokens: bool,
    /// The deployment's custom system prompt for `nanocode` turns. Without
    /// it, the brain applies only its built-in prompt.
    system_prompts: Option<Arc<dyn SystemPromptSource>>,
    linked_requester_policy: LinkedRequesterPolicy,
    warm_pools: Option<WarmPools>,
    personas: Option<Arc<PersonaRegistry>>,
    session_title_generator: Option<SessionTitleGenerator>,
    session_title_in_flight: SessionTitleThreadSet,
    session_title_rerun_requested: SessionTitleThreadSet,
    capacity: Option<Arc<SandboxCapacityController>>,
    stdout_owner_id: String,
    /// Set once a shutdown handoff begins; fences new stdout-owner claims
    /// so an execution cannot start on a control plane that is about to
    /// exit and release its leases.
    shutting_down: Arc<AtomicBool>,
    /// Serializes drains against the short execution admission window. A
    /// drain takes the write side; execution paths hold a read guard until
    /// their active row and stdout ownership are durable.
    execution_admission: Arc<RwLock<()>>,
    /// MCP Code Mode configuration, endpoint cache, and single-flight table.
    /// `None` means Code Mode is disabled on this control plane.
    codemode: Option<codemode::CodemodeState>,
}

#[derive(Clone, Copy, Debug)]
pub struct SandboxCapacityConfig {
    /// Best-effort admission limit based on sandboxes observed as running.
    /// Kubernetes remains the hard capacity boundary.
    pub max_running: usize,
}

impl SandboxCapacityConfig {
    pub fn is_enabled(&self) -> bool {
        self.max_running > 0
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PersonaRegistry {
    personas: BTreeMap<String, PersonaDefinition>,
    default_persona_id: Option<String>,
    overlay_chain: Vec<String>,
    public_source_roots: BTreeSet<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PersonaDefinition {
    pub id: String,
    pub source_root: String,
    pub source_path: String,
    pub source_ref: Option<String>,
    pub prompt_hash: String,
    #[serde(skip_serializing)]
    pub prompt: String,
    /// Model pinned per harness (keyed by harness wire value). Every turn of
    /// a session on that harness runs it, whatever model or provider the turn
    /// requests.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub models: BTreeMap<String, String>,
    /// Harness pinned for sessions with this persona; requires a pinned model
    /// for it in `models`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<HarnessType>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PersonaContext {
    pub persona_id: String,
    pub source_root: String,
    pub source_path: String,
    pub source_ref: Option<String>,
    pub prompt_hash: String,
    #[serde(skip_serializing)]
    pub prompt: String,
    pub defaulted: bool,
    pub overlay_chain: Vec<String>,
}

impl PersonaRegistry {
    pub fn new(
        personas: impl IntoIterator<Item = PersonaDefinition>,
        default_persona_id: Option<String>,
        overlay_chain: Vec<String>,
    ) -> Result<Self, String> {
        let personas = personas
            .into_iter()
            .map(|persona| (persona.id.clone(), persona))
            .collect::<BTreeMap<_, _>>();
        // A requested model targets the requested harness, so a pinned harness
        // also needs a pinned model to replace it.
        if let Some(persona) = personas.values().find(|persona| {
            persona
                .harness
                .as_ref()
                .is_some_and(|harness| !persona.models.contains_key(harness.as_ref()))
        }) {
            return Err(format!(
                "persona {:?} pins a harness without pinning a model for it",
                persona.id
            ));
        }
        if let Some(default_persona_id) = default_persona_id.as_deref()
            && !personas.contains_key(default_persona_id)
        {
            return Err(format!(
                "CENTAUR_DEFAULT_PERSONA {default_persona_id:?} is not in the deployed persona registry"
            ));
        }
        Ok(Self {
            personas,
            default_persona_id,
            overlay_chain,
            public_source_roots: BTreeSet::new(),
        })
    }

    pub fn with_public_source_roots(
        mut self,
        public_source_roots: impl IntoIterator<Item = String>,
    ) -> Self {
        self.public_source_roots = public_source_roots.into_iter().collect();
        self
    }

    fn default_persona_id(&self) -> Option<&str> {
        self.default_persona_id.as_deref()
    }

    fn default_persona_id_for_access(&self, access: &SessionRepoCacheAccess) -> Option<&str> {
        let default_persona_id = self.default_persona_id()?;
        let persona = self.get(default_persona_id)?;
        if self.persona_allowed_for_access(persona, access) {
            Some(default_persona_id)
        } else {
            None
        }
    }

    fn get(&self, persona_id: &str) -> Option<&PersonaDefinition> {
        self.personas.get(persona_id)
    }

    fn model_for(&self, persona_id: &str, harness: &HarnessType) -> Option<&str> {
        self.get(persona_id)?
            .models
            .get(harness.as_ref())
            .map(String::as_str)
    }

    fn harness_for(&self, persona_id: &str) -> Option<&HarnessType> {
        self.get(persona_id)?.harness.as_ref()
    }

    fn persona_allowed_for_access(
        &self,
        persona: &PersonaDefinition,
        access: &SessionRepoCacheAccess,
    ) -> bool {
        !matches!(access, SessionRepoCacheAccess::Public)
            || self.public_source_roots.contains(&persona.source_root)
    }

    fn context_for_access(
        &self,
        persona_id: &str,
        defaulted: bool,
        access: &SessionRepoCacheAccess,
    ) -> Result<PersonaContext, String> {
        let Some(persona) = self.get(persona_id) else {
            return Err(format!(
                "persona {persona_id:?} is not available in this deployment"
            ));
        };
        if !self.persona_allowed_for_access(persona, access) {
            return Err(format!(
                "persona {persona_id:?} is not available for public sandbox repo-cache access"
            ));
        }
        Ok(PersonaContext {
            persona_id: persona.id.clone(),
            source_root: persona.source_root.clone(),
            source_path: persona.source_path.clone(),
            source_ref: persona.source_ref.clone(),
            prompt_hash: persona.prompt_hash.clone(),
            prompt: persona.prompt.clone(),
            defaulted,
            overlay_chain: self.overlay_chain.clone(),
        })
    }
}

#[derive(Clone)]
pub struct SandboxRuntime {
    manager: Arc<SandboxManager>,
    spec_factory: SandboxSpecFactory,
    /// Builds the base spec a warm sandbox for a harness and optional persona
    /// boots from. Warm pools apply their repo-cache access on top of it.
    warm_spec_factory: Option<WarmHarnessSpecFactory>,
    /// The deployment's default harness (`SESSION_SANDBOX_HARNESS`).
    default_harness: Option<HarnessType>,
}

type WarmHarnessSpecFactory =
    Arc<dyn Fn(&HarnessType, Option<&PersonaContext>) -> SandboxSpec + Send + Sync>;

/// One configured warm pool: how many sandboxes to keep booted for sessions
/// on `harness` with `repo_cache` access and, when set, `persona`. A pool
/// without a persona serves only sessions without one. Observability is not
/// part of the pool: warm sandboxes boot without it and claims grant it when
/// needed.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WarmPoolTarget {
    pub harness: HarnessType,
    pub repo_cache: SessionRepoCacheAccess,
    #[serde(default)]
    pub persona: Option<String>,
    pub size: usize,
}

#[derive(Clone)]
struct WarmPools {
    manager: Arc<WarmPoolManager>,
    /// Workload key of each configured pool, by harness, repo-cache access,
    /// and persona.
    keys: Vec<WarmPoolKey>,
}

#[derive(Clone)]
struct WarmPoolKey {
    harness: HarnessType,
    repo_cache: SessionRepoCacheAccess,
    persona: Option<String>,
    workload_key: String,
}

impl WarmPools {
    fn workload_key(
        &self,
        harness: &HarnessType,
        repo_cache: &SessionRepoCacheAccess,
        persona: Option<&str>,
    ) -> Option<&str> {
        self.keys
            .iter()
            .find(|key| {
                &key.harness == harness
                    && &key.repo_cache == repo_cache
                    && key.persona.as_deref() == persona
            })
            .map(|key| key.workload_key.as_str())
    }
}

#[derive(Clone, Debug)]
pub struct SandboxWorkloadMode {
    pub image: String,
    pub env: Vec<(String, String)>,
    pub mounts: Vec<Mount>,
    /// Applied to every sandbox pod, per-session and warm.
    pub resources: Option<ResourceRequirements>,
    /// The workload default harness. Per-session sandboxes run the session's
    /// own harness; warm pools name theirs.
    pub harness: HarnessType,
}

/// How a caller selects a session's harness.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HarnessSelection {
    /// Caller explicitly chose this harness; overrides any persona default.
    Explicit(HarnessType),
    /// Caller did not choose a harness: keep an existing session's harness,
    /// else use the persona's default harness, else fall back to this default.
    Default(HarnessType),
}

impl HarnessSelection {
    pub fn from_request(
        harness_type: Option<HarnessType>,
        default_harness_type: Option<HarnessType>,
    ) -> Self {
        match harness_type {
            Some(harness) => Self::Explicit(harness),
            None => Self::Default(default_harness_type.unwrap_or(HarnessType::Codex)),
        }
    }

    pub fn harness(&self) -> &HarnessType {
        match self {
            Self::Explicit(harness) | Self::Default(harness) => harness,
        }
    }
}

impl From<&HarnessType> for HarnessSelection {
    fn from(harness: &HarnessType) -> Self {
        Self::Explicit(harness.clone())
    }
}

impl From<HarnessType> for HarnessSelection {
    fn from(harness: HarnessType) -> Self {
        Self::Explicit(harness)
    }
}

/// What to do when a session already exists with a different harness.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HarnessConflictPolicy {
    /// Fail with [`SessionStoreError::HarnessConflict`] (the default).
    Reject,
    /// Restart the thread on the requested harness: stop the old sandbox,
    /// clear the harness thread state, and switch the session row over. The
    /// new harness starts with no conversational memory.
    Restart,
}

/// Result of [`SessionRuntime::create_or_get_session`].
#[derive(Clone, Debug)]
pub struct CreateOrGetSessionOutcome {
    pub session: Session,
    /// True when the session was restarted onto a different harness because
    /// the request asked for [`HarnessConflictPolicy::Restart`].
    pub harness_switched: bool,
    /// Set only when a new-session request named an unavailable persona and
    /// the returned session uses this request's resolved fallback.
    pub unavailable_requested_persona_id: Option<String>,
}

/// Outcome of [`SessionRuntime::drain`]: the sandboxes that were stopped and
/// any that failed to stop (with the backend error text).
#[derive(Debug, Default)]
pub struct DrainReport {
    pub stopped: Vec<String>,
    pub failed: Vec<DrainFailure>,
    /// Sandboxes left running because they were active or could not be proven
    /// idle. Only populated when the drain is not forced.
    pub busy: Vec<String>,
}

#[derive(Debug)]
pub struct DrainFailure {
    pub sandbox_id: String,
    pub error: String,
}

#[derive(Debug, Default)]
pub struct WorkflowSandboxCleanupReport {
    pub stopped: Vec<String>,
    pub missing: Vec<String>,
    pub failed: Vec<DrainFailure>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ExecuteSessionInput {
    pub idempotency_key: Option<String>,
    pub metadata: Option<Value>,
    pub input_lines: Vec<String>,
    pub idle_timeout_ms: Option<u64>,
    pub max_duration_ms: Option<u64>,
}

/// Whether appended user messages reached a running execution as a steer.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SteeringStatus {
    /// Written to the active execution's sandbox input.
    Delivered,
    /// No execution was queued or running, so no harness saw the messages.
    NoActiveExecution,
    /// Nothing was written (lookup failed, no pipe, or the execution ended
    /// first), so no harness saw the messages.
    NotDelivered,
    /// Writing to the sandbox failed partway or with an ambiguous transport
    /// error; the harness may have seen some or all of the messages.
    DeliveryUnknown,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SteeringOutcome {
    pub status: SteeringStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_id: Option<String>,
}

#[derive(Clone, Debug)]
pub struct AppendMessagesOutcome {
    pub message_ids: Vec<String>,
    /// `None` when the append held no user message to steer with.
    pub steering: Option<SteeringOutcome>,
}

#[derive(Clone, Debug)]
pub struct InterruptExecutionOutcome {
    pub interrupted: bool,
    pub execution_id: Option<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ToolHostToolFilter {
    pub allowlist: Option<String>,
    pub blocklist: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolHostCallPolicy {
    principal_id: String,
    tool_filter: ToolHostToolFilter,
    sandbox_capabilities: centaur_session_core::SandboxCapabilities,
}

impl ToolHostCallPolicy {
    pub fn tool_filter(&self) -> &ToolHostToolFilter {
        &self.tool_filter
    }
}

#[derive(Clone)]
struct SessionPipe {
    stdin: Arc<Mutex<SessionInputSink>>,
    instance_id: Option<String>,
}

/// Shared handles threaded through background session tasks (stdout pump,
/// terminal-output recording, max-duration failure, idle pause).
#[derive(Clone)]
struct RuntimeContext {
    store: PgSessionStore,
    manager: Arc<SandboxManager>,
    sandbox_pipes: SessionPipeMap,
    dispatching_executions: DispatchingExecutions,
    execution_spans: ExecutionSpanRegistry,
    stdout_owner_id: String,
}

struct SandboxCapacityController {
    store: PgSessionStore,
    manager: Arc<SandboxManager>,
    lock: Mutex<()>,
    config: SandboxCapacityConfig,
}

impl SandboxCapacityController {
    fn new(
        store: PgSessionStore,
        manager: Arc<SandboxManager>,
        config: SandboxCapacityConfig,
    ) -> Self {
        Self {
            store,
            manager,
            lock: Mutex::new(()),
            config,
        }
    }

    async fn run_with_capacity<T, F, Fut>(
        &self,
        trigger_thread_key: &ThreadKey,
        trigger_execution_id: &str,
        operation: &'static str,
        action: F,
    ) -> Result<T, SessionRuntimeError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, SessionRuntimeError>>,
    {
        // Serialize the observation and operation in this api-rs process. This
        // is deliberately a best-effort ingress gate; Kubernetes owns hard
        // resource enforcement.
        let _guard = self.lock.lock().await;
        let running = self.running_slot_count().await?;
        if running >= self.config.max_running {
            info!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "sandbox_capacity_rejected",
                trigger_thread_key = %trigger_thread_key,
                trigger_execution_id,
                operation,
                running,
                max_running = self.config.max_running,
                "rejected sandbox operation at observed running limit"
            );
            return Err(SessionRuntimeError::CapacityExceeded {
                max_running: self.config.max_running,
                running,
                operation,
            });
        }
        action().await
    }

    async fn running_slot_count(&self) -> Result<usize, SessionRuntimeError> {
        let observed = self.manager.list_observed().await?;
        // Ready warm sandboxes are bounded by the warm-pool target and serve
        // requests without a new sandbox, so they do not block cold admission.
        let ready_warm = self
            .store
            .list_ready_warm_sandbox_ids()
            .await?
            .into_iter()
            .collect::<HashSet<_>>();
        Ok(observed
            .iter()
            .filter(|observed| {
                status_consumes_running_slot(&observed.status)
                    && !centaur_sandbox_core::is_codemode_workload(&observed.labels)
                    && !ready_warm.contains(observed.id.as_str())
            })
            .count())
    }
}

fn drain_skips_sandbox(sandbox: &ObservedSandbox, force: bool) -> bool {
    !force && centaur_sandbox_core::is_codemode_workload(&sandbox.labels)
}

fn status_consumes_running_slot(status: &SandboxStatus) -> bool {
    matches!(status, SandboxStatus::Running)
}

struct EventStreamState {
    store: PgSessionStore,
    thread_key: ThreadKey,
    after_event_id: i64,
    execution_id: Option<String>,
    pending: VecDeque<SessionEvent>,
    listener: SessionEventListener,
    safety_tick: Interval,
    done: bool,
    emitted_count: u64,
    span: Span,
}

struct SandboxReadyObservation<'a> {
    thread_key: &'a ThreadKey,
    execution_id: &'a str,
    sandbox_id: &'a str,
    harness_type: &'a HarnessType,
    source: &'static str,
    ready_duration: Duration,
    startup_duration: Option<Duration>,
}

struct EnsureSessionSandboxRequest<'a> {
    thread_key: &'a ThreadKey,
    harness_type: &'a HarnessType,
    persona_id: Option<&'a str>,
    existing_sandbox_id: Option<&'a str>,
    existing_sandbox_capabilities: Option<&'a SessionSandboxCapabilities>,
    iron_control_principal: Option<&'a str>,
    requester_principal: Option<&'a str>,
    proxy_labels: &'a BTreeMap<String, String>,
    desired_capabilities: &'a SessionSandboxCapabilities,
    execution_id: &'a str,
}

struct PersonaResolution {
    persona_id: Option<String>,
    context: Option<PersonaContext>,
    unavailable_requested_persona_id: Option<String>,
}

impl SessionRuntime {
    pub fn new(
        store: PgSessionStore,
        sandbox_runtime: SandboxRuntime,
        iron_control: impl SessionPrincipalRegistrar + 'static,
    ) -> Self {
        Self {
            store,
            sandbox_runtime,
            sandbox_pipes: Arc::new(DashMap::new()),
            sandbox_pipe_open_locks: Arc::new(DashMap::new()),
            dispatching_executions: Arc::new(DashSet::new()),
            execution_spans: Arc::new(Mutex::new(HashMap::new())),
            iron_control: Arc::new(iron_control),
            session_principal_admission: SessionPrincipalAdmission::default(),
            brain: None,
            codemode_token_signer: None,
            hands_tokens: false,
            system_prompts: None,
            linked_requester_policy: LinkedRequesterPolicy::default(),
            warm_pools: None,
            personas: None,
            session_title_generator: None,
            session_title_in_flight: Arc::new(DashSet::new()),
            session_title_rerun_requested: Arc::new(DashSet::new()),
            capacity: None,
            stdout_owner_id: format!("api-rs-{}", uuid::Uuid::new_v4().simple()),
            shutting_down: Arc::new(AtomicBool::new(false)),
            execution_admission: Arc::new(RwLock::new(())),
            codemode: None,
        }
    }

    pub fn with_session_principal_admission(
        mut self,
        admission: SessionPrincipalAdmission,
    ) -> Self {
        self.session_principal_admission = admission;
        self
    }

    /// Wire in the out-of-sandbox `nanocode` brain. Without it (the default),
    /// creating or executing a `nanocode` session is a bad request instead of
    /// a sandbox create failure.
    pub fn with_brain(mut self, brain: Option<Arc<BrainClient>>) -> Self {
        self.brain = brain;
        self
    }

    /// Sign a Code Mode turn token for every `nanocode` turn, so the brain
    /// can give it Code Mode tools. Without a signer (the default), `nanocode`
    /// turns run without them.
    pub fn with_codemode_token_signer(mut self, signer: Option<Arc<TurnTokenSigner>>) -> Self {
        self.codemode_token_signer = signer;
        self
    }

    /// Mint a hands token for every `nanocode` turn, so the brain can lease a
    /// hand for the thread. Without it, turns cannot check out a hand.
    pub fn with_hands_tokens(mut self, mint: bool) -> Self {
        self.hands_tokens = mint;
        self
    }

    /// Read the deployment's custom system prompt for every `nanocode` turn.
    /// A thread's first turn pins it, so an edit applies to new threads.
    pub fn with_system_prompt_source(
        mut self,
        source: Option<Arc<dyn SystemPromptSource>>,
    ) -> Self {
        self.system_prompts = source;
        self
    }

    fn admit_harness(&self, harness: &HarnessType) -> Result<(), SessionRuntimeError> {
        harness_admission(harness, self.brain.as_deref())
    }

    /// The brain that runs this session's turns, when its harness is
    /// `nanocode` and a brain is configured.
    fn nanocode_brain(&self, session: &Session) -> Option<Arc<BrainClient>> {
        let brain = self.brain.as_ref()?;
        matches!(session.harness_type, HarnessType::Nanocode).then(|| brain.clone())
    }

    pub fn with_linked_requester_policy(mut self, policy: LinkedRequesterPolicy) -> Self {
        self.linked_requester_policy = policy;
        self
    }

    pub fn with_session_title_generator<F, Fut>(mut self, generator: F) -> Self
    where
        F: Fn(String) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<String, SessionTitleGenerationError>> + Send + 'static,
    {
        self.session_title_generator = Some(Arc::new(move |source| generator(source).boxed()));
        self
    }

    pub fn with_openai_session_title_generator_from_env(mut self) -> Self {
        let Some(generator) = OpenAiSessionTitleGenerator::from_env() else {
            return self;
        };
        self.session_title_generator = Some(Arc::new(move |source| {
            let generator = generator.clone();
            async move { generator.generate(source).await }.boxed()
        }));
        self
    }

    pub fn with_personas(mut self, personas: PersonaRegistry) -> Self {
        self.personas = Some(Arc::new(personas));
        self
    }

    /// The deployment's default harness (`SESSION_SANDBOX_HARNESS`), for
    /// callers that create sessions without naming a harness.
    pub fn default_harness(&self) -> HarnessType {
        self.sandbox_runtime
            .default_harness
            .clone()
            .unwrap_or(HarnessType::Codex)
    }

    pub async fn session_title(
        &self,
        thread_key: &ThreadKey,
    ) -> Result<Option<String>, SessionRuntimeError> {
        Ok(self.store.get_session_title(thread_key).await?)
    }

    /// Load the durable session for API resource authorization.
    pub async fn session(&self, thread_key: &ThreadKey) -> Result<Session, SessionRuntimeError> {
        Ok(self.store.get_session(thread_key).await?)
    }

    fn resolve_stored_persona(
        &self,
        persona_id: Option<&str>,
        capabilities: &SessionSandboxCapabilities,
    ) -> Result<Option<PersonaContext>, SessionRuntimeError> {
        resolve_persona_context(
            self.personas.as_deref(),
            persona_id.and_then(clean_persona_id),
            false,
            capabilities,
        )
    }

    fn default_persona_id(&self) -> Option<&str> {
        self.personas
            .as_ref()
            .and_then(|personas| personas.default_persona_id())
    }

    /// The model a session's persona pins for its harness, if any.
    pub fn persona_model(&self, session: &Session) -> Option<&str> {
        self.personas
            .as_deref()?
            .model_for(session.persona_id.as_deref()?, &session.harness_type)
    }

    fn context(&self) -> RuntimeContext {
        RuntimeContext {
            store: self.store.clone(),
            manager: self.sandbox_runtime.manager.clone(),
            sandbox_pipes: self.sandbox_pipes.clone(),
            dispatching_executions: self.dispatching_executions.clone(),
            execution_spans: self.execution_spans.clone(),
            stdout_owner_id: self.stdout_owner_id.clone(),
        }
    }

    /// Resolve the principal once and return both the tool lists from its
    /// effective sandbox spec and the capabilities the ensuing call must use.
    pub async fn resolve_tool_host_call_policy(
        &self,
        principal_id: &str,
    ) -> Result<ToolHostCallPolicy, SessionRuntimeError> {
        self.resolve_tool_host_call_policy_with_fallback(principal_id, None)
            .await
    }

    async fn resolve_tool_host_call_policy_with_fallback(
        &self,
        principal_id: &str,
        fallback_principal_id: Option<&str>,
    ) -> Result<ToolHostCallPolicy, SessionRuntimeError> {
        let principal_id = principal_id.trim();
        if principal_id.is_empty() {
            return Err(SessionRuntimeError::BadRequest(
                "tool host principal_id is required".to_owned(),
            ));
        }
        let thread_key = tool_host_thread_key(principal_id)?;
        let harness = self.default_harness();
        let spec =
            (self.sandbox_runtime.spec_factory)(&thread_key, "mcp-tool-catalog", &harness, None);
        let primary_caps = self
            .resolve_sandbox_capabilities(Some(principal_id))
            .await?;
        let capabilities = match fallback_principal_id
            .map(str::trim)
            .filter(|fb| !fb.is_empty() && *fb != principal_id)
        {
            Some(fallback_id) => match self.resolve_sandbox_capabilities(Some(fallback_id)).await {
                Ok(fallback_caps) => union_sandbox_capabilities(primary_caps, fallback_caps),
                Err(error) => {
                    warn!(
                        component = COMPONENT_SESSION_RUNTIME,
                        event = "session_fallback_capabilities_load_failed",
                        principal_id = principal_id,
                        fallback_principal_id = fallback_id,
                        %error,
                        "failed to load fallback principal capabilities; continuing with primary only"
                    );
                    primary_caps
                }
            },
            None => primary_caps,
        };
        Ok(ToolHostCallPolicy {
            principal_id: principal_id.to_owned(),
            tool_filter: tool_host_tool_filter_from_spec(spec, &capabilities),
            sandbox_capabilities: capabilities,
        })
    }

    async fn claim_stdout_owner(&self, execution_id: &str) -> Result<(), SessionRuntimeError> {
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err(SessionRuntimeError::ShuttingDown);
        }
        let claimed = self
            .store
            .claim_stdout_owner(execution_id, &self.stdout_owner_id, STDOUT_OWNER_LEASE)
            .await?;
        if !claimed {
            return Err(SessionRuntimeError::BadRequest(format!(
                "execution {execution_id} stdout is owned by another control plane process"
            )));
        }
        spawn_stdout_owner_renewer(self.context(), execution_id.to_owned());
        Ok(())
    }

    async fn claim_expired_stdout_owner(
        &self,
        execution_id: &str,
    ) -> Result<bool, SessionRuntimeError> {
        let claimed = self
            .store
            .claim_expired_stdout_owner(execution_id, &self.stdout_owner_id, STDOUT_OWNER_LEASE)
            .await?;
        if claimed {
            spawn_stdout_owner_renewer(self.context(), execution_id.to_owned());
        }
        Ok(claimed)
    }

    /// Configure warm pools. Persona pools resolve against the persona
    /// registry, so call this after `with_personas`; a pool naming a persona
    /// that is missing, not allowed for its repo-cache access, or pinned to
    /// another harness is rejected.
    pub fn with_warm_pools(
        mut self,
        targets: Vec<WarmPoolTarget>,
        config: WarmPoolConfig,
    ) -> Result<Self, SessionRuntimeError> {
        self.warm_pools = self.build_warm_pools(targets, config)?;
        if let Some(pools) = &self.warm_pools {
            pools.manager.clone().spawn_replenisher();
        }
        Ok(self)
    }

    fn warm_pool_persona(
        &self,
        target: &WarmPoolTarget,
    ) -> Result<Option<PersonaContext>, SessionRuntimeError> {
        let Some(persona_id) = target.persona.as_deref() else {
            return Ok(None);
        };
        let invalid = |reason: String| {
            SessionRuntimeError::BadRequest(format!(
                "warm pool for harness {} with repoCache {} and persona {persona_id:?}: {reason}",
                target.harness,
                target.repo_cache.as_str()
            ))
        };
        let Some(registry) = self.personas.as_deref() else {
            return Err(invalid("no persona registry is configured".to_owned()));
        };
        let context = registry
            .context_for_access(persona_id, false, &target.repo_cache)
            .map_err(invalid)?;
        if let Some(pinned) = registry.harness_for(persona_id)
            && pinned != &target.harness
        {
            return Err(invalid(format!(
                "the persona pins harness {pinned}, so no session could claim it"
            )));
        }
        Ok(Some(context))
    }

    fn build_warm_pools(
        &self,
        targets: Vec<WarmPoolTarget>,
        config: WarmPoolConfig,
    ) -> Result<Option<WarmPools>, SessionRuntimeError> {
        // Built even with no pools, so ready sandboxes of pools that were
        // removed still get evicted.
        let targets: Vec<_> = targets
            .into_iter()
            .filter(|target| target.size > 0)
            .collect();
        let Some(spec_factory) = self.sandbox_runtime.warm_spec_factory.clone() else {
            if !targets.is_empty() {
                warn!(
                    "session sandbox warm pool requested for runtime without a warm sandbox spec"
                );
            }
            return Ok(None);
        };

        let mut pools = Vec::with_capacity(targets.len());
        let mut keys = Vec::with_capacity(targets.len());
        for target in targets {
            let persona = self.warm_pool_persona(&target)?;
            let spec = warm_pool_spec(&spec_factory, &target, persona.as_ref());
            let workload_key = sandbox_spec_key(&spec);
            keys.push(WarmPoolKey {
                harness: target.harness,
                repo_cache: target.repo_cache,
                persona: target.persona,
                workload_key: workload_key.clone(),
            });
            pools.push(WarmPool {
                workload_key,
                spec_factory: Arc::new(move || spec.clone()),
                target_size: target.size,
            });
        }
        let manager = Arc::new(WarmPoolManager::new(
            self.sandbox_runtime.manager.clone(),
            self.store.clone(),
            pools,
            config,
        ));
        Ok(Some(WarmPools { manager, keys }))
    }

    pub fn with_sandbox_capacity(mut self, config: SandboxCapacityConfig) -> Self {
        if !config.is_enabled() {
            return self;
        }
        self.capacity = Some(Arc::new(SandboxCapacityController::new(
            self.store.clone(),
            self.sandbox_runtime.manager.clone(),
            config,
        )));
        self
    }

    async fn run_with_running_capacity<T, F, Fut>(
        &self,
        thread_key: &ThreadKey,
        execution_id: &str,
        operation: &'static str,
        action: F,
    ) -> Result<T, SessionRuntimeError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, SessionRuntimeError>>,
    {
        if let Some(capacity) = self.capacity.as_ref() {
            capacity
                .run_with_capacity(thread_key, execution_id, operation, action)
                .await
        } else {
            action().await
        }
    }

    /// Spawn the background reaper that stops sandboxes whose total lifetime
    /// expired. No-op when max-lifetime reaping is disabled.
    pub fn with_sandbox_reaper(self, config: SandboxReaperConfig) -> Self {
        if !config.is_enabled() {
            return self;
        }
        SandboxReaper::new(
            self.sandbox_runtime.manager.clone(),
            self.store.clone(),
            config,
        )
        .spawn();
        self
    }

    /// Spawn the DB-aware cleanup worker that reaps backend sandboxes no durable
    /// session/warm-pool row references and restores idle pauses lost across
    /// control-plane restarts.
    pub fn with_sandbox_cleanup(self, config: SessionSandboxCleanupConfig) -> Self {
        if !config.is_enabled() {
            return self;
        }
        cleanup::SessionSandboxCleanupWorker::new(self.context(), config).spawn();
        self
    }

    /// Spawn the worker that expires stdout output-line events outside the
    /// configured retention window.
    pub fn with_session_event_retention(self, config: SessionEventRetentionConfig) -> Self {
        retention::SessionEventRetentionWorker::new(self.store.clone(), config).spawn();
        self
    }

    /// Create or load an internal session, automatically provisioning its
    /// derived principal when no explicit principal is supplied.
    pub async fn create_or_get_session(
        &self,
        thread_key: &ThreadKey,
        harness: impl Into<HarnessSelection>,
        persona_id: Option<&str>,
        metadata: Option<Value>,
        on_harness_conflict: HarnessConflictPolicy,
    ) -> Result<CreateOrGetSessionOutcome, SessionRuntimeError> {
        self.create_or_get_session_with_principal_admission(
            thread_key,
            harness.into(),
            persona_id,
            metadata,
            on_harness_conflict,
            None,
            SessionPrincipalAdmission::Automatic,
        )
        .await
    }

    /// Create or load an ingress session using the deployment's principal
    /// admission policy. HTTP chat ingresses use this path; internal workflows
    /// use [`Self::create_or_get_session`] or explicitly select a principal.
    pub async fn create_or_get_admitted_session(
        &self,
        thread_key: &ThreadKey,
        harness: impl Into<HarnessSelection>,
        persona_id: Option<&str>,
        metadata: Option<Value>,
        on_harness_conflict: HarnessConflictPolicy,
    ) -> Result<CreateOrGetSessionOutcome, SessionRuntimeError> {
        self.create_or_get_session_with_principal_admission(
            thread_key,
            harness.into(),
            persona_id,
            metadata,
            on_harness_conflict,
            None,
            self.session_principal_admission,
        )
        .await
    }

    /// Create or load an internal session and bind it to an existing
    /// iron-control principal selected by foreign ID. When no foreign ID is
    /// supplied, its derived principal is provisioned automatically.
    pub async fn create_or_get_session_with_principal(
        &self,
        thread_key: &ThreadKey,
        harness: impl Into<HarnessSelection>,
        persona_id: Option<&str>,
        metadata: Option<Value>,
        on_harness_conflict: HarnessConflictPolicy,
        principal_foreign_id: Option<&str>,
    ) -> Result<CreateOrGetSessionOutcome, SessionRuntimeError> {
        self.create_or_get_session_with_principal_admission(
            thread_key,
            harness.into(),
            persona_id,
            metadata,
            on_harness_conflict,
            principal_foreign_id,
            SessionPrincipalAdmission::Automatic,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn create_or_get_session_with_principal_admission(
        &self,
        thread_key: &ThreadKey,
        harness_selection: HarnessSelection,
        persona_id: Option<&str>,
        metadata: Option<Value>,
        on_harness_conflict: HarnessConflictPolicy,
        principal_foreign_id: Option<&str>,
        admission: SessionPrincipalAdmission,
    ) -> Result<CreateOrGetSessionOutcome, SessionRuntimeError> {
        let principal_foreign_id = match principal_foreign_id {
            Some(foreign_id) if foreign_id.trim().is_empty() => {
                return Err(SessionRuntimeError::BadRequest(
                    "principal must be a non-empty foreign ID".to_owned(),
                ));
            }
            Some(foreign_id) => Some(foreign_id.trim()),
            None => None,
        };
        if let HarnessSelection::Explicit(requested) = &harness_selection {
            self.admit_harness(requested)?;
        }
        let requested_harness = harness_selection.harness();
        let span = info_span!(
            "centaur.api_rs.session.create_or_get",
            component = COMPONENT_SESSION_RUNTIME,
            event = "session_create_or_get",
            "centaur.thread_key" = thread_key.as_str(),
            "centaur.harness_type" = %requested_harness,
            thread_key = %thread_key,
            harness_type = %requested_harness,
        );
        let result = async {
            info!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "session_create_or_get_started",
                thread_key = %thread_key,
                harness_type = %requested_harness,
                "creating or loading session"
            );
            let mut harness_switched = false;
            let mut session_metadata = default_metadata(metadata);
            let proxy_labels = proxy_labels_from_session_metadata(thread_key, &session_metadata);
            let registered_principal = match principal_foreign_id {
                Some(foreign_id) => self.iron_control.get_principal(foreign_id).await?,
                None => {
                    self.iron_control
                        .register_session(
                            thread_key.as_str(),
                            Some(&session_metadata),
                            admission.create_if_missing(),
                        )
                        .await?
                }
            };
            let desired_capabilities = sandbox_capabilities_from_principal(&registered_principal);
            // A session's persona is fixed by the first successful create.
            // Use the stored persona before the requested one so later persona
            // flags cannot change or invalidate an existing thread. Its
            // context is resolved once from the post-create session below.
            let existing = match self.store.get_session(thread_key).await {
                Ok(session) => Some((session.persona_id, session.harness_type)),
                Err(SessionStoreError::NotFound { .. }) => None,
                Err(error) => return Err(error.into()),
            };
            let existing_harness = existing.as_ref().map(|(_, harness)| harness.clone());
            let persona_resolution = match existing.map(|(persona_id, _)| persona_id) {
                Some(persona_id) => PersonaResolution {
                    context: None,
                    persona_id,
                    unavailable_requested_persona_id: None,
                },
                None => resolve_persona_selection(
                    self.personas.as_deref(),
                    persona_id,
                    &desired_capabilities,
                )?,
            };
            if let Some(context) = persona_resolution.context.as_ref() {
                add_persona_metadata(&mut session_metadata, context);
            }
            // Precedence: explicit harness > existing session's harness >
            // persona's default harness > caller's fallback default.
            let pinned_harness = persona_resolution
                .persona_id
                .as_deref()
                .zip(self.personas.as_deref())
                .and_then(|(persona_id, personas)| personas.harness_for(persona_id));
            let harness_type = resolve_session_harness(
                &harness_selection,
                existing_harness.as_ref(),
                pinned_harness,
            );
            // A persona default or fallback harness can also select nanocode.
            self.admit_harness(harness_type)?;
            if existing_harness.is_none()
                && pinned_harness == Some(harness_type)
                && harness_type != requested_harness
            {
                info!(
                    component = COMPONENT_SESSION_RUNTIME,
                    event = "session_harness_pinned_by_persona",
                    thread_key = %thread_key,
                    requested_harness_type = %requested_harness,
                    harness_type = %harness_type,
                    "persona default harness selected for new session"
                );
            }
            match self
                .store
                .create_or_get_session(
                    thread_key,
                    harness_type,
                    persona_resolution.persona_id.as_deref(),
                    session_metadata.clone(),
                    proxy_labels.clone(),
                )
                .await
            {
                Ok(session) => session,
                Err(SessionStoreError::HarnessConflict { existing, .. })
                    if on_harness_conflict == HarnessConflictPolicy::Restart =>
                {
                    let session = self
                        .restart_session_on_harness(thread_key, harness_type, &existing)
                        .await?;
                    harness_switched = true;
                    session
                }
                Err(error) => return Err(error.into()),
            };
            // Persist the principal OID on the session row so a resumed session
            // can recreate its sandbox after a restart without re-deriving it.
            // Existing sessions are immutable at this boundary: changing their
            // credential identity requires a different session.
            let session = self
                .store
                .bind_iron_control_principal(thread_key, &registered_principal.id)
                .await?;
            let unavailable_requested_persona_id = persona_resolution
                .unavailable_requested_persona_id
                .filter(|_| {
                    // Another first-create request may have won with a different resolution.
                    persona_resolution.persona_id == session.persona_id
                });
            if let Some(context) =
                self.resolve_stored_persona(session.persona_id.as_deref(), &desired_capabilities)?
            {
                self.store
                    .append_event(
                        thread_key,
                        None,
                        "session.persona_resolved",
                        json!({
                            "persona": context,
                            "requested_persona_id": persona_id,
                            "deployment_default_persona_id": self.default_persona_id(),
                        }),
                    )
                    .await?;
            }
            info!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "session_create_or_get_completed",
                thread_key = %thread_key,
                harness_type = %harness_type,
                status = %session.status,
                iron_control_principal_persisted = true,
                harness_switched,
                "session ready"
            );
            Ok(CreateOrGetSessionOutcome {
                session,
                harness_switched,
                unavailable_requested_persona_id,
            })
        }
        .instrument(span)
        .await;

        if let Err(error) = &result {
            error!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "session_create_or_get_failed",
                thread_key = %thread_key,
                harness_type = %requested_harness,
                %error,
                "failed to create or load session"
            );
        }
        result
    }

    /// Restart an existing session on a different harness: stop its sandbox
    /// (killing any in-flight execution), clear the harness thread state, and
    /// flip the session row to the requested harness while preserving its
    /// persona. Stored messages and events are preserved for the record, but
    /// the new harness boots with no conversational memory.
    async fn restart_session_on_harness(
        &self,
        thread_key: &ThreadKey,
        harness_type: &HarnessType,
        previous_harness: &str,
    ) -> Result<Session, SessionRuntimeError> {
        let previous = self.store.get_session(thread_key).await?;
        if let Some(sandbox_id) = previous.sandbox_id.as_deref() {
            self.sandbox_pipes.remove(sandbox_id);
            match self
                .sandbox_runtime
                .manager
                .stop(&SandboxId::new(sandbox_id))
                .await
            {
                Ok(()) | Err(SandboxError::NotFound(_)) => {}
                Err(error) => return Err(SessionRuntimeError::Sandbox(error)),
            }
        }
        let session = self
            .store
            .switch_session_harness(thread_key, harness_type)
            .await?;
        self.store
            .append_event(
                thread_key,
                None,
                "session.harness_switched",
                json!({
                    "thread_key": thread_key.as_str(),
                    "from_harness": previous_harness,
                    "to_harness": harness_type.as_ref(),
                    "stopped_sandbox_id": previous.sandbox_id,
                }),
            )
            .await?;
        info!(
            component = COMPONENT_SESSION_RUNTIME,
            event = "session_harness_switched",
            thread_key = %thread_key,
            from_harness = previous_harness,
            to_harness = %harness_type,
            stopped_sandbox_id = previous.sandbox_id.as_deref().unwrap_or(""),
            "restarted session on a new harness"
        );
        Ok(session)
    }

    pub async fn append_messages(
        &self,
        thread_key: &ThreadKey,
        messages: &[SessionMessageInput],
    ) -> Result<Vec<String>, SessionRuntimeError> {
        Ok(self
            .append_messages_with_steering(thread_key, messages)
            .await?
            .message_ids)
    }

    /// Appends messages and forwards user messages to the thread's active
    /// execution, reporting whether that steer was delivered.
    pub async fn append_messages_with_steering(
        &self,
        thread_key: &ThreadKey,
        messages: &[SessionMessageInput],
    ) -> Result<AppendMessagesOutcome, SessionRuntimeError> {
        let span = info_span!(
            "centaur.api_rs.session.messages.append",
            component = COMPONENT_SESSION_RUNTIME,
            event = "session_messages_append",
            "centaur.thread_key" = thread_key.as_str(),
            thread_key = %thread_key,
            message_count = messages.len(),
        );
        let result = async {
            if messages.is_empty() {
                return Err(SessionRuntimeError::BadRequest(
                    "messages must not be empty".to_owned(),
                ));
            }
            info!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "session_messages_append_started",
                thread_key = %thread_key,
                message_count = messages.len(),
                "appending session messages"
            );
            let message_ids = self.store.append_messages(thread_key, messages).await?;
            if let Err(error) = self.store.touch_session_sandbox_activity(thread_key).await {
                warn!(
                    component = COMPONENT_SESSION_RUNTIME,
                    event = "session_sandbox_activity_touch_failed",
                    thread_key = %thread_key,
                    %error,
                    "failed to touch sandbox activity after message append"
                );
            }
            info!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "session_messages_append_completed",
                thread_key = %thread_key,
                message_count = messages.len(),
                message_id_count = message_ids.len(),
                "session messages appended"
            );
            Ok(message_ids)
        }
        .instrument(span)
        .await;

        let message_ids = match result {
            Ok(message_ids) => message_ids,
            Err(error) => {
                error!(
                    component = COMPONENT_SESSION_RUNTIME,
                    event = "session_messages_append_failed",
                    thread_key = %thread_key,
                    message_count = messages.len(),
                    %error,
                    "failed to append session messages"
                );
                return Err(error);
            }
        };
        let steering = self
            .forward_messages_to_active_execution(thread_key, messages, &message_ids)
            .await;
        self.spawn_session_title_generation(thread_key);
        Ok(AppendMessagesOutcome {
            message_ids,
            steering,
        })
    }

    fn spawn_session_title_generation(&self, thread_key: &ThreadKey) {
        let Some(generator) = self.session_title_generator.clone() else {
            return;
        };
        if !self.session_title_in_flight.insert(thread_key.clone()) {
            self.session_title_rerun_requested
                .insert(thread_key.clone());
            return;
        }
        let store = self.store.clone();
        let in_flight = self.session_title_in_flight.clone();
        let rerun_requested = self.session_title_rerun_requested.clone();
        let thread_key = thread_key.clone();
        tokio::spawn(async move {
            // Appends skipped while generation is in flight request one more pass,
            // which lets low-signal wakeups defer to a later substantive message.
            loop {
                rerun_requested.remove(&thread_key);
                maybe_generate_session_title(store.clone(), generator.clone(), thread_key.clone())
                    .await;
                if rerun_requested.remove(&thread_key).is_some() {
                    continue;
                }

                in_flight.remove(&thread_key);
                if rerun_requested.remove(&thread_key).is_some()
                    && in_flight.insert(thread_key.clone())
                {
                    continue;
                }
                break;
            }
        });
    }

    /// Pauses the session's sandbox now, exactly as its idle timeout would, so
    /// the next turn resumes it. Returns whether it paused: a session with no
    /// sandbox, an unfinished execution, or an already-suspended sandbox is
    /// left alone.
    pub async fn pause_idle_session(
        &self,
        thread_key: &ThreadKey,
    ) -> Result<bool, SessionRuntimeError> {
        let session = self.store.get_session(thread_key).await?;
        let Some(sandbox_id) = session.sandbox_id else {
            return Ok(false);
        };
        let Some(execution) = self.store.latest_execution_for_thread(thread_key).await? else {
            return Ok(false);
        };
        record_idle_pause(
            &self.context(),
            thread_key,
            &execution.execution_id,
            &sandbox_id,
            None,
        )
        .await
    }

    /// Stop and delete a session's sandbox for a caller that will not use it
    /// again; a later turn provisions a fresh one. Refuses while a turn is
    /// queued or running. Returns the released sandbox id, or `None` if the
    /// session had none.
    ///
    /// The sandbox is detached before it is stopped, so if the stop fails the
    /// unreferenced sandbox is still reaped by the cleanup worker.
    pub async fn release_session_sandbox(
        &self,
        thread_key: &ThreadKey,
    ) -> Result<Option<String>, SessionRuntimeError> {
        let Some(sandbox_id) = self.store.detach_idle_session_sandbox(thread_key).await? else {
            return Ok(None);
        };
        self.sandbox_pipes.remove(&sandbox_id);
        let stopped = match self
            .sandbox_runtime
            .manager
            .stop(&SandboxId::new(sandbox_id.clone()))
            .await
        {
            Ok(()) | Err(SandboxError::NotFound(_)) => Ok(()),
            Err(error) => Err(error),
        };
        let mut payload = json!({
            "thread_key": thread_key.as_str(),
            "sandbox_id": sandbox_id,
        });
        let event_type = match &stopped {
            Ok(()) => "session.sandbox_released",
            Err(error) => {
                payload["error"] = json!(error.to_string());
                "session.sandbox_release_failed"
            }
        };
        self.store
            .append_event(thread_key, None, event_type, payload)
            .await?;
        stopped?;
        Ok(Some(sandbox_id))
    }

    /// Stop every non-terminal sandbox the backend currently owns.
    ///
    /// Intended for a clean control-plane shutdown (e.g. before a deploy):
    /// each sandbox is stopped independently so one failure does not abort the
    /// rest, and the [`DrainReport`] records which were stopped and which
    /// failed so the caller can surface partial failure.
    ///
    /// Without `force`, only sandboxes durably known to be idle are stopped.
    /// Active, provisioning, and otherwise unknown sandboxes are left running
    /// and reported as `busy`. With `force`, every non-terminal sandbox is
    /// stopped regardless.
    pub async fn drain(&self, force: bool) -> Result<DrainReport, SessionRuntimeError> {
        // Block new execution admission while each sandbox's durable state is
        // checked and acted on, closing the idle-check/stop race in this runtime.
        let _admission = self.execution_admission.write().await;
        let observed = self.sandbox_runtime.manager.list_observed().await?;
        let mut report = DrainReport::default();
        for sandbox in observed {
            if sandbox.status.is_terminal() {
                continue;
            }
            let id = sandbox.id.as_str().to_owned();
            // Code Mode sandboxes serve no session execution, so idleness cannot
            // be proven from durable state. A graceful drain leaves them for the
            // reaper and the next call; a forced drain still stops them.
            if drain_skips_sandbox(&sandbox, force) {
                continue;
            }
            if !force && !self.store.sandbox_is_idle_for_drain(&id).await? {
                report.busy.push(id);
                continue;
            }
            match self.sandbox_runtime.manager.stop(&sandbox.id).await {
                Ok(()) => {
                    self.sandbox_pipes.remove(&id);
                    if let Err(error) = self
                        .store
                        .mark_warm_sandbox_failed(&id, "sandbox drained")
                        .await
                    {
                        warn!(sandbox_id = %id, %error, "drain failed to clear warm sandbox row");
                        report.failed.push(DrainFailure {
                            sandbox_id: id.clone(),
                            error: error.to_string(),
                        });
                    }
                    report.stopped.push(id);
                }
                Err(error) => {
                    warn!(sandbox_id = %id, %error, "drain failed to stop sandbox");
                    report.failed.push(DrainFailure {
                        sandbox_id: id,
                        error: error.to_string(),
                    });
                }
            }
        }
        Ok(report)
    }

    pub async fn stop_workflow_owned_sandboxes(
        &self,
        workflow_run_id: &str,
        reason: &str,
    ) -> Result<WorkflowSandboxCleanupReport, SessionRuntimeError> {
        let sandboxes = self
            .store
            .list_workflow_owned_sandboxes(workflow_run_id)
            .await?;
        let mut report = WorkflowSandboxCleanupReport::default();

        for sandbox in sandboxes {
            let sandbox_id = sandbox.sandbox_id;
            let thread_key = sandbox.thread_key;
            self.sandbox_pipes.remove(&sandbox_id);
            let id = SandboxId::new(sandbox_id.clone());
            let mut missing = false;
            match self.sandbox_runtime.manager.stop(&id).await {
                Ok(()) => report.stopped.push(sandbox_id.clone()),
                Err(SandboxError::NotFound(_)) => {
                    missing = true;
                    report.missing.push(sandbox_id.clone());
                }
                Err(error) => {
                    let error = error.to_string();
                    warn!(
                        thread_key = %thread_key,
                        sandbox_id,
                        workflow_run_id,
                        reason,
                        %error,
                        "failed to stop workflow-owned sandbox"
                    );
                    report.failed.push(DrainFailure {
                        sandbox_id: sandbox_id.clone(),
                        error: error.clone(),
                    });
                    if let Err(event_error) = self
                        .store
                        .append_event(
                            &thread_key,
                            None,
                            "session.workflow_sandbox_stop_failed",
                            json!({
                                "thread_key": thread_key.as_str(),
                                "sandbox_id": sandbox_id,
                                "workflow_run_id": workflow_run_id,
                                "reason": reason,
                                "error": error,
                            }),
                        )
                        .await
                    {
                        warn!(
                            thread_key = %thread_key,
                            sandbox_id,
                            workflow_run_id,
                            %event_error,
                            "failed to append workflow sandbox stop failure event"
                        );
                    }
                    continue;
                }
            }

            if let Err(error) = self
                .store
                .mark_warm_sandbox_failed(&sandbox_id, "workflow-owned sandbox stopped")
                .await
            {
                warn!(
                    thread_key = %thread_key,
                    sandbox_id,
                    workflow_run_id,
                    %error,
                    "failed to mark workflow-owned warm sandbox failed"
                );
            }

            let cleared = self
                .store
                .clear_sandbox_id_if_matches(&thread_key, &sandbox_id)
                .await?;
            if let Err(error) = self
                .store
                .append_event(
                    &thread_key,
                    None,
                    "session.workflow_sandbox_stopped",
                    json!({
                        "thread_key": thread_key.as_str(),
                        "sandbox_id": sandbox_id,
                        "workflow_run_id": workflow_run_id,
                        "reason": reason,
                        "missing": missing,
                        "cleared": cleared,
                    }),
                )
                .await
            {
                warn!(
                    thread_key = %thread_key,
                    sandbox_id,
                    workflow_run_id,
                    %error,
                    "failed to append workflow sandbox cleanup event"
                );
            }
        }

        Ok(report)
    }

    pub async fn execute_session(
        &self,
        thread_key: &ThreadKey,
        input: ExecuteSessionInput,
    ) -> Result<SessionExecution, SessionRuntimeError> {
        self.execute_session_impl(thread_key, input, None).await
    }

    async fn drive_session_execution(
        &self,
        thread_key: &ThreadKey,
        execution_id: &str,
        input: ExecuteSessionInput,
    ) -> Result<SessionExecution, SessionRuntimeError> {
        self.execute_session_impl(thread_key, input, Some(execution_id))
            .await
    }

    async fn execute_session_impl(
        &self,
        thread_key: &ThreadKey,
        input: ExecuteSessionInput,
        persisted_execution_id: Option<&str>,
    ) -> Result<SessionExecution, SessionRuntimeError> {
        let admission = self.execution_admission.read().await;
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err(SessionRuntimeError::ShuttingDown);
        }
        let persisted_request = persisted_execution_id
            .is_none()
            .then(|| persisted_execute_request(&input))
            .transpose()?;
        let ExecuteSessionInput {
            idempotency_key,
            metadata,
            input_lines,
            idle_timeout_ms,
            max_duration_ms,
        } = input;
        let input_line_count = input_lines.len();
        let idempotency_key_present = idempotency_key.is_some();
        let span = info_span!(
            "centaur.api_rs.session.execute",
            component = COMPONENT_SESSION_RUNTIME,
            event = "session_execute",
            "centaur.thread_key" = thread_key.as_str(),
            "centaur.execution_id" = tracing::field::Empty,
            "centaur.sandbox_id" = tracing::field::Empty,
            thread_key = %thread_key,
            execution_id = tracing::field::Empty,
            sandbox_id = tracing::field::Empty,
            input_line_count,
            idempotency_key_present,
        );
        let result = async {
            info!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "session_execute_started",
                thread_key = %thread_key,
                input_line_count,
                idempotency_key_present,
                "starting session execution"
            );
            let session = self.store.get_session(thread_key).await?;
            // A fresh execution must be admitted before its execution row is
            // created. Replayed (already-persisted) executions are checked by
            // `ensure_session_sandbox` so they fail durably instead of looping.
            if persisted_execution_id.is_none() {
                self.admit_harness(&session.harness_type)?;
            }
            let harness_label = session.harness_type.to_string();
            validate_input_lines(&input_lines)?;
            let (idle_timeout, max_duration) = duration_options(idle_timeout_ms, max_duration_ms)?;
            // `nanocode` turns run in the brain: no execution row, no sandbox,
            // and no spawned driver. The brain owns the turn from here.
            if persisted_execution_id.is_none()
                && let Some(brain) = self.nanocode_brain(&session)
            {
                return self
                    .submit_brain_turn(
                        &brain,
                        thread_key,
                        &session,
                        ExecuteSessionInput {
                            idempotency_key,
                            metadata,
                            input_lines,
                            idle_timeout_ms,
                            max_duration_ms,
                        },
                    )
                    .await;
            }
            let requester_metadata = metadata.clone();
            let persona_model = self.persona_model(&session);
            let input_lines = match persona_model {
                Some(model) => input_lines_with_persona_model(input_lines, model),
                None => input_lines,
            };

            let claim = if let Some(execution_id) = persisted_execution_id {
                span.record("centaur.execution_id", execution_id);
                span.record("execution_id", execution_id);
                self.store.mark_execution_running(execution_id).await?
            } else {
                let execution = self
                    .store
                    .create_execution_with_request(
                        thread_key,
                        idempotency_key.as_deref(),
                        execution_metadata(
                            metadata,
                            idle_timeout_ms,
                            max_duration_ms,
                            persona_model,
                        ),
                        persisted_request.expect("new executions have a persisted request"),
                    )
                    .await?;
                span.record(
                    "centaur.execution_id",
                    execution.execution.execution_id.as_str(),
                );
                span.record("execution_id", execution.execution.execution_id.as_str());
                if !execution.created && execution.execution.status != ExecutionStatus::Queued {
                    info!(
                        component = COMPONENT_SESSION_RUNTIME,
                        event = "session_execute_idempotent_replay",
                        thread_key = %thread_key,
                        execution_id = %execution.execution.execution_id,
                        status = %execution.execution.status,
                        "returning existing execution"
                    );
                    return Ok(execution.execution);
                }
                self.store
                    .mark_execution_running(&execution.execution.execution_id)
                    .await?
            };
            let execution = claim.execution;
            if execution.thread_key != *thread_key {
                return Err(SessionRuntimeError::BadRequest(format!(
                    "execution {} belongs to thread {}, not {}",
                    execution.execution_id, execution.thread_key, thread_key
                )));
            }
            span.record("centaur.execution_id", execution.execution_id.as_str());
            span.record("execution_id", execution.execution_id.as_str());
            if !claim.claimed {
                // A concurrent request with the same idempotency key claimed
                // the execution first (or it already reached a terminal
                // state). Do not drive it again — return the current row so
                // the caller can attach to the event stream.
                info!(
                    component = COMPONENT_SESSION_RUNTIME,
                    event = "session_execute_not_claimed",
                    thread_key = %thread_key,
                    execution_id = %execution.execution_id,
                    status = %execution.status,
                    "execution was already claimed or terminal"
                );
                return Ok(execution);
            }
            // Own the execution's stdout before anything else can fail: every
            // error from here until the input reaches a sandbox is recorded as
            // this execution's failure, which requires that ownership. An
            // unrecorded error would leave the row running with no sandbox
            // until the orphan scan's grace expires.
            if let Err(error) = self.claim_stdout_owner(&execution.execution_id).await {
                self.handle_stdout_claim_failure(thread_key, &execution.execution_id, &error)
                    .await;
                return Err(error);
            }
            // Re-read now that this execution's row is committed: a sandbox
            // release that ran before it was visible has detached the sandbox
            // read above, and this turn must not reuse it.
            let session = match self.store.get_session(thread_key).await {
                Ok(session) => session,
                Err(error) => {
                    let error = SessionRuntimeError::Store(error);
                    self.record_execution_failure(thread_key, &execution.execution_id, &error)
                        .await;
                    return Err(error);
                }
            };
            // Until its input reaches a sandbox, this execution belongs to this
            // dispatch, not to a stdout pump left over from an earlier turn.
            let dispatching =
                DispatchingExecution::new(&self.dispatching_executions, &execution.execution_id);
            drop(admission);
            let execution_trace_span = info_span!(
                parent: None,
                "centaur.api_rs.session.execution",
                component = COMPONENT_SESSION_RUNTIME,
                event = "session_execution",
                "lmnr.span.type" = "DEFAULT",
                "lmnr.span.output" = tracing::field::Empty,
                "otel.status_code" = tracing::field::Empty,
                "lmnr.association.properties.session_id" = thread_key.as_str(),
                "lmnr.association.properties.metadata.execution_id" = execution.execution_id.as_str(),
                "lmnr.association.properties.metadata.thread_key" = thread_key.as_str(),
                "centaur.thread_key" = thread_key.as_str(),
                "centaur.execution_id" = execution.execution_id.as_str(),
                "centaur.sandbox_id" = tracing::field::Empty,
                thread_key = %thread_key,
                execution_id = %execution.execution_id,
                sandbox_id = tracing::field::Empty,
            );
            if let Some(traceparent) = execution_traceparent(&execution) {
                set_span_parent_from_traceparent(&execution_trace_span, traceparent);
            }
            let traceparent = centaur_telemetry::traceparent_for_span(&execution_trace_span);
            if let Some(traceparent) = traceparent.as_deref()
                && execution_traceparent(&execution) != Some(traceparent)
                && let Err(error) = self
                    .store
                    .set_execution_traceparent(&execution.execution_id, traceparent)
                    .await
            {
                let error = SessionRuntimeError::Store(error);
                self.record_execution_failure(thread_key, &execution.execution_id, &error)
                    .await;
                return Err(error);
            }
            self.execution_spans
                .lock()
                .await
                .insert(execution.execution_id.clone(), execution_trace_span.clone());
            record_session_execution_started(&harness_label);
            if let Err(error) = self
                .store
                .append_event(
                    thread_key,
                    Some(&execution.execution_id),
                    "session.execution_started",
                    json!({
                        "execution_id": execution.execution_id,
                        "thread_key": thread_key.as_str(),
                        "input_line_count": input_line_count,
                        "idle_timeout_ms": idle_timeout_ms,
                        "max_duration_ms": max_duration_ms,
                    }),
                )
                .await
            {
                let error = SessionRuntimeError::Store(error);
                self.record_execution_failure(thread_key, &execution.execution_id, &error)
                    .await;
                return Err(error);
            }
            let requester_principal_id = match self
                .resolve_requester_principal(
                    thread_key,
                    Some(&execution.execution_id),
                    requester_metadata.as_ref(),
                )
                .await
            {
                Ok(requester_principal_id) => requester_principal_id,
                Err(error) => {
                    self.record_execution_failure(thread_key, &execution.execution_id, &error)
                        .await;
                    return Err(error);
                }
            };
            let input_lines = match requester_principal_id {
                Some(_) => match self
                    .linked_requester_context(thread_key, requester_metadata.as_ref())
                    .await
                {
                    Some(note) => input_lines_with_user_note(input_lines, &note),
                    None => input_lines,
                },
                None => input_lines,
            };
            let desired_capabilities = match self
                .resolve_sandbox_capabilities(session.iron_control_principal.as_deref())
                .await
            {
                Ok(capabilities) => capabilities,
                Err(error) => {
                    self.record_execution_failure(thread_key, &execution.execution_id, &error)
                        .await;
                    return Err(error);
                }
            };

            let sandbox_id = match self
                .ensure_session_sandbox(EnsureSessionSandboxRequest {
                    thread_key,
                    harness_type: &session.harness_type,
                    persona_id: session.persona_id.as_deref(),
                    existing_sandbox_id: session.sandbox_id.as_deref(),
                    existing_sandbox_capabilities: session.sandbox_capabilities.as_ref(),
                    iron_control_principal: session.iron_control_principal.as_deref(),
                    requester_principal: requester_principal_id.as_deref(),
                    proxy_labels: &session.proxy_labels,
                    desired_capabilities: &desired_capabilities,
                    execution_id: &execution.execution_id,
                })
                .instrument(execution_trace_span.clone())
                .await
            {
                Ok(sandbox_id) => sandbox_id,
                Err(error) => {
                    self.record_execution_failure(thread_key, &execution.execution_id, &error)
                        .await;
                    return Err(error);
                }
            };
            span.record("centaur.sandbox_id", sandbox_id.as_str());
            span.record("sandbox_id", sandbox_id.as_str());
            execution_trace_span.record("centaur.sandbox_id", sandbox_id.as_str());
            execution_trace_span.record("sandbox_id", sandbox_id.as_str());

            let pipe = match self
                .ensure_session_pipe(thread_key, &sandbox_id)
                .instrument(execution_trace_span.clone())
                .await
            {
                Ok(pipe) => pipe,
                Err(error) => {
                    self.record_execution_failure(thread_key, &execution.execution_id, &error)
                        .await;
                    return Err(error);
                }
            };

            let trace = SessionTraceContext::for_execution(
                Some(&execution_trace_span),
                traceparent.or_else(|| execution_traceparent(&execution).map(ToOwned::to_owned)),
                Some(&execution.execution_id),
            );
            let input_lines = input_lines_with_session_context(
                thread_key,
                &trace,
                &input_lines,
            );
            if let Err(error) = write_input_lines(
                &pipe,
                &input_lines,
                thread_key,
                &execution.execution_id,
                Some(&sandbox_id),
            )
            .instrument(execution_trace_span.clone())
            .await
            {
                self.record_execution_failure(thread_key, &execution.execution_id, &error)
                    .await;
                return Err(error);
            }
            drop(dispatching);

            if let Some(max_duration) = max_duration {
                spawn_max_duration_failure(
                    self.context(),
                    thread_key.clone(),
                    execution.execution_id.clone(),
                    max_duration,
                    idle_timeout,
                );
            }

            info!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "session_execute_completed",
                thread_key = %thread_key,
                execution_id = %execution.execution_id,
                sandbox_id = %sandbox_id,
                status = %execution.status,
                completion_reason = "input_accepted",
                "session execution accepted input"
            );
            Ok(execution)
        }
        .instrument(span.clone())
        .await;

        if let Err(error) = &result {
            error!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "session_execute_failed",
                thread_key = %thread_key,
                input_line_count,
                %error,
                "session execution failed"
            );
        }
        result
    }

    /// Persist an execution request and return before sandbox provisioning or
    /// stdin delivery. The queued row is the durable handoff boundary for HTTP
    /// callers: a background driver handles the live attempt, while the
    /// orphan-adoption scan replays a queued request after process restart.
    pub async fn enqueue_session_execution(
        &self,
        thread_key: &ThreadKey,
        input: ExecuteSessionInput,
    ) -> Result<SessionExecution, SessionRuntimeError> {
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err(SessionRuntimeError::ShuttingDown);
        }
        let session = self.store.get_session(thread_key).await?;
        // Fail the HTTP request before persisting an execution row: without a
        // configured brain this harness cannot run anywhere.
        self.admit_harness(&session.harness_type)?;
        validate_input_lines(&input.input_lines)?;
        let _ = duration_options(input.idle_timeout_ms, input.max_duration_ms)?;
        self.refuse_unlinked_requester(
            thread_key,
            input.idempotency_key.as_deref(),
            input.metadata.as_ref(),
        )
        .await?;
        // `nanocode` turns are submitted to the brain, which owns the turn and
        // its transcript. api-rs persists no execution row, provisions no
        // sandbox, and spawns no driver for them.
        if let Some(brain) = self.nanocode_brain(&session) {
            return self
                .submit_brain_turn(&brain, thread_key, &session, input)
                .await;
        }
        let _admission = self.execution_admission.read().await;
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err(SessionRuntimeError::ShuttingDown);
        }
        // The persisted request keeps the caller's lines; the driver pins
        // them to the persona model when it writes them to the sandbox.
        let persona_model = self.persona_model(&session);

        let request = persisted_execute_request(&input)?;
        let execution = self
            .store
            .create_execution_with_request(
                thread_key,
                input.idempotency_key.as_deref(),
                execution_metadata(
                    input.metadata.clone(),
                    input.idle_timeout_ms,
                    input.max_duration_ms,
                    persona_model,
                ),
                request,
            )
            .await?;

        if execution.execution.status == ExecutionStatus::Queued {
            let persisted_input = if execution.created {
                input
            } else {
                self.load_persisted_execute_request(&execution.execution.execution_id)
                    .await?
            };
            self.spawn_session_execution(
                thread_key.clone(),
                execution.execution.execution_id.clone(),
                persisted_input,
            );
        }

        info!(
            component = COMPONENT_SESSION_RUNTIME,
            event = "session_execute_enqueued",
            thread_key = %thread_key,
            execution_id = %execution.execution.execution_id,
            status = %execution.execution.status,
            created = execution.created,
            "persisted session execution request"
        );
        Ok(execution.execution)
    }

    /// Submit one `nanocode` turn to the brain and return the execution-shaped
    /// response the `/execute` contract expects. The execution id is the brain
    /// request id, so a retried execute with the same idempotency key maps to
    /// the same turn.
    async fn submit_brain_turn(
        &self,
        brain: &BrainClient,
        thread_key: &ThreadKey,
        session: &Session,
        input: ExecuteSessionInput,
    ) -> Result<SessionExecution, SessionRuntimeError> {
        let folded = fold_brain_input_lines(input.input_lines);
        if folded.len() != 1 {
            return Err(SessionRuntimeError::BadRequest(format!(
                "nanocode turns take exactly one input line, got {}",
                folded.len()
            )));
        }
        let request_id = brain::request_id(thread_key, input.idempotency_key.as_deref());
        let resolved_bot = self.brain_bot_config(thread_key, session).await?;
        let line = folded.into_iter().next().expect("exactly one input line");
        let line = match resolved_bot.as_ref() {
            Some((bot, true)) => {
                let pinned_model = bot
                    .model
                    .as_deref()
                    .filter(|m| !m.trim().is_empty())
                    .or_else(|| self.persona_model(session));
                let pinned_thinking = bot
                    .thinking_level
                    .as_deref()
                    .filter(|t| !t.trim().is_empty());
                input_line_with_pins(line, pinned_model, pinned_thinking, true)
            }
            Some((bot, false)) => {
                let default_model = bot.model.as_deref().filter(|m| !m.trim().is_empty());
                let default_thinking = bot
                    .thinking_level
                    .as_deref()
                    .filter(|t| !t.trim().is_empty());
                let line = input_line_with_pins(line, self.persona_model(session), None, true);
                input_line_with_pins(line, default_model, default_thinking, false)
            }
            None => input_line_with_pins(line, self.persona_model(session), None, true),
        };
        let line = input_line_with_session_context(
            thread_key,
            &SessionTraceContext::for_execution(None, None, Some(&request_id)),
            &line,
        );
        let input_line = brain_input_line(&line)?;
        // On a 1:1 DM with a named Slack bot, the session's primary principal is
        // the user's `slack_dm` principal and the bot's principal layers below
        // as a fallback so the union of both applies with the user taking precedence.
        let fallback_principal = if thread_key.is_slack_dm() {
            resolved_bot
                .as_ref()
                .filter(|(_, pinned)| *pinned)
                .and_then(|(bot, _)| bot.principal_id.as_deref())
                .map(str::trim)
                .filter(|fb| {
                    !fb.is_empty()
                        && session.iron_control_principal.as_deref().map(str::trim) != Some(*fb)
                })
        } else {
            None
        };
        let grant = self
            .brain_tool_token(
                thread_key,
                session,
                &request_id,
                input.metadata.as_ref(),
                fallback_principal,
            )
            .await;
        let hands_token = self.brain_hands_token(thread_key, session, &request_id);
        let system_prompt = self
            .brain_system_prompt(
                thread_key,
                grant.as_ref().map(|(_, grant)| grant),
                resolved_bot
                    .as_ref()
                    .and_then(|(b, _)| b.system_prompt.as_deref()),
            )
            .await?;
        let fallback_model = input_line
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(str::to_owned);
        let fallback_reasoning = input_line
            .get("reasoning")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .map(str::to_owned);
        let traceparent = centaur_telemetry::traceparent_for_span(&tracing::Span::current());
        let submitted = brain
            .submit_turn(
                thread_key,
                &request_id,
                input_line,
                false,
                grant.as_ref().map(|(token, _)| token.as_str()),
                hands_token.as_deref(),
                system_prompt.as_deref(),
                input.metadata.as_ref(),
                traceparent.as_deref(),
            )
            .await?;
        info!(
            component = COMPONENT_SESSION_RUNTIME,
            event = "session_brain_turn_submitted",
            thread_key = %thread_key,
            execution_id = %submitted.request_id,
            status = %submitted.status,
            created = submitted.created,
            "submitted nanocode turn to the brain"
        );
        Ok(brain_session_execution(
            thread_key,
            &submitted,
            input.idempotency_key,
            fallback_model.as_deref(),
            fallback_reasoning.as_deref(),
        ))
    }

    /// Returns `(config, pinned)`, where `pinned = true` for a named Slack
    /// bot (overrides caller model/thinking) and `pinned = false` for a
    /// principal's default bot (only fills in when the caller omitted them).
    async fn brain_bot_config(
        &self,
        thread_key: &ThreadKey,
        session: &Session,
    ) -> Result<Option<(BotBrainConfig, bool)>, SessionRuntimeError> {
        let Some(source) = self.system_prompts.as_ref() else {
            return Ok(None);
        };
        if let Some(slug) = thread_key.slack_bot_slug() {
            return source
                .bot_config(slug)
                .await
                .map(|cfg| cfg.map(|c| (c, true)))
                .map_err(|error| {
                    SessionRuntimeError::SystemPrompt(format!(
                        "failed to load config for bot {slug:?}: {error}"
                    ))
                });
        }
        let Some(principal) = session.iron_control_principal.as_deref() else {
            return Ok(None);
        };
        match source.principal_default_bot_config(principal).await {
            Ok(cfg) => Ok(cfg.map(|c| (c, false))),
            Err(error) => {
                warn!(
                    component = COMPONENT_SESSION_RUNTIME,
                    event = "session_principal_default_bot_load_failed",
                    thread_key = %thread_key,
                    principal = %principal,
                    error = %error,
                    "failed to load principal default bot config; continuing without default bot"
                );
                Ok(None)
            }
        }
    }

    /// The custom system prompt for one `nanocode` turn, or `None` when there
    /// is no source and nothing is set. It is, separated by rules: the listed
    /// Console skills (see [`Self::brain_prompt_skills`]), the deployment-wide
    /// prompt, and for named bot sessions the bot's prompt.
    async fn brain_system_prompt(
        &self,
        thread_key: &ThreadKey,
        grant: Option<&TurnGrant>,
        bot_prompt: Option<&str>,
    ) -> Result<Option<String>, SessionRuntimeError> {
        let Some(source) = self.system_prompts.as_ref() else {
            return Ok(None);
        };
        let deployment_prompt = match source.system_prompt().await {
            Ok(prompt) => prompt.filter(|p| !p.trim().is_empty()),
            Err(error) => {
                warn!(
                    component = COMPONENT_SESSION_RUNTIME,
                    event = "session_brain_system_prompt_failed",
                    thread_key = %thread_key,
                    %error,
                    "reading the custom system prompt failed; the turn runs without it"
                );
                None
            }
        };
        let bot_prompt = bot_prompt
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_owned);
        let skills = match grant {
            Some(grant) => self.brain_prompt_skills(thread_key, source, grant).await,
            None => None,
        };
        let parts: Vec<String> = [skills, deployment_prompt, bot_prompt]
            .into_iter()
            .flatten()
            .collect();
        Ok((!parts.is_empty()).then(|| parts.join("\n\n---\n\n")))
    }

    /// The section listing the Console skills a `nanocode` turn's principal
    /// may read, when the turn may call the `centaur_skills` connector that
    /// reads them; `None` when none are listed. Failing to load them runs the
    /// turn without the list; the connector can still search.
    async fn brain_prompt_skills(
        &self,
        thread_key: &ThreadKey,
        source: &Arc<dyn SystemPromptSource>,
        grant: &TurnGrant,
    ) -> Option<String> {
        if !grant.tools.allows(SKILLS_CONNECTOR) {
            return None;
        }
        match source.prompt_skills(&grant.principal).await {
            Ok(skills) => prompt_skills_section(&skills),
            Err(error) => {
                warn!(
                    component = COMPONENT_SESSION_RUNTIME,
                    event = "session_brain_prompt_skills_failed",
                    thread_key = %thread_key,
                    principal_id = %grant.principal,
                    %error,
                    "reading the prompt's Console skills failed; the turn runs without them"
                );
                None
            }
        }
    }

    /// The Code Mode turn token for one `nanocode` turn and the grant it
    /// carries, or `None` when the turn gets no Code Mode tools: no signer is
    /// configured, the session has no principal, or resolving its policy
    /// failed (the turn then still runs, only without tools).
    ///
    /// The token names the session's principal, the requesting user's
    /// principal (whose always-available OAuth credentials iron-proxy layers
    /// on top), and the principal's tool filter. Steers do not mint one: a
    /// steer folds into a turn that already has its own, and re-minting would
    /// let a second user's credentials into someone else's turn.
    async fn brain_tool_token(
        &self,
        thread_key: &ThreadKey,
        session: &Session,
        execution_id: &str,
        metadata: Option<&Value>,
        fallback_principal: Option<&str>,
    ) -> Option<(String, TurnGrant)> {
        let signer = self.codemode_token_signer.as_ref()?;
        let principal = session
            .iron_control_principal
            .as_deref()
            .map(str::trim)
            .filter(|principal| !principal.is_empty())?;
        let fallback_principal = fallback_principal
            .map(str::trim)
            .filter(|fb| !fb.is_empty() && *fb != principal);
        let policy = match self
            .resolve_tool_host_call_policy_with_fallback(principal, fallback_principal)
            .await
        {
            Ok(policy) => policy,
            Err(error) => {
                warn!(
                    component = COMPONENT_SESSION_RUNTIME,
                    event = "session_brain_tool_policy_failed",
                    thread_key = %thread_key,
                    principal_id = principal,
                    %error,
                    "resolving the Code Mode tool policy failed; the turn runs without tools"
                );
                return None;
            }
        };
        let requester = self
            .resolve_requester_principal(thread_key, None, metadata)
            .await
            .unwrap_or(None);
        let grant = TurnGrant {
            principal: principal.to_owned(),
            fallback_principal: fallback_principal.map(ToOwned::to_owned),
            requester,
            thread_key: thread_key.as_str().to_owned(),
            execution_id: execution_id.to_owned(),
            tools: codemode_tool_policy(policy.tool_filter()),
        };
        match signer.sign(&grant, unix_now_secs()) {
            Ok((token, _)) => Some((token, grant)),
            Err(error) => {
                warn!(
                    component = COMPONENT_SESSION_RUNTIME,
                    event = "session_brain_tool_token_failed",
                    thread_key = %thread_key,
                    %error,
                    "signing the Code Mode turn token failed; the turn runs without tools"
                );
                None
            }
        }
    }

    /// The hands token for one `nanocode` turn, or `None` when hands are off,
    /// no signer is configured, or the session has no principal.
    ///
    /// A hand belongs to its thread and the thread's principal for the hand's
    /// whole life, so the token deliberately names no requester: a hand never
    /// carries one user's credentials into another user's turn. It is signed
    /// for the `centaur-hands` audience, so neither the Code Mode executor nor
    /// the tenancy proxy accepts it, and the lease API accepts nothing else.
    fn brain_hands_token(
        &self,
        thread_key: &ThreadKey,
        session: &Session,
        execution_id: &str,
    ) -> Option<String> {
        if !self.hands_tokens {
            return None;
        }
        let signer = self.codemode_token_signer.as_ref()?;
        let principal = session
            .iron_control_principal
            .as_deref()
            .map(str::trim)
            .filter(|principal| !principal.is_empty())?;
        let grant = TurnGrant {
            principal: principal.to_owned(),
            fallback_principal: None,
            requester: None,
            thread_key: thread_key.as_str().to_owned(),
            execution_id: execution_id.to_owned(),
            tools: ToolPolicy::default(),
        };
        match signer.sign_for(&grant, unix_now_secs(), HANDS_AUDIENCE) {
            Ok((token, _)) => Some(token),
            Err(error) => {
                warn!(
                    component = COMPONENT_SESSION_RUNTIME,
                    event = "session_brain_hands_token_failed",
                    thread_key = %thread_key,
                    %error,
                    "signing the hands token failed; the turn cannot check out a hand"
                );
                None
            }
        }
    }

    /// Cancel the thread's running brain turn, if any.
    async fn interrupt_brain_turn(
        &self,
        brain: &BrainClient,
        thread_key: &ThreadKey,
        reason: &str,
    ) -> Result<InterruptExecutionOutcome, SessionRuntimeError> {
        let interrupted = brain.interrupt(thread_key, reason).await?;
        Ok(InterruptExecutionOutcome {
            interrupted: interrupted.interrupted,
            execution_id: interrupted.request_id,
        })
    }

    /// Fold appended user messages into the thread's running brain turn.
    ///
    /// The brain turns a steer with no running turn into a queued turn of its
    /// own, so this asks the brain for the thread's unfinished turns first and
    /// only submits when one is running. Without a running turn it reports
    /// `NoActiveExecution` and the caller starts a turn instead.
    async fn submit_brain_steer(
        &self,
        brain: &BrainClient,
        thread_key: &ThreadKey,
        session: &Session,
        input_lines: Vec<String>,
    ) -> SteeringOutcome {
        let status = match brain.thread_status(thread_key).await {
            Ok(status) => status,
            Err(error) => {
                // Nothing was submitted, so no turn saw the messages.
                warn!(
                    component = COMPONENT_SESSION_RUNTIME,
                    event = "session_brain_thread_status_failed",
                    thread_key = %thread_key,
                    %error,
                    "brain thread status lookup failed during steering"
                );
                return SteeringOutcome {
                    status: SteeringStatus::NotDelivered,
                    execution_id: None,
                };
            }
        };
        let Some(active_request_id) = status.running else {
            info!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "session_brain_steer_no_active_turn",
                thread_key = %thread_key,
                input_line_count = input_lines.len(),
                queued_turn_count = status.queued.len(),
                "no running brain turn to steer; appended messages were stored only"
            );
            return SteeringOutcome {
                status: SteeringStatus::NoActiveExecution,
                execution_id: None,
            };
        };
        let input_lines = fold_brain_input_lines(input_lines);
        let input_lines = match self.persona_model(session) {
            Some(model) => input_lines_with_persona_model(input_lines, model),
            None => input_lines,
        };
        let trace = SessionTraceContext::for_execution(None, None, Some(&active_request_id));
        let mut execution_id = active_request_id;
        for line in input_lines {
            let line = input_line_with_session_context(thread_key, &trace, &line);
            let input_line = match brain_input_line(&line) {
                Ok(input_line) => input_line,
                Err(error) => {
                    warn!(
                        component = COMPONENT_SESSION_RUNTIME,
                        event = "session_brain_steer_line_invalid",
                        thread_key = %thread_key,
                        %error,
                        "steer line was not a blocks-protocol JSON object"
                    );
                    return SteeringOutcome {
                        status: SteeringStatus::NotDelivered,
                        execution_id: Some(execution_id),
                    };
                }
            };
            // A steer folds into the running turn and uses its tokens. It
            // mints none: a steer that becomes a turn of its own runs without
            // Code Mode, so a hand would be no use to it.
            match brain
                .submit_turn(
                    thread_key,
                    &brain::new_request_id(),
                    input_line,
                    true,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
            {
                Ok(submitted) if submitted.steered => {}
                Ok(submitted) => {
                    // The turn ended before the steer landed, so the brain
                    // queued this line as a turn of its own.
                    warn!(
                        component = COMPONENT_SESSION_RUNTIME,
                        event = "session_brain_steer_became_turn",
                        thread_key = %thread_key,
                        execution_id = %submitted.request_id,
                        "brain queued a steer as a new turn"
                    );
                    execution_id = submitted.request_id;
                }
                Err(error) => {
                    let status = if error.is_rejected() {
                        SteeringStatus::NotDelivered
                    } else {
                        SteeringStatus::DeliveryUnknown
                    };
                    warn!(
                        component = COMPONENT_SESSION_RUNTIME,
                        event = "session_brain_steer_failed",
                        thread_key = %thread_key,
                        execution_id = %execution_id,
                        %error,
                        "brain steer submission failed"
                    );
                    return SteeringOutcome {
                        status,
                        execution_id: Some(execution_id),
                    };
                }
            }
        }
        SteeringOutcome {
            status: SteeringStatus::Delivered,
            execution_id: Some(execution_id),
        }
    }

    fn spawn_session_execution(
        &self,
        thread_key: ThreadKey,
        execution_id: String,
        input: ExecuteSessionInput,
    ) {
        let runtime = self.clone();
        tokio::spawn(async move {
            if let Err(error) = runtime
                .drive_session_execution(&thread_key, &execution_id, input)
                .await
            {
                warn!(
                    component = COMPONENT_SESSION_RUNTIME,
                    event = "session_execute_dispatch_failed",
                    thread_key = %thread_key,
                    execution_id,
                    %error,
                    "failed to dispatch queued session execution"
                );
            }
        });
    }

    async fn load_persisted_execute_request(
        &self,
        execution_id: &str,
    ) -> Result<ExecuteSessionInput, SessionRuntimeError> {
        let request = self.store.execution_request(execution_id).await?;
        deserialize_persisted_execute_request(execution_id, request)
    }

    async fn record_execution_failure(
        &self,
        thread_key: &ThreadKey,
        execution_id: &str,
        error: &SessionRuntimeError,
    ) {
        if let Some(span) = self.execution_spans.lock().await.remove(execution_id) {
            finish_execution_trace_span(&span, "failed");
        }
        let error_message = error.to_string();
        let execution = match self
            .store
            .fail_execution_if_active_and_stdout_owner(
                execution_id,
                &self.stdout_owner_id,
                &error_message,
            )
            .await
        {
            Ok(Some(execution)) => execution,
            Ok(None) => {
                warn!(
                    component = COMPONENT_SESSION_RUNTIME,
                    event = "session_execution_failure_not_recorded",
                    thread_key = %thread_key,
                    execution_id,
                    original_error = %error_message,
                    "execution was terminal or stdout ownership changed before failure could be recorded"
                );
                return;
            }
            Err(record_error) => {
                warn!(
                    component = COMPONENT_SESSION_RUNTIME,
                    event = "session_execution_failure_record_failed",
                    thread_key = %thread_key,
                    execution_id,
                    original_error = %error_message,
                    error = %record_error,
                    "failed to persist execution failure"
                );
                return;
            }
        };
        let _ = self
            .store
            .append_event(
                thread_key,
                Some(execution_id),
                "session.execution_failed",
                json!({
                    "execution_id": execution_id,
                    "thread_key": thread_key.as_str(),
                    "error": error_message,
                }),
            )
            .await;
        record_finished_execution_metric(
            &self.store,
            thread_key,
            &execution,
            "failed",
            Some(runtime_error_failure_class(error)),
        )
        .await;
        // A dispatch can fail after the sandbox's proxy was bound to this
        // turn's requester (writing input, opening the pipe).
        spawn_turn_requester_release(self.context(), thread_key.clone());
    }

    async fn handle_stdout_claim_failure(
        &self,
        thread_key: &ThreadKey,
        execution_id: &str,
        error: &SessionRuntimeError,
    ) {
        if matches!(error, SessionRuntimeError::ShuttingDown) {
            match self
                .store
                .requeue_execution_if_running_without_stdout_owner(execution_id)
                .await
            {
                Ok(Some(_)) => {
                    info!(
                        component = COMPONENT_SESSION_RUNTIME,
                        event = "session_execution_requeued",
                        thread_key = %thread_key,
                        execution_id,
                        reason = "control_plane_shutdown",
                        "returned undelivered execution to the durable queue"
                    );
                    return;
                }
                Ok(None) => {}
                Err(requeue_error) => {
                    warn!(
                        component = COMPONENT_SESSION_RUNTIME,
                        event = "session_execution_requeue_failed",
                        thread_key = %thread_key,
                        execution_id,
                        error = %requeue_error,
                        "failed to return undelivered execution to the durable queue"
                    );
                }
            }
        }
        self.record_execution_failure(thread_key, execution_id, error)
            .await;
    }

    async fn forward_messages_to_active_execution(
        &self,
        thread_key: &ThreadKey,
        messages: &[SessionMessageInput],
        message_ids: &[String],
    ) -> Option<SteeringOutcome> {
        let input_lines = steering_input_lines(thread_key, messages, message_ids);
        if input_lines.is_empty() {
            return None;
        }

        // A steer that lands after the turn ends starts a new turn, which must
        // run the pinned model too.
        let session = match self.store.get_session(thread_key).await {
            Ok(session) => Some(session),
            Err(error) => {
                warn!(%thread_key, %error, "session lookup failed during steering");
                None
            }
        };
        // `nanocode` turns are owned by the brain: there is no execution row
        // and no sandbox pipe to write the steer to.
        if let Some(session) = session.as_ref()
            && let Some(brain) = self.nanocode_brain(session)
        {
            return Some(
                self.submit_brain_steer(&brain, thread_key, session, input_lines)
                    .await,
            );
        }

        let Some(execution) = (match self.store.active_execution_for_thread(thread_key).await {
            Ok(execution) => execution,
            Err(error) => {
                warn!(%thread_key, %error, "active execution lookup failed during message append");
                return Some(SteeringOutcome {
                    status: SteeringStatus::NotDelivered,
                    execution_id: None,
                });
            }
        }) else {
            info!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "session_messages_append_no_active_execution",
                thread_key = %thread_key,
                message_count = input_lines.len(),
                "no active execution to steer; appended messages were stored only"
            );
            return Some(SteeringOutcome {
                status: SteeringStatus::NoActiveExecution,
                execution_id: None,
            });
        };
        let failed = |status, execution_id: &str| {
            Some(SteeringOutcome {
                status,
                execution_id: Some(execution_id.to_owned()),
            })
        };

        let input_lines = match session
            .as_ref()
            .and_then(|session| self.persona_model(session))
        {
            Some(model) => input_lines_with_persona_model(input_lines, model),
            None => input_lines,
        };

        // Steering joins the active execution's trace so harness spans for the
        // steered turn stay in the same tree.
        let execution_span = self
            .execution_spans
            .lock()
            .await
            .get(&execution.execution_id)
            .cloned();
        let trace = SessionTraceContext::for_execution(
            execution_span.as_ref(),
            execution_traceparent(&execution).map(ToOwned::to_owned),
            Some(&execution.execution_id),
        );
        let input_lines = input_lines_with_session_context(thread_key, &trace, &input_lines);

        let pipe = match self
            .wait_for_active_steering_pipe(thread_key, &execution.execution_id)
            .await
        {
            Ok(pipe) => pipe,
            Err(error) => {
                self.record_steering_failure(thread_key, &execution.execution_id, error)
                    .await;
                return failed(SteeringStatus::NotDelivered, &execution.execution_id);
            }
        };

        if let Err(error) = write_input_lines(
            &pipe,
            &input_lines,
            thread_key,
            &execution.execution_id,
            None,
        )
        .await
        {
            self.record_steering_failure(thread_key, &execution.execution_id, error.to_string())
                .await;
            // Lines are sent one at a time, and a transport error can follow
            // a write that landed, so the harness may already have the steer.
            return failed(SteeringStatus::DeliveryUnknown, &execution.execution_id);
        }

        if let Err(error) = self
            .store
            .append_event(
                thread_key,
                Some(&execution.execution_id),
                "session.steering_delivered",
                json!({
                    "execution_id": execution.execution_id,
                    "thread_key": thread_key.as_str(),
                    "message_ids": message_ids,
                    "input_line_count": input_lines.len(),
                }),
            )
            .await
        {
            warn!(%thread_key, %error, "failed to record steering delivery");
        }
        Some(SteeringOutcome {
            status: SteeringStatus::Delivered,
            execution_id: Some(execution.execution_id),
        })
    }

    pub async fn interrupt_active_execution(
        &self,
        thread_key: &ThreadKey,
        reason: &str,
    ) -> Result<InterruptExecutionOutcome, SessionRuntimeError> {
        let session = self.store.get_session(thread_key).await?;
        if let Some(brain) = self.nanocode_brain(&session) {
            return self.interrupt_brain_turn(&brain, thread_key, reason).await;
        }
        let Some(execution) = self.store.active_execution_for_thread(thread_key).await? else {
            return Ok(InterruptExecutionOutcome {
                interrupted: false,
                execution_id: None,
            });
        };

        let execution_span = self
            .execution_spans
            .lock()
            .await
            .get(&execution.execution_id)
            .cloned();
        let trace = SessionTraceContext::for_execution(
            execution_span.as_ref(),
            execution_traceparent(&execution).map(ToOwned::to_owned),
            Some(&execution.execution_id),
        );
        let input_lines = input_lines_with_session_context(
            thread_key,
            &trace,
            &[interrupt_input_line(thread_key, reason)],
        );

        let pipe = self
            .wait_for_active_steering_pipe(thread_key, &execution.execution_id)
            .await
            .map_err(SessionRuntimeError::BadRequest)?;
        write_input_lines(
            &pipe,
            &input_lines,
            thread_key,
            &execution.execution_id,
            None,
        )
        .await?;

        self.store
            .append_event(
                thread_key,
                Some(&execution.execution_id),
                "session.interrupt_delivered",
                json!({
                    "execution_id": execution.execution_id,
                    "thread_key": thread_key.as_str(),
                    "reason": reason,
                }),
            )
            .await?;

        Ok(InterruptExecutionOutcome {
            interrupted: true,
            execution_id: Some(execution.execution_id),
        })
    }

    async fn wait_for_active_steering_pipe(
        &self,
        thread_key: &ThreadKey,
        execution_id: &str,
    ) -> Result<SessionPipe, String> {
        let deadline = Instant::now() + STEERING_STARTUP_RETRY_TIMEOUT;
        loop {
            let session = self
                .store
                .get_session(thread_key)
                .await
                .map_err(|error| format!("get session: {error}"))?;

            if let Some(sandbox_id) = session.sandbox_id.as_deref() {
                match self.ensure_session_pipe(thread_key, sandbox_id).await {
                    Ok(pipe) => return Ok(pipe),
                    Err(error)
                        if is_transient_steering_startup_error(&error)
                            && Instant::now() < deadline => {}
                    Err(error) => return Err(error.to_string()),
                }
            } else if Instant::now() >= deadline {
                return Err("session has no sandbox assigned".to_owned());
            }

            if !execution_still_active(&self.store, thread_key, execution_id).await {
                return Err("execution is no longer active".to_owned());
            }
            sleep(STEERING_STARTUP_RETRY_INTERVAL).await;
        }
    }

    async fn record_steering_failure(
        &self,
        thread_key: &ThreadKey,
        execution_id: &str,
        error: String,
    ) {
        warn!(%thread_key, %execution_id, %error, "active steering delivery failed");
        let _ = self
            .store
            .append_event(
                thread_key,
                Some(execution_id),
                "session.steering_failed",
                json!({
                    "execution_id": execution_id,
                    "thread_key": thread_key.as_str(),
                    "error": error,
                }),
            )
            .await;
    }

    pub async fn stream_events(
        &self,
        thread_key: &ThreadKey,
        after_event_id: i64,
        execution_id: Option<&str>,
    ) -> Result<
        impl Stream<Item = Result<SessionEvent, SessionRuntimeError>> + use<>,
        SessionRuntimeError,
    > {
        let span = info_span!(
            "centaur.api_rs.session.events.stream",
            component = COMPONENT_SESSION_RUNTIME,
            event = "session_events_stream",
            "centaur.thread_key" = thread_key.as_str(),
            thread_key = %thread_key,
            after_event_id,
            execution_id = execution_id.unwrap_or(""),
        );
        let result = async {
            info!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "session_events_stream_started",
                thread_key = %thread_key,
                after_event_id,
                execution_id = execution_id.unwrap_or(""),
                "opening session event stream"
            );
            let session = self.store.get_session(thread_key).await?;
            // `nanocode` turns are recorded by the brain, so this reads the
            // brain's stream instead of `session_events`.
            if let Some(brain) = self.nanocode_brain(&session) {
                let events = brain
                    .events(thread_key, after_event_id, execution_id)
                    .await?
                    .map(|event| event.map_err(SessionRuntimeError::from))
                    .boxed();
                return Ok(events);
            }
            if let Some(sandbox_id) = session.sandbox_id.as_deref() {
                self.ensure_session_pipe_if_live(thread_key, sandbox_id)
                    .await?;
            }

            let listener = self.store.listen_session_events().await?;

            Ok(session_event_stream(
                self.store.clone(),
                thread_key.clone(),
                after_event_id,
                execution_id.map(ToOwned::to_owned),
                listener,
                span.clone(),
            )
            .boxed())
        }
        .instrument(span.clone())
        .await;

        if let Err(error) = &result {
            error!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "session_events_stream_failed",
                thread_key = %thread_key,
                after_event_id,
                %error,
                "failed to open session event stream"
            );
        }
        result
    }

    /// Open the brain's raw event body for a `nanocode` session so the HTTP
    /// events route can proxy it byte for byte. `None` means the session is not
    /// a brain session and its events come from `session_events`.
    pub async fn stream_brain_events_bytes(
        &self,
        thread_key: &ThreadKey,
        after_event_id: i64,
        execution_id: Option<&str>,
    ) -> Result<Option<BrainByteStream>, SessionRuntimeError> {
        let session = self.store.get_session(thread_key).await?;
        let Some(brain) = self.nanocode_brain(&session) else {
            return Ok(None);
        };
        let bytes = brain
            .events_bytes(thread_key, after_event_id, execution_id)
            .await?;
        Ok(Some(bytes))
    }

    async fn ensure_session_sandbox(
        &self,
        request: EnsureSessionSandboxRequest<'_>,
    ) -> Result<String, SessionRuntimeError> {
        let EnsureSessionSandboxRequest {
            thread_key,
            harness_type,
            persona_id,
            existing_sandbox_id,
            existing_sandbox_capabilities,
            iron_control_principal,
            requester_principal,
            proxy_labels,
            desired_capabilities,
            execution_id,
        } = request;
        let span = info_span!(
            "centaur.api_rs.sandbox.ensure",
            component = COMPONENT_SESSION_RUNTIME,
            event = "sandbox_ensure",
            "centaur.thread_key" = thread_key.as_str(),
            "centaur.execution_id" = execution_id,
            "centaur.sandbox_id" = tracing::field::Empty,
            thread_key = %thread_key,
            execution_id,
            sandbox_id = tracing::field::Empty,
            existing_sandbox_id = existing_sandbox_id.unwrap_or(""),
            iron_control_principal_present = iron_control_principal.is_some(),
            persona_id = persona_id.unwrap_or(""),
            sandbox_repo_cache_access = desired_capabilities.repo_cache.as_str(),
            sandbox_repo_cache_enabled = desired_capabilities.repo_cache_enabled(),
            sandbox_observability_enabled = desired_capabilities.observability_enabled,
        );
        let ensure_started = Instant::now();
        let result = async {
            // Last line of defense: never build a sandbox spec for a harness
            // whose runtime is not configured (e.g. a replayed execution whose
            // brain disappeared).
            self.admit_harness(harness_type)?;
            let persona_context = self.resolve_stored_persona(persona_id, desired_capabilities)?;
            if let Some(sandbox_id) = existing_sandbox_id {
                let id = SandboxId::new(sandbox_id);
                if !sandbox_capabilities_match(existing_sandbox_capabilities, desired_capabilities)
                {
                    self.sandbox_pipes.remove(sandbox_id);
                    match self.sandbox_runtime.manager.stop(&id).await {
                        Ok(()) | Err(SandboxError::NotFound(_)) => {}
                        Err(error) => return Err(SessionRuntimeError::Sandbox(error)),
                    }
                    self.store.update_sandbox_id(thread_key, None).await?;
                    self.store
                        .append_event(
                            thread_key,
                            Some(execution_id),
                            "session.sandbox_capabilities_replaced",
                            json!({
                                "execution_id": execution_id,
                                "thread_key": thread_key.as_str(),
                                "sandbox_id": sandbox_id,
                                "previous_capabilities": existing_sandbox_capabilities,
                                "desired_capabilities": desired_capabilities,
                            }),
                        )
                        .await?;
                    info!(
                        component = COMPONENT_SESSION_RUNTIME,
                        event = "sandbox_ensure_capabilities_replaced",
                        thread_key = %thread_key,
                        execution_id,
                        sandbox_id,
                        sandbox_repo_cache_access = desired_capabilities.repo_cache.as_str(),
                        sandbox_repo_cache_enabled = desired_capabilities.repo_cache_enabled(),
                        sandbox_observability_enabled = desired_capabilities.observability_enabled,
                        "replacing existing sandbox whose capabilities do not match"
                    );
                } else {
                // Held from the status check through resume and rebind: resume
                // recreates the proxy from the requester annotation, so a
                // turn-end unbind must not interleave with either step.
                let _binding = match iron_control_principal {
                    Some(_) => lock_proxy_binding_for_unbind(&self.store, thread_key).await?,
                    None => None,
                };
                match self.sandbox_runtime.manager.status(&id).await {
                    Ok(status) => match existing_sandbox_action(&status) {
                        ExistingSandboxAction::Reuse => {
                            if let Some(principal_id) = iron_control_principal {
                                self.sandbox_runtime
                                    .manager
                                    .ensure_iron_control_proxy_resources(
                                        &id,
                                        principal_id,
                                        requester_principal,
                                        proxy_labels,
                                    )
                                    .await?;
                            }
                            span.record("centaur.sandbox_id", sandbox_id);
                            span.record("sandbox_id", sandbox_id);
                            let ready_duration = ensure_started.elapsed();
                            self.record_sandbox_ready(SandboxReadyObservation {
                                thread_key,
                                execution_id,
                                sandbox_id,
                                harness_type,
                                source: "reused",
                                ready_duration,
                                startup_duration: None,
                            })
                            .await;
                            info!(
                                component = COMPONENT_SESSION_RUNTIME,
                                event = "sandbox_ensure_reused",
                                thread_key = %thread_key,
                                execution_id,
                                sandbox_id,
                                harness_type = %harness_type,
                                sandbox_ready_source = "reused",
                                sandbox_ready_duration_ms = duration_millis_u64(ready_duration),
                                "reusing existing session sandbox"
                            );
                            return Ok(sandbox_id.to_owned());
                        }
                        ExistingSandboxAction::ResumeOrReplace => {
                            self.sandbox_pipes.remove(sandbox_id);
                            let resume_id = id.clone();
                            match self
                                .run_with_running_capacity(
                                    thread_key,
                                    execution_id,
                                    "resume",
                                    || async {
                                        self.sandbox_runtime
                                            .manager
                                            .resume(&resume_id)
                                            .await
                                            .map_err(SessionRuntimeError::Sandbox)
                                    },
                                )
                                .await
                            {
                                Ok(()) => {
                                    if let Some(principal_id) = iron_control_principal {
                                        self.sandbox_runtime
                                            .manager
                                            .ensure_iron_control_proxy_resources(
                                                &id,
                                                principal_id,
                                                requester_principal,
                                                proxy_labels,
                                            )
                                            .await?;
                                    }
                                    span.record("centaur.sandbox_id", sandbox_id);
                                    span.record("sandbox_id", sandbox_id);
                                    let ready_duration = ensure_started.elapsed();
                                    self.store
                                        .append_event(
                                            thread_key,
                                            Some(execution_id),
                                            "session.sandbox_resumed",
                                            json!({
                                                "execution_id": execution_id,
                                                "thread_key": thread_key.as_str(),
                                                "sandbox_id": sandbox_id,
                                            }),
                                        )
                                        .await?;
                                    self.record_sandbox_ready(SandboxReadyObservation {
                                        thread_key,
                                        execution_id,
                                        sandbox_id,
                                        harness_type,
                                        source: "resumed",
                                        ready_duration,
                                        startup_duration: None,
                                    })
                                    .await;
                                    info!(
                                        component = COMPONENT_SESSION_RUNTIME,
                                        event = "sandbox_ensure_resumed",
                                        thread_key = %thread_key,
                                        execution_id,
                                        sandbox_id,
                                        harness_type = %harness_type,
                                        sandbox_ready_source = "resumed",
                                        sandbox_ready_duration_ms = duration_millis_u64(ready_duration),
                                        "resumed existing session sandbox"
                                    );
                                    return Ok(sandbox_id.to_owned());
                                }
                                Err(SessionRuntimeError::Sandbox(error)) => {
                                    warn!(
                                        component = COMPONENT_SESSION_RUNTIME,
                                        event = "sandbox_ensure_resume_failed",
                                        %thread_key,
                                        %execution_id,
                                        %sandbox_id,
                                        %error,
                                        "replacing sandbox after resume failed"
                                    );
                                    self.store
                                        .append_event(
                                            thread_key,
                                            Some(execution_id),
                                            "session.sandbox_resume_failed",
                                            json!({
                                                "execution_id": execution_id,
                                                "thread_key": thread_key.as_str(),
                                                "sandbox_id": sandbox_id,
                                                "error": error.to_string(),
                                            }),
                                        )
                                        .await?;
                                }
                                Err(error) => return Err(error),
                            }
                        }
                        ExistingSandboxAction::Replace => {
                            info!(
                                component = COMPONENT_SESSION_RUNTIME,
                                event = "sandbox_ensure_replacing",
                                thread_key = %thread_key,
                                execution_id,
                                sandbox_id,
                                status = ?status,
                                "existing sandbox is not reusable"
                            );
                        }
                    },
                    Err(SandboxError::NotFound(_)) => {
                        info!(
                            component = COMPONENT_SESSION_RUNTIME,
                            event = "sandbox_ensure_missing",
                            thread_key = %thread_key,
                            execution_id,
                            sandbox_id,
                            "existing sandbox is missing"
                        );
                    }
                    Err(error) => return Err(SessionRuntimeError::Sandbox(error)),
                }
                }
            }

            // Warm sandboxes are pre-booted per harness, repo-cache access,
            // and persona; any other session needs a cold sandbox.
            let warm_pool = self
                .warm_pools
                .as_ref()
                .filter(|pools| !pools.keys.is_empty())
                .and_then(|pools| {
                    let persona = persona_context
                        .as_ref()
                        .map(|persona| persona.persona_id.as_str());
                    let workload_key = pools.workload_key(
                        harness_type,
                        &desired_capabilities.repo_cache,
                        persona,
                    );
                    if workload_key.is_none() {
                        // Persona sessions without a pool for their persona
                        // keep their own result so the gap is visible.
                        record_sandbox_warm_pool_claim(if persona.is_some() {
                            "persona_specific"
                        } else {
                            "no_matching_pool"
                        });
                    }
                    Some((&pools.manager, workload_key?))
                });
            if let Some((warm_pool, workload_key)) = warm_pool {
                match warm_pool
                    .claim(
                        workload_key,
                        WarmClaim {
                            thread_key: thread_key.as_str(),
                            iron_control_principal,
                            requester_principal_id: requester_principal,
                            proxy_labels,
                            observability_enabled: desired_capabilities.observability_enabled,
                        },
                    )
                    .await
                {
                    Ok(Some(sandbox_id)) => {
                        record_sandbox_warm_pool_claim("hit");
                        span.record("centaur.sandbox_id", sandbox_id.as_str());
                        span.record("sandbox_id", sandbox_id.as_str());
                        let ready_duration = ensure_started.elapsed();
                        self.store
                            .update_sandbox_assignment(
                                thread_key,
                                sandbox_id.as_str(),
                                desired_capabilities,
                            )
                            .await?;
                        self.store
                            .append_event(
                                thread_key,
                                None,
                                "session.warm_sandbox_claimed",
                                json!({
                                    "sandbox_id": sandbox_id.as_str(),
                                    "workload_key": workload_key,
                                    "iron_control_principal": iron_control_principal,
                                    "requester_principal": requester_principal,
                                    "sandbox_capabilities": desired_capabilities,
                                }),
                            )
                            .await?;
                        self.record_sandbox_ready(SandboxReadyObservation {
                            thread_key,
                            execution_id,
                            sandbox_id: sandbox_id.as_str(),
                            harness_type,
                            source: "warm_pool",
                            ready_duration,
                            startup_duration: None,
                        })
                        .await;
                        info!(
                            component = COMPONENT_SESSION_RUNTIME,
                            event = "sandbox_ensure_warm_claimed",
                            thread_key = %thread_key,
                            execution_id,
                            sandbox_id = %sandbox_id,
                            harness_type = %harness_type,
                            sandbox_ready_source = "warm_pool",
                            sandbox_ready_duration_ms = duration_millis_u64(ready_duration),
                            workload_key,
                            "claimed warm session sandbox"
                        );
                        return Ok(sandbox_id);
                    }
                    Ok(None) => record_sandbox_warm_pool_claim("miss"),
                    // The failed warm sandbox is marked failed and left to
                    // cleanup; the session still gets a cold sandbox.
                    Err(error) => {
                        record_sandbox_warm_pool_claim("error");
                        warn!(
                            component = COMPONENT_SESSION_RUNTIME,
                            event = "sandbox_ensure_warm_claim_failed",
                            thread_key = %thread_key,
                            execution_id,
                            workload_key,
                            %error,
                            "warm sandbox claim failed; creating a cold sandbox"
                        );
                    }
                }
            }

            let mut spec = (self.sandbox_runtime.spec_factory)(
                thread_key,
                execution_id,
                harness_type,
                persona_context.as_ref(),
            );
            if let Some(principal) = iron_control_principal {
                spec.iron_control_principal = Some(principal.to_owned());
                spec.iron_control_requester_principal = requester_principal.map(ToOwned::to_owned);
                spec.iron_control_proxy_labels = proxy_labels.clone();
            }
            apply_sandbox_capabilities(&mut spec, desired_capabilities);
            let create_started = Instant::now();
            let handle = self
                .run_with_running_capacity(thread_key, execution_id, "cold_create", || async {
                    self.sandbox_runtime
                        .manager
                        .create_running(spec)
                        .await
                        .map_err(SessionRuntimeError::Sandbox)
                })
                .await?;
            let startup_duration = create_started.elapsed();
            let ready_duration = ensure_started.elapsed();
            span.record("centaur.sandbox_id", handle.id.as_str());
            span.record("sandbox_id", handle.id.as_str());
            self.store
                .update_sandbox_assignment(thread_key, handle.id.as_str(), desired_capabilities)
                .await?;
            self.record_sandbox_ready(SandboxReadyObservation {
                thread_key,
                execution_id,
                sandbox_id: handle.id.as_str(),
                harness_type,
                source: "cold_create",
                ready_duration,
                startup_duration: Some(startup_duration),
            })
            .await;
            info!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "sandbox_ensure_created",
                thread_key = %thread_key,
                execution_id,
                sandbox_id = %handle.id.as_str(),
                harness_type = %harness_type,
                sandbox_ready_source = "cold_create",
                sandbox_ready_duration_ms = duration_millis_u64(ready_duration),
                sandbox_startup_duration_ms = duration_millis_u64(startup_duration),
                sandbox_startup_duration_seconds = startup_duration.as_secs_f64(),
                "created new session sandbox"
            );
            Ok(handle.id.into_string())
        }
        .instrument(span.clone())
        .await;

        if let Err(error) = &result {
            error!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "sandbox_ensure_failed",
                thread_key = %thread_key,
                execution_id,
                %error,
                "failed to ensure session sandbox"
            );
        }
        result
    }

    /// Under [`LinkedRequesterPolicy::Required`], refuse an unlinked requester
    /// before the turn is queued, so the caller gets the refusal on its request
    /// instead of a queued execution that fails later. Any other lookup outcome
    /// admits the turn; dispatch resolves the requester again, which also
    /// catches an account unlinked in between. A retry whose idempotency key
    /// already created an execution skips the check and gets that execution
    /// back, as any retry does. The key is checked again before refusing, in
    /// case a concurrent request with it was accepted during the lookup.
    async fn refuse_unlinked_requester(
        &self,
        thread_key: &ThreadKey,
        idempotency_key: Option<&str>,
        metadata: Option<&Value>,
    ) -> Result<(), SessionRuntimeError> {
        if self.linked_requester_policy != LinkedRequesterPolicy::Required {
            return Ok(());
        }
        if self
            .idempotency_key_was_accepted(thread_key, idempotency_key)
            .await?
        {
            return Ok(());
        }
        match self
            .iron_control
            .register_requester(
                thread_key.as_str(),
                metadata,
                self.session_principal_admission.create_if_missing(),
            )
            .await
        {
            Err(IronControlError::RequesterNotLinked { provider, subject }) => {
                if self
                    .idempotency_key_was_accepted(thread_key, idempotency_key)
                    .await?
                {
                    return Ok(());
                }
                info!(
                    component = COMPONENT_SESSION_RUNTIME,
                    event = "session_requester_not_linked",
                    thread_key = %thread_key,
                    provider,
                    refused = true,
                    "requester has not linked their account; refusing the turn"
                );
                Err(SessionRuntimeError::IronControl(
                    IronControlError::RequesterNotLinked { provider, subject },
                ))
            }
            Ok(_) | Err(_) => Ok(()),
        }
    }

    async fn idempotency_key_was_accepted(
        &self,
        thread_key: &ThreadKey,
        idempotency_key: Option<&str>,
    ) -> Result<bool, SessionRuntimeError> {
        let Some(idempotency_key) = idempotency_key else {
            return Ok(false);
        };
        Ok(self
            .store
            .execution_for_idempotency_key(thread_key, idempotency_key)
            .await?
            .is_some())
    }

    /// The `# Requester Context` note for a turn whose bound requester is a
    /// linked account, so the agent credits that person in PR bodies the way
    /// Slack turns credit their requester. `None` for any other requester, and
    /// when the lookup fails: missing credit must never fail the turn.
    async fn linked_requester_context(
        &self,
        thread_key: &ThreadKey,
        metadata: Option<&Value>,
    ) -> Option<String> {
        match self
            .iron_control
            .linked_requester_attribution(thread_key.as_str(), metadata)
            .await
        {
            Ok(attribution) => attribution.map(|attribution| linked_requester_note(&attribution)),
            Err(error) => {
                warn!(
                    component = COMPONENT_SESSION_RUNTIME,
                    event = "session_requester_attribution_failed",
                    thread_key = %thread_key,
                    %error,
                    "failed to look up the linked requester's attribution"
                );
                None
            }
        }
    }

    /// Resolve and upsert the principal of the human requesting this turn from
    /// the execute metadata. `None` for DM and non-Slack threads (the
    /// registrar decides) and on registrar failure: a broken requester lookup
    /// must degrade to today's requester-less turn, never fail the execution.
    /// A named requester who has not linked their account records
    /// `session.requester_unresolved` so the ingress and operators can see why
    /// the turn lacked that person's credentials. Under
    /// [`LinkedRequesterPolicy::Optional`] the turn then runs without a
    /// requester; under [`LinkedRequesterPolicy::Required`] it is refused.
    /// `execution_id` is `Some` only for the turn's dispatch lookup; the Code
    /// Mode token's second lookup passes `None`, so it neither records the
    /// event twice nor refuses (admission already did).
    async fn resolve_requester_principal(
        &self,
        thread_key: &ThreadKey,
        execution_id: Option<&str>,
        metadata: Option<&Value>,
    ) -> Result<Option<String>, SessionRuntimeError> {
        match self
            .iron_control
            .register_requester(
                thread_key.as_str(),
                metadata,
                self.session_principal_admission.create_if_missing(),
            )
            .await
        {
            Ok(principal) => Ok(principal.map(|principal| principal.id)),
            Err(IronControlError::RequesterNotLinked { provider, subject }) => {
                let refused = execution_id.is_some()
                    && self.linked_requester_policy == LinkedRequesterPolicy::Required;
                info!(
                    component = COMPONENT_SESSION_RUNTIME,
                    event = "session_requester_not_linked",
                    thread_key = %thread_key,
                    execution_id,
                    provider,
                    refused,
                    "requester has not linked their account"
                );
                if let Some(execution_id) = execution_id
                    && let Err(error) = self
                        .store
                        .append_event(
                            thread_key,
                            Some(execution_id),
                            "session.requester_unresolved",
                            json!({
                                "execution_id": execution_id,
                                "reason": "not_linked",
                                "provider": provider,
                                "subject": subject,
                                "refused": refused,
                            }),
                        )
                        .await
                {
                    warn!(
                        component = COMPONENT_SESSION_RUNTIME,
                        event = "session_requester_unresolved_event_failed",
                        thread_key = %thread_key,
                        execution_id,
                        %error,
                        "failed to record the unresolved requester"
                    );
                }
                if refused {
                    return Err(SessionRuntimeError::IronControl(
                        IronControlError::RequesterNotLinked { provider, subject },
                    ));
                }
                Ok(None)
            }
            Err(error) => {
                warn!(
                    component = COMPONENT_SESSION_RUNTIME,
                    event = "session_requester_registration_failed",
                    thread_key = %thread_key,
                    %error,
                    "failed to register requester principal; proceeding without a requester"
                );
                Ok(None)
            }
        }
    }

    async fn resolve_sandbox_capabilities(
        &self,
        iron_control_principal: Option<&str>,
    ) -> Result<SessionSandboxCapabilities, SessionRuntimeError> {
        let Some(principal_id) = iron_control_principal else {
            return Ok(SessionSandboxCapabilities::default_enabled());
        };
        let principal = self.iron_control.get_principal(principal_id).await?;
        Ok(sandbox_capabilities_from_principal(&principal))
    }

    async fn record_sandbox_ready(&self, observation: SandboxReadyObservation<'_>) {
        let SandboxReadyObservation {
            thread_key,
            execution_id,
            sandbox_id,
            harness_type,
            source,
            ready_duration,
            startup_duration,
        } = observation;
        let ready_duration_ms = duration_millis_u64(ready_duration);
        let startup_duration_ms = startup_duration.map(duration_millis_u64).unwrap_or(0);
        let sandbox_started_for_request = startup_duration.is_some();

        if let Err(error) = self
            .store
            .touch_sandbox_activity(thread_key, sandbox_id)
            .await
        {
            warn!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "session_sandbox_activity_touch_failed",
                thread_key = %thread_key,
                execution_id,
                sandbox_id,
                %error,
                "failed to touch sandbox activity after sandbox ready"
            );
        }

        if let Err(error) = self
            .store
            .append_event(
                thread_key,
                Some(execution_id),
                "session.sandbox_ready",
                json!({
                    "execution_id": execution_id,
                    "thread_key": thread_key.as_str(),
                    "sandbox_id": sandbox_id,
                    "harness_type": harness_type.to_string(),
                    "sandbox_ready_source": source,
                    "sandbox_ready_duration_ms": ready_duration_ms,
                    "sandbox_startup_duration_ms": startup_duration_ms,
                    "sandbox_started_for_request": sandbox_started_for_request,
                }),
            )
            .await
        {
            warn!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "sandbox_ready_event_append_failed",
                thread_key = %thread_key,
                execution_id,
                sandbox_id,
                %error,
                "failed to append sandbox ready event"
            );
        }

        info!(
            component = COMPONENT_SESSION_RUNTIME,
            event = "sandbox_ready",
            thread_key = %thread_key,
            execution_id,
            sandbox_id,
            harness_type = %harness_type,
            sandbox_ready_source = source,
            sandbox_ready_duration_ms = ready_duration_ms,
            sandbox_startup_duration_ms = startup_duration_ms,
            sandbox_started_for_request,
            "session sandbox ready"
        );
    }

    async fn ensure_session_pipe_if_live(
        &self,
        thread_key: &ThreadKey,
        sandbox_id: &str,
    ) -> Result<(), SessionRuntimeError> {
        let id = SandboxId::new(sandbox_id);
        match self.sandbox_runtime.manager.status(&id).await {
            Ok(status) if should_attach_session_pipe(&status) => {
                if let Err(error) = self.ensure_session_pipe(thread_key, sandbox_id).await
                    && !is_event_stream_attach_race(&error)
                {
                    return Err(error);
                }
            }
            Ok(_) => {}
            Err(SandboxError::NotFound(_)) => {}
            Err(error) => return Err(SessionRuntimeError::Sandbox(error)),
        }
        Ok(())
    }

    async fn ensure_session_pipe(
        &self,
        thread_key: &ThreadKey,
        sandbox_id: &str,
    ) -> Result<SessionPipe, SessionRuntimeError> {
        let span = info_span!(
            "centaur.api_rs.session.pipe.ensure",
            component = COMPONENT_SESSION_RUNTIME,
            event = "session_pipe_ensure",
            "centaur.thread_key" = thread_key.as_str(),
            "centaur.sandbox_id" = sandbox_id,
            thread_key = %thread_key,
            sandbox_id,
        );
        let result = async {
            if let Some(pipe) = self
                .sandbox_pipes
                .get(sandbox_id)
                .map(|entry| entry.clone())
            {
                info!(
                    component = COMPONENT_SESSION_RUNTIME,
                    event = "session_pipe_reused",
                    thread_key = %thread_key,
                    sandbox_id,
                    "reusing session pipe"
                );
                return Ok(pipe);
            }

            let open_lock = {
                let entry = self
                    .sandbox_pipe_open_locks
                    .entry(sandbox_id.to_owned())
                    .or_insert_with(|| Arc::new(Mutex::new(())));
                entry.clone()
            };
            let _open_guard = open_lock.lock().await;

            if let Some(pipe) = self
                .sandbox_pipes
                .get(sandbox_id)
                .map(|entry| entry.clone())
            {
                info!(
                    component = COMPONENT_SESSION_RUNTIME,
                    event = "session_pipe_reused",
                    thread_key = %thread_key,
                    sandbox_id,
                    "reusing session pipe"
                );
                return Ok(pipe);
            }

            let io = self
                .sandbox_runtime
                .manager
                .open_io(&SandboxId::new(sandbox_id))
                .await?
                .into_parts();
            let pipe = session_pipe_from_parts(io.stdin, io.instance_id);

            self.sandbox_pipes
                .insert(sandbox_id.to_owned(), pipe.clone());
            drop(_open_guard);
            let ctx = self.context();
            let thread_key = thread_key.clone();
            let pump_thread_key = thread_key.clone();
            let pump_key = sandbox_id.to_owned();
            let pump_pipe = pipe.clone();
            let stdout = io.stdout;
            let stderr = io.stderr;
            let guard = io.guard;
            let stderr_key = pump_key.clone();

            spawn_stdout_pump_loop(StdoutPumpLoop {
                ctx,
                open_lock,
                thread_key: pump_thread_key,
                sandbox_id: pump_key,
                pipe: pump_pipe,
                stdout,
                guard,
            });

            spawn_stderr_drain(stderr_key, stderr);

            info!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "session_pipe_opened",
                thread_key = %thread_key,
                sandbox_id,
                "session pipe opened"
            );
            Ok(pipe)
        }
        .instrument(span.clone())
        .await;

        if let Err(error) = &result {
            error!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "session_pipe_ensure_failed",
                thread_key = %thread_key,
                sandbox_id,
                %error,
                "failed to ensure session pipe"
            );
        }
        result
    }

    /// Reconciles executions left `queued`/`running` by a previous control
    /// plane process. Execution rows never time out on their own: the only
    /// writer of a terminal status is the process that was watching the
    /// sandbox, so a kill mid-turn leaves the row active forever, wedging the
    /// thread (the one-active-execution index blocks new executes) and any
    /// event-stream consumer waiting for a terminal event.
    ///
    /// Adoption order of preference:
    /// 1. The sandbox already finished the turn while nobody was attached:
    ///    recover the terminal outcome from the backend's recorded output.
    /// 2. The sandbox is still running the turn: re-attach the stdout pump
    ///    and re-arm the remaining max-duration deadline.
    /// 3. The sandbox is gone: record the failure honestly.
    pub async fn adopt_orphaned_executions(&self) {
        self.run_orphan_adoption_scan(&mut OrphanAdoptionState::default(), None)
            .await;
    }

    /// Re-run the orphan adoption scan every `interval` for the lifetime of
    /// the process (the first scan runs immediately). A startup-only scan
    /// misses executions orphaned after it ran — most commonly the previous
    /// pod of a rolling deploy reaching its termination grace period
    /// mid-turn after the new pod already scanned — and those stay wedged
    /// until the next deploy.
    pub fn spawn_orphan_adoption(&self, interval: Duration) {
        let runtime = self.clone();
        tokio::spawn(async move {
            let mut state = OrphanAdoptionState::default();
            let mut ticker = interval_at(Instant::now(), interval);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                runtime
                    .run_orphan_adoption_scan(&mut state, Some(PRE_SANDBOX_ORPHAN_GRACE))
                    .await;
            }
        });
    }

    /// One pass over all active executions. Queued requests with persisted
    /// input can be claimed and replayed immediately. `pre_sandbox_grace`
    /// protects running rows awaiting sandbox assignment and legacy queued
    /// rows that predate durable requests; `None` is only correct when no
    /// re-scan will follow.
    async fn run_orphan_adoption_scan(
        &self,
        state: &mut OrphanAdoptionState,
        pre_sandbox_grace: Option<Duration>,
    ) {
        let executions = match self.store.list_active_executions_with_ownership().await {
            Ok(executions) => executions,
            Err(error) => {
                warn!(
                    component = COMPONENT_SESSION_RUNTIME,
                    event = "execution_adoption_scan_failed",
                    %error,
                    "failed to list orphaned executions"
                );
                return;
            }
        };
        if executions.is_empty() {
            state.deferred.clear();
            return;
        }
        let mut adopted = 0_usize;
        let mut failed = 0_usize;
        let mut skipped = 0_usize;
        let mut own = 0_usize;
        let mut deferred = HashSet::new();
        for candidate in executions {
            let execution_id = candidate.execution.execution_id.clone();
            // Advisory fast path: a live lease means the execution has an
            // active pump somewhere. Skip our own executions silently and
            // defer peers' without touching the session row or the sandbox
            // backend — the conditional claim below stays the sole authority
            // on ownership.
            if candidate.stdout_owner_lease_active {
                if candidate.stdout_owner_id.as_deref() == Some(self.stdout_owner_id.as_str()) {
                    own += 1;
                    continue;
                }
                if !state.deferred.contains(&execution_id) {
                    self.record_adoption_deferral(&candidate.execution).await;
                }
                deferred.insert(execution_id);
                continue;
            }
            let record_deferral = !state.deferred.contains(&execution_id);
            match self
                .adopt_orphaned_execution(&candidate.execution, record_deferral, pre_sandbox_grace)
                .await
            {
                Ok(OrphanAdoption::Adopted) => adopted += 1,
                Ok(OrphanAdoption::Failed) => failed += 1,
                Ok(OrphanAdoption::Skipped) => skipped += 1,
                Ok(OrphanAdoption::Deferred) => {
                    deferred.insert(execution_id);
                }
                Err(error) => {
                    warn!(
                        component = COMPONENT_SESSION_RUNTIME,
                        event = "execution_adoption_failed",
                        thread_key = %candidate.execution.thread_key,
                        execution_id = %candidate.execution.execution_id,
                        %error,
                        "failed to adopt orphaned execution; will retry on the next scan"
                    );
                    // Keep the dedup entry across transient errors so a
                    // recovered deferral is not re-recorded.
                    if state.deferred.contains(&execution_id) {
                        deferred.insert(execution_id);
                    }
                }
            }
        }
        state.deferred = deferred;
        if adopted > 0 || failed > 0 {
            info!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "execution_adoption_scan",
                adopted,
                failed,
                deferred = state.deferred.len(),
                skipped,
                own,
                "adopted executions orphaned by a previous control plane process"
            );
        } else {
            debug!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "execution_adoption_scan",
                adopted,
                failed,
                deferred = state.deferred.len(),
                skipped,
                own,
                "orphan adoption scan found nothing adoptable"
            );
        }
    }

    async fn record_adoption_deferral(&self, execution: &SessionExecution) {
        info!(
            component = COMPONENT_SESSION_RUNTIME,
            event = "execution_adoption_deferred",
            thread_key = %execution.thread_key,
            execution_id = %execution.execution_id,
            "active stdout owner lease still exists; deferring adoption"
        );
        let _ = self
            .store
            .append_event(
                &execution.thread_key,
                Some(&execution.execution_id),
                "session.execution_adoption_deferred",
                json!({ "reason": "stdout_owner_lease_active" }),
            )
            .await;
    }

    async fn adopt_orphaned_execution(
        &self,
        execution: &SessionExecution,
        record_deferral: bool,
        pre_sandbox_grace: Option<Duration>,
    ) -> Result<OrphanAdoption, SessionRuntimeError> {
        let thread_key = &execution.thread_key;
        let execution_id = execution.execution_id.as_str();
        if execution.status == ExecutionStatus::Queued {
            // A queued request from the removed MCP v1 tool host carries a
            // tool-host protocol line that no harness understands.
            if is_legacy_mcp_tool_host_execution(execution) {
                self.fail_orphaned_execution(
                    thread_key,
                    execution_id,
                    "",
                    "MCP v1 tool host calls are no longer supported",
                )
                .await;
                return Ok(OrphanAdoption::Failed);
            }
            // mark_execution_running is an atomic claim, so a periodic scan
            // can safely race the accepting process without double delivery.
            let request = match self.store.execution_request(execution_id).await {
                Ok(request) => request,
                Err(error) => {
                    self.fail_orphaned_execution(
                        thread_key,
                        execution_id,
                        "",
                        &format!("queued request could not be recovered: {error}"),
                    )
                    .await;
                    return Ok(OrphanAdoption::Failed);
                }
            };
            let request_is_empty = request.as_object().is_some_and(serde_json::Map::is_empty);
            if request_is_empty {
                let age = SystemTime::now()
                    .duration_since(SystemTime::from(execution.created_at))
                    .unwrap_or_default();
                if pre_sandbox_grace.is_some_and(|grace| age < grace) {
                    debug!(
                        component = COMPONENT_SESSION_RUNTIME,
                        event = "execution_adoption_skipped",
                        thread_key = %thread_key,
                        execution_id,
                        age_ms = duration_millis_u64(age),
                        "skipping young queued execution without a persisted request"
                    );
                    return Ok(OrphanAdoption::Skipped);
                }
            }
            let input = match deserialize_persisted_execute_request(execution_id, request) {
                Ok(input) => input,
                Err(error) => {
                    self.fail_orphaned_execution(
                        thread_key,
                        execution_id,
                        "",
                        &format!("queued request could not be recovered: {error}"),
                    )
                    .await;
                    return Ok(OrphanAdoption::Failed);
                }
            };
            info!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "execution_adopted",
                thread_key = %thread_key,
                execution_id,
                mode = "queued_request",
                "scheduling queued execution from its persisted request"
            );
            let _ = self
                .store
                .append_event(
                    thread_key,
                    Some(execution_id),
                    "session.execution_adopted",
                    json!({ "mode": "queued_request" }),
                )
                .await;
            self.spawn_session_execution(thread_key.clone(), execution.execution_id.clone(), input);
            return Ok(OrphanAdoption::Adopted);
        }
        let session = self.store.get_session(thread_key).await?;
        let Some(sandbox_id) = session.sandbox_id.as_deref() else {
            let running_since = execution.started_at.unwrap_or(execution.created_at);
            let running_age = SystemTime::now()
                .duration_since(SystemTime::from(running_since))
                .unwrap_or_default();
            if pre_sandbox_grace.is_some_and(|grace| running_age < grace) {
                debug!(
                    component = COMPONENT_SESSION_RUNTIME,
                    event = "execution_adoption_skipped",
                    thread_key = %thread_key,
                    execution_id,
                    age_ms = duration_millis_u64(running_age),
                    "skipping young running execution awaiting sandbox assignment"
                );
                return Ok(OrphanAdoption::Skipped);
            }
            self.fail_orphaned_execution(
                thread_key,
                execution_id,
                "",
                "orphaned with no sandbox assigned",
            )
            .await;
            return Ok(OrphanAdoption::Failed);
        };
        let id = SandboxId::new(sandbox_id);
        // Observe rather than just status: a sandbox the kubelet killed carries
        // its cause on the pod, and that pod is often collected before anyone
        // reads it, so the reason has to be captured at the moment we give up.
        let observed = match self.sandbox_runtime.manager.observe(&id).await {
            Ok(observed) => Some(observed),
            Err(SandboxError::NotFound(_)) => None,
            // Transient status failures must not fail a possibly live
            // execution; surface the error and retry on the next startup.
            Err(error) => return Err(SessionRuntimeError::Sandbox(error)),
        };
        let status = observed
            .as_ref()
            .map_or(SandboxStatus::Gone, |observed| observed.status.clone());
        if !status.can_open_io() {
            self.fail_orphaned_execution(
                thread_key,
                execution_id,
                sandbox_id,
                &sandbox_dead_detail(
                    &status,
                    observed
                        .as_ref()
                        .and_then(|observed| observed.reason.as_deref()),
                ),
            )
            .await;
            return Ok(OrphanAdoption::Failed);
        }
        if !self.claim_expired_stdout_owner(execution_id).await? {
            // Deferrals repeat on every periodic scan while another control
            // plane pumps the execution; only the first observation is worth
            // an info log and a durable event.
            if record_deferral {
                self.record_adoption_deferral(execution).await;
            } else {
                debug!(
                    component = COMPONENT_SESSION_RUNTIME,
                    event = "execution_adoption_deferred",
                    thread_key = %thread_key,
                    execution_id,
                    sandbox_id,
                    "active stdout owner lease still exists; deferring adoption"
                );
            }
            return Ok(OrphanAdoption::Deferred);
        }

        let recovery_span = info_span!(
            parent: None,
            "centaur.api_rs.session.execution.recovered",
            component = COMPONENT_SESSION_RUNTIME,
            event = "session_execution_recovered",
            "lmnr.span.type" = "DEFAULT",
            "lmnr.span.output" = tracing::field::Empty,
            "otel.status_code" = tracing::field::Empty,
            "lmnr.association.properties.session_id" = thread_key.as_str(),
            "lmnr.association.properties.metadata.execution_id" = execution_id,
            "lmnr.association.properties.metadata.thread_key" = thread_key.as_str(),
            "centaur.thread_key" = thread_key.as_str(),
            "centaur.execution_id" = execution_id,
            "centaur.sandbox_id" = sandbox_id,
            thread_key = %thread_key,
            execution_id,
            sandbox_id,
        );
        if let Some(traceparent) = execution_traceparent(execution) {
            set_span_parent_from_traceparent(&recovery_span, traceparent);
        }
        self.execution_spans
            .lock()
            .await
            .insert(execution_id.to_owned(), recovery_span);

        // The turn may have finished while no control plane was attached. An
        // attach stream cannot replay that output, but the backend's recorded
        // history (pod logs) can.
        let since = execution.started_at.unwrap_or(execution.created_at);
        let lines = match self
            .sandbox_runtime
            .manager
            .read_output_since(&id, Some(SystemTime::from(since)))
            .await
        {
            Ok(lines) => lines,
            Err(SandboxError::Unsupported { .. }) => Vec::new(),
            Err(error) => {
                warn!(
                    component = COMPONENT_SESSION_RUNTIME,
                    event = "execution_adoption_log_read_failed",
                    thread_key = %thread_key,
                    execution_id,
                    sandbox_id,
                    %error,
                    "failed to read recorded sandbox output; adopting live"
                );
                Vec::new()
            }
        };
        if let Some(terminal) = terminal_output_from_lines(&lines) {
            info!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "execution_adopted",
                thread_key = %thread_key,
                execution_id,
                sandbox_id,
                mode = "recorded_output",
                "adopted orphaned execution from recorded sandbox output"
            );
            let _ = self
                .store
                .append_event(
                    thread_key,
                    Some(execution_id),
                    "session.execution_adopted",
                    json!({ "sandbox_id": sandbox_id, "mode": "recorded_output" }),
                )
                .await;
            record_terminal_output(
                &self.context(),
                thread_key,
                sandbox_id,
                execution_id,
                terminal,
            )
            .await?;
            return Ok(OrphanAdoption::Adopted);
        }

        // No terminal in the recorded output: treat the turn as still in
        // flight. Re-attach the stdout pump and re-arm the remaining
        // max-duration budget so an adopted-but-silent turn stays bounded.
        if let Err(error) = self.ensure_session_pipe(thread_key, sandbox_id).await {
            if let Some(span) = self.execution_spans.lock().await.remove(execution_id) {
                finish_execution_trace_span(&span, "failed");
            }
            let _ = self
                .store
                .release_stdout_owner(execution_id, &self.stdout_owner_id)
                .await;
            return Err(error);
        }
        info!(
            component = COMPONENT_SESSION_RUNTIME,
            event = "execution_adopted",
            thread_key = %thread_key,
            execution_id,
            sandbox_id,
            mode = "live_attach",
            "adopted orphaned execution with a live sandbox attach"
        );
        let _ = self
            .store
            .append_event(
                thread_key,
                Some(execution_id),
                "session.execution_adopted",
                json!({ "sandbox_id": sandbox_id, "mode": "live_attach" }),
            )
            .await;
        if let Some(max_duration) = max_duration_from_execution(execution) {
            let elapsed = SystemTime::now()
                .duration_since(SystemTime::from(since))
                .unwrap_or_default();
            spawn_max_duration_failure(
                self.context(),
                thread_key.clone(),
                execution.execution_id.clone(),
                max_duration.saturating_sub(elapsed),
                idle_timeout_from_execution(execution),
            );
        }
        Ok(OrphanAdoption::Adopted)
    }

    async fn fail_orphaned_execution(
        &self,
        thread_key: &ThreadKey,
        execution_id: &str,
        sandbox_id: &str,
        detail: &str,
    ) {
        let _ = self
            .store
            .claim_stdout_owner(execution_id, &self.stdout_owner_id, STDOUT_OWNER_LEASE)
            .await;
        let error = format!("execution orphaned by control plane restart; {detail}");
        if let Err(record_error) = record_terminal_output(
            &self.context(),
            thread_key,
            sandbox_id,
            execution_id,
            TerminalOutput::Failed { error },
        )
        .await
        {
            warn!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "execution_adoption_fail_record_failed",
                thread_key = %thread_key,
                execution_id,
                error = %record_error,
                "failed to record orphaned execution failure"
            );
        }
    }

    /// Hands off this control plane's in-flight executions before process
    /// exit. Waits up to `timeout` for owned executions to finish naturally
    /// (their stdout pumps keep running until the process exits), then
    /// releases the remaining stdout-owner leases so another control
    /// plane's adoption scan can claim the executions right away instead of
    /// waiting out the lease TTL. Turn output produced after the release is
    /// not lost: adoption replays it from the sandbox backend's recorded
    /// output.
    pub async fn handoff_owned_executions(&self, timeout: Duration) {
        // Fence new stdout-owner claims first: an execution accepted after
        // this point would otherwise claim a lease that outlives the
        // process, stranding it until the lease TTL expires.
        self.shutting_down.store(true, Ordering::SeqCst);
        let deadline = Instant::now()
            .checked_add(timeout)
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));
        loop {
            let count = tokio::time::timeout(
                EXECUTION_HANDOFF_DB_TIMEOUT,
                self.store
                    .count_executions_with_stdout_owner(&self.stdout_owner_id),
            )
            .await;
            let Ok(count) = count else {
                warn!(
                    component = COMPONENT_SESSION_RUNTIME,
                    event = "execution_handoff_count_timeout",
                    "timed out counting in-flight executions; releasing leases now"
                );
                break;
            };
            match count {
                Ok(0) => {
                    info!(
                        component = COMPONENT_SESSION_RUNTIME,
                        event = "execution_handoff_idle",
                        "no in-flight executions to hand off at shutdown"
                    );
                    return;
                }
                Ok(in_flight) => {
                    if Instant::now() >= deadline {
                        break;
                    }
                    info!(
                        component = COMPONENT_SESSION_RUNTIME,
                        event = "execution_handoff_waiting",
                        in_flight,
                        "waiting for in-flight executions to finish before shutdown"
                    );
                }
                Err(error) => {
                    warn!(
                        component = COMPONENT_SESSION_RUNTIME,
                        event = "execution_handoff_count_failed",
                        %error,
                        "failed to count in-flight executions; releasing leases now"
                    );
                    break;
                }
            }
            sleep(EXECUTION_HANDOFF_POLL_INTERVAL).await;
        }
        let released = tokio::time::timeout(
            EXECUTION_HANDOFF_DB_TIMEOUT,
            self.store
                .release_stdout_owned_executions(&self.stdout_owner_id),
        )
        .await;
        let Ok(released) = released else {
            warn!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "execution_handoff_release_timeout",
                "timed out releasing stdout-owner leases; peers must wait for lease expiry"
            );
            return;
        };
        match released {
            Ok(released) => {
                for execution in &released {
                    info!(
                        component = COMPONENT_SESSION_RUNTIME,
                        event = "execution_handoff_released",
                        thread_key = %execution.thread_key,
                        execution_id = %execution.execution_id,
                        "released stdout-owner lease at shutdown for adoption by a peer"
                    );
                    let _ = self
                        .store
                        .append_event(
                            &execution.thread_key,
                            Some(&execution.execution_id),
                            "session.stdout_owner_released",
                            json!({
                                "execution_id": execution.execution_id,
                                "reason": "control_plane_shutdown",
                            }),
                        )
                        .await;
                }
                if released.is_empty() {
                    info!(
                        component = COMPONENT_SESSION_RUNTIME,
                        event = "execution_handoff_idle",
                        "in-flight executions finished during the shutdown drain"
                    );
                }
            }
            Err(error) => {
                warn!(
                    component = COMPONENT_SESSION_RUNTIME,
                    event = "execution_handoff_release_failed",
                    %error,
                    "failed to release stdout-owner leases at shutdown"
                );
            }
        }
    }
}

/// Outcome of one orphan-adoption attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OrphanAdoption {
    /// Terminal output was recovered or a live pump was re-attached.
    Adopted,
    /// Another control plane still holds the stdout-owner lease.
    Deferred,
    /// The execution was failed as unrecoverable.
    Failed,
    /// Too young to judge (freshly queued); revisit on a later scan.
    Skipped,
}

/// Scan state carried across periodic orphan-adoption ticks.
#[derive(Debug, Default)]
struct OrphanAdoptionState {
    /// Executions whose deferral was already recorded, so long-lived leases
    /// do not produce a `session.execution_adoption_deferred` event on every
    /// tick.
    deferred: HashSet<String>,
}

async fn maybe_generate_session_title(
    store: PgSessionStore,
    generator: SessionTitleGenerator,
    thread_key: ThreadKey,
) {
    let parts = match store.title_generation_candidate(&thread_key).await {
        Ok(Some(parts)) => parts,
        Ok(None) => return,
        Err(error) => {
            warn!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "session_title_candidate_failed",
                thread_key = %thread_key,
                %error,
                "failed to load session title candidate"
            );
            return;
        }
    };
    let Some(source) = session_title_source_from_parts(&parts) else {
        return;
    };
    let raw_title = match generator(source).await {
        Ok(title) => title,
        Err(error) => {
            warn!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "session_title_generation_failed",
                thread_key = %thread_key,
                %error,
                "failed to generate session title"
            );
            return;
        }
    };
    let Some(title) = sanitize_session_title(&raw_title) else {
        warn!(
            component = COMPONENT_SESSION_RUNTIME,
            event = "session_title_generation_empty",
            thread_key = %thread_key,
            "session title generation returned an empty title"
        );
        return;
    };
    match store.set_session_title_if_empty(&thread_key, &title).await {
        Ok(true) => {
            info!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "session_title_set",
                thread_key = %thread_key,
                title,
                "session title set"
            );
        }
        Ok(false) => {}
        Err(error) => {
            warn!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "session_title_set_failed",
                thread_key = %thread_key,
                %error,
                "failed to set session title"
            );
        }
    }
}

impl SandboxRuntime {
    pub async fn create_running_io(
        &self,
        spec: SandboxSpec,
    ) -> Result<(SandboxId, centaur_sandbox_core::SandboxIoParts), SessionRuntimeError> {
        let handle = self.manager.create_running(spec).await?;
        let io = self.manager.open_io(&handle.id).await?.into_parts();
        Ok((handle.id, io))
    }

    pub async fn stop_sandbox(&self, sandbox_id: &SandboxId) -> Result<(), SessionRuntimeError> {
        self.manager.stop(sandbox_id).await?;
        Ok(())
    }

    pub fn backend(backend: Arc<dyn SandboxBackend>, spec: SandboxSpec) -> Self {
        let warm_spec = spec.clone();
        let spec_factory =
            move |_thread_key: &ThreadKey,
                  _execution_id: &str,
                  _harness: &HarnessType,
                  _persona: Option<&PersonaContext>| { spec.clone() };
        let warm_spec_factory =
            move |_harness: &HarnessType, _persona: Option<&PersonaContext>| warm_spec.clone();
        Self::backend_with_warm_spec_factory(backend, spec_factory, warm_spec_factory)
    }

    pub fn backend_with_workload(
        backend: Arc<dyn SandboxBackend>,
        workload: SandboxWorkloadMode,
    ) -> Self {
        let default_harness = Some(workload.harness.clone());
        let warm_workload = workload.clone();
        let mut runtime = Self::backend_with_warm_spec_factory(
            backend,
            move |thread_key, _execution_id, harness, persona| {
                workload.spec(thread_key, harness, persona)
            },
            move |harness, persona| warm_workload.warm_spec(harness, persona),
        );
        runtime.default_harness = default_harness;
        runtime
    }

    pub fn backend_with_spec_factory<F>(backend: Arc<dyn SandboxBackend>, spec_factory: F) -> Self
    where
        F: Fn(&ThreadKey, &str, &HarnessType, Option<&PersonaContext>) -> SandboxSpec
            + Send
            + Sync
            + 'static,
    {
        Self {
            manager: Arc::new(SandboxManager::new(backend)),
            spec_factory: Arc::new(spec_factory),
            warm_spec_factory: None,
            default_harness: None,
        }
    }

    pub fn backend_with_warm_spec_factory<F, W>(
        backend: Arc<dyn SandboxBackend>,
        spec_factory: F,
        warm_spec_factory: W,
    ) -> Self
    where
        F: Fn(&ThreadKey, &str, &HarnessType, Option<&PersonaContext>) -> SandboxSpec
            + Send
            + Sync
            + 'static,
        W: Fn(&HarnessType, Option<&PersonaContext>) -> SandboxSpec + Send + Sync + 'static,
    {
        Self {
            manager: Arc::new(SandboxManager::new(backend)),
            spec_factory: Arc::new(spec_factory),
            warm_spec_factory: Some(Arc::new(warm_spec_factory)),
            default_harness: None,
        }
    }
}

impl SandboxWorkloadMode {
    pub fn codex_app_server(
        image: impl Into<String>,
        env: impl IntoIterator<Item = (String, String)>,
        harness: HarnessType,
    ) -> Self {
        Self {
            image: image.into(),
            env: env.into_iter().collect(),
            mounts: Vec::new(),
            resources: None,
            harness,
        }
    }

    pub fn mount(mut self, mount: Mount) -> Self {
        self.mounts.push(mount);
        self
    }

    pub fn resources(mut self, requirements: ResourceRequirements) -> Self {
        self.resources = Some(requirements);
        self
    }

    fn spec(
        &self,
        thread_key: &ThreadKey,
        harness: &HarnessType,
        persona: Option<&PersonaContext>,
    ) -> SandboxSpec {
        self.spec_for(Some(thread_key), harness, persona)
    }

    fn warm_spec(&self, harness: &HarnessType, persona: Option<&PersonaContext>) -> SandboxSpec {
        self.spec_for(None, harness, persona)
    }

    fn spec_for(
        &self,
        thread_key: Option<&ThreadKey>,
        harness: &HarnessType,
        persona: Option<&PersonaContext>,
    ) -> SandboxSpec {
        // Pin the harness via container args (the image entrypoint is kept) so
        // the sandbox runs the session's harness rather than whatever the image
        // CMD defaults to.
        let mut spec = SandboxSpec::new(&self.image)
            .label("centaur.ai/component", "session-sandbox")
            .label("centaur.ai/harness", harness.to_string())
            .args(["harness-server", harness_server_subcommand(harness)]);
        if let Some(thread_key) = thread_key {
            spec = spec.env("CENTAUR_THREAD_KEY", thread_key.as_str());
        }
        if let Some(resources) = &self.resources {
            spec = spec.resources(resources.clone());
        }
        for mount in &self.mounts {
            spec = spec.mount(mount.clone());
        }
        for (name, value) in &self.env {
            spec = spec.env(name.clone(), value.clone());
        }
        apply_persona_spec(spec, persona)
    }
}

/// The harness-server CLI subcommand for a harness type
/// (see crates/harness-server/src/main.rs).
fn harness_server_subcommand(harness: &HarnessType) -> &'static str {
    match harness {
        HarnessType::Codex => "codex",
        HarnessType::ClaudeCode => "claude-code",
        HarnessType::Amp => "amp",
        // Unreachable: `nanocode` turns run in the brain, so no sandbox
        // workload is ever built for this harness. Kept because the match over
        // every harness must stay exhaustive.
        HarnessType::Nanocode => "nanocode",
        HarnessType::Hermes => "hermes",
        HarnessType::Pi => "pi",
        HarnessType::Omp => "omp",
    }
}

/// The spec a warm pool boots. Observability is always off so the pool can
/// serve sessions with and without it; claims grant it when needed.
fn warm_pool_spec(
    spec_factory: &WarmHarnessSpecFactory,
    target: &WarmPoolTarget,
    persona: Option<&PersonaContext>,
) -> SandboxSpec {
    let mut spec = spec_factory(&target.harness, persona);
    apply_sandbox_capabilities(
        &mut spec,
        &SessionSandboxCapabilities {
            repo_cache: target.repo_cache.clone(),
            observability_enabled: false,
        },
    );
    spec
}

fn sandbox_spec_key(spec: &SandboxSpec) -> String {
    let encoded = serde_json::to_vec(spec).expect("sandbox specs should serialize");
    let digest = Sha256::digest(encoded);
    format!("sandbox-spec-sha256:{}", hex::encode(digest))
}

fn session_event_stream(
    store: PgSessionStore,
    thread_key: ThreadKey,
    after_event_id: i64,
    execution_id: Option<String>,
    listener: SessionEventListener,
    span: Span,
) -> impl Stream<Item = Result<SessionEvent, SessionRuntimeError>> {
    stream::unfold(
        EventStreamState {
            store,
            thread_key,
            after_event_id,
            execution_id,
            pending: VecDeque::new(),
            listener,
            safety_tick: {
                let mut tick = interval_at(
                    Instant::now() + EVENT_STREAM_SAFETY_POLL_INTERVAL,
                    EVENT_STREAM_SAFETY_POLL_INTERVAL,
                );
                tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
                tick
            },
            done: false,
            emitted_count: 0,
            span,
        },
        |mut state| {
            let span = state.span.clone();
            async move {
                loop {
                    if let Some(event) = state.pending.pop_front() {
                        state.after_event_id = event.event_id;
                        state.emitted_count += 1;
                        // Execution-scoped streams are per-turn: after the
                        // execution's terminal event nothing else will ever
                        // arrive, so complete the response instead of parking
                        // forever. Abandoned client connections otherwise pin
                        // this stream's dedicated LISTEN connection until the
                        // TCP peer is proven dead (the 2026-07-06 incident
                        // exhausted both the Slackbot fetch pool and staging
                        // Postgres this way). The 30s safety tick makes this
                        // robust even when the notify is missed.
                        if state.execution_id.is_some()
                            && is_terminal_execution_event(&event.event_type)
                        {
                            state.done = true;
                        }
                        return Some((Ok(event), state));
                    }
                    if state.done {
                        info!(
                            component = COMPONENT_SESSION_RUNTIME,
                            event = "session_events_stream_completed",
                            thread_key = %state.thread_key,
                            emitted_count = state.emitted_count,
                            "session event stream completed"
                        );
                        return None;
                    }
                    match state
                        .store
                        .list_events_after(
                            &state.thread_key,
                            state.after_event_id,
                            state.execution_id.as_deref(),
                            100,
                        )
                        .await
                    {
                        Ok(events) if events.is_empty() => loop {
                            tokio::select! {
                                notification = state.listener.recv() => {
                                    match notification {
                                        Ok(notification)
                                            if notification.thread_key == state.thread_key.as_str()
                                                && notification.event_id > state.after_event_id =>
                                        {
                                            break;
                                        }
                                        Ok(_) => {}
                                        Err(error) => {
                                            state.done = true;
                                            return Some((Err(SessionRuntimeError::Store(error)), state));
                                        }
                                    }
                                }
                                _ = state.safety_tick.tick() => break,
                            }
                        }
                        Ok(events) => state.pending = events.into(),
                        Err(error) => {
                            state.done = true;
                            return Some((Err(SessionRuntimeError::Store(error)), state));
                        }
                    }
                }
            }
            .instrument(span)
        },
    )
}

/// Terminal event types for a single execution: once one of these is emitted
/// on an execution-scoped stream, the stream has nothing left to deliver.
pub(crate) fn is_terminal_execution_event(event_type: &str) -> bool {
    matches!(
        event_type,
        "session.execution_completed" | "session.execution_failed" | "session.execution_cancelled"
    )
}

/// How a stdout pump pass ended once the attach stream closed.
enum StdoutPumpEnd {
    /// The stream closed with no execution in flight, or the execution was
    /// already terminalized by a read/codec failure.
    Idle,
    /// The stream closed while an execution was still active. Treat this as a
    /// transport detach; the pump loop decides whether to recover or fail.
    EofActiveExecution {
        execution: Box<SessionExecution>,
        lines_pumped: u64,
    },
}

struct StdoutPumpLoop {
    ctx: RuntimeContext,
    open_lock: Arc<Mutex<()>>,
    thread_key: ThreadKey,
    sandbox_id: String,
    pipe: SessionPipe,
    stdout: SandboxRead,
    guard: SandboxIoGuard,
}

enum ReattachOutcome {
    Reattached {
        pipe: SessionPipe,
        stdout: SandboxRead,
        guard: SandboxIoGuard,
    },
    /// Another pipe replaced ours; that pump now owns the sandbox stream.
    Superseded,
    /// A retryable attach/status failure. The caller bounds attempts.
    Retryable(String),
    /// The sandbox cannot serve IO anymore.
    Dead(String),
}

fn session_pipe_from_parts(stdin: SandboxWrite, instance_id: Option<String>) -> SessionPipe {
    SessionPipe {
        stdin: Arc::new(Mutex::new(FramedWrite::new(stdin, LinesCodec::new()))),
        instance_id,
    }
}

fn spawn_stderr_drain(sandbox_id: String, stderr: SandboxRead) {
    tokio::spawn(async move {
        if let Err(error) = drain_stderr(stderr).await {
            warn!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "session_stderr_drain_failed",
                sandbox_id = %sandbox_id,
                %error,
                "session stderr drain failed"
            );
        }
    });
}

/// Marks an execution as being dispatched for as long as it lives.
struct DispatchingExecution {
    executions: DispatchingExecutions,
    execution_id: String,
}

impl DispatchingExecution {
    fn new(executions: &DispatchingExecutions, execution_id: &str) -> Self {
        executions.insert(execution_id.to_owned());
        Self {
            executions: executions.clone(),
            execution_id: execution_id.to_owned(),
        }
    }
}

impl Drop for DispatchingExecution {
    fn drop(&mut self) {
        self.executions.remove(&self.execution_id);
    }
}

fn remove_pipe_if_current(sandbox_pipes: &SessionPipeMap, sandbox_id: &str, pipe: &SessionPipe) {
    sandbox_pipes.remove_if(sandbox_id, |_sandbox_id, current| {
        Arc::ptr_eq(&current.stdin, &pipe.stdin)
    });
}

/// Runs the stdout pump and reattaches when Kubernetes closes the attach
/// stream before the active execution emits terminal output.
fn spawn_stdout_pump_loop(state: StdoutPumpLoop) {
    tokio::spawn(async move {
        let StdoutPumpLoop {
            ctx,
            open_lock,
            thread_key,
            sandbox_id,
            mut pipe,
            mut stdout,
            mut guard,
        } = state;
        let mut reattach_attempts = 0_u32;
        let mut last_reattach_detail = "stdout reattach attempts exhausted".to_owned();

        'pump: loop {
            let result =
                run_stdout_pump(ctx.clone(), thread_key.clone(), &sandbox_id, stdout, guard).await;
            let (execution, lines_pumped) = match result {
                Ok(StdoutPumpEnd::Idle) => break,
                Ok(StdoutPumpEnd::EofActiveExecution {
                    execution,
                    lines_pumped,
                }) => (execution, lines_pumped),
                Err(error) => {
                    warn!(
                        component = COMPONENT_SESSION_RUNTIME,
                        event = "session_stdout_pump_failed",
                        thread_key = %thread_key,
                        sandbox_id = %sandbox_id,
                        %error,
                        "session stdout pump failed"
                    );
                    let _ = ctx
                        .store
                        .append_event(
                            &thread_key,
                            None,
                            "session.stdout_pump_failed",
                            json!({
                                "sandbox_id": sandbox_id.as_str(),
                                "error": error.to_string(),
                            }),
                        )
                        .await;
                    break;
                }
            };

            // The thread's active execution may not have reached this sandbox yet:
            // a turn arriving just after the sandbox died is still queued or in
            // its own dispatch, which resumes or replaces the sandbox and opens a
            // fresh pipe. This dead stream is not that execution's to fail.
            if execution.status == ExecutionStatus::Queued
                || ctx.dispatching_executions.contains(&execution.execution_id)
            {
                info!(
                    component = COMPONENT_SESSION_RUNTIME,
                    event = "session_stdout_pump_closed_during_dispatch",
                    thread_key = %thread_key,
                    sandbox_id = %sandbox_id,
                    execution_id = %execution.execution_id,
                    "sandbox stdout closed before the active execution was dispatched to it"
                );
                break;
            }

            if recover_detached_terminal_output(&ctx, &thread_key, &sandbox_id, &execution)
                .await
                .unwrap_or_else(|error| {
                    warn!(
                        component = COMPONENT_SESSION_RUNTIME,
                        event = "session_stdout_recovery_failed",
                        thread_key = %thread_key,
                        sandbox_id = %sandbox_id,
                        execution_id = %execution.execution_id,
                        %error,
                        "failed to recover detached stdout from recorded output"
                    );
                    false
                })
            {
                break;
            }

            if lines_pumped > 0 {
                reattach_attempts = 0;
            }

            loop {
                if reattach_attempts >= SESSION_PIPE_MAX_REATTACH_ATTEMPTS {
                    fail_detached_execution(
                        &ctx,
                        &thread_key,
                        &sandbox_id,
                        &execution.execution_id,
                        &last_reattach_detail,
                    )
                    .await;
                    break 'pump;
                }
                reattach_attempts += 1;
                if reattach_attempts > 1 {
                    sleep(SESSION_PIPE_REATTACH_DELAY).await;
                }

                match reattach_session_pipe(
                    &ctx,
                    &open_lock,
                    &thread_key,
                    &sandbox_id,
                    &execution.execution_id,
                    &pipe,
                )
                .await
                {
                    ReattachOutcome::Reattached {
                        pipe: new_pipe,
                        stdout: new_stdout,
                        guard: new_guard,
                    } => {
                        info!(
                            component = COMPONENT_SESSION_RUNTIME,
                            event = "session_stdout_pump_reattached",
                            thread_key = %thread_key,
                            sandbox_id = %sandbox_id,
                            execution_id = %execution.execution_id,
                            attempt = reattach_attempts,
                            "reattached session stdout pump after eof"
                        );
                        let _ = ctx
                            .store
                            .append_event(
                                &thread_key,
                                Some(&execution.execution_id),
                                "session.stdout_pump_reattached",
                                json!({
                                    "sandbox_id": sandbox_id.as_str(),
                                    "attempt": reattach_attempts,
                                }),
                            )
                            .await;
                        pipe = new_pipe;
                        stdout = new_stdout;
                        guard = new_guard;
                        continue 'pump;
                    }
                    ReattachOutcome::Superseded => return,
                    ReattachOutcome::Retryable(detail) => {
                        warn!(
                            component = COMPONENT_SESSION_RUNTIME,
                            event = "session_stdout_pump_reattach_failed",
                            thread_key = %thread_key,
                            sandbox_id = %sandbox_id,
                            execution_id = %execution.execution_id,
                            attempt = reattach_attempts,
                            detail = %detail,
                            "session stdout pump reattach attempt failed"
                        );
                        last_reattach_detail = detail;
                    }
                    ReattachOutcome::Dead(detail) => {
                        fail_detached_execution(
                            &ctx,
                            &thread_key,
                            &sandbox_id,
                            &execution.execution_id,
                            &detail,
                        )
                        .await;
                        break 'pump;
                    }
                }
            }
        }

        remove_pipe_if_current(&ctx.sandbox_pipes, &sandbox_id, &pipe);
    });
}

async fn reattach_session_pipe(
    ctx: &RuntimeContext,
    open_lock: &Arc<Mutex<()>>,
    thread_key: &ThreadKey,
    sandbox_id: &str,
    execution_id: &str,
    pipe: &SessionPipe,
) -> ReattachOutcome {
    let _open_guard = open_lock.lock().await;
    if ctx
        .sandbox_pipes
        .get(sandbox_id)
        .is_none_or(|current| !Arc::ptr_eq(&current.stdin, &pipe.stdin))
    {
        return ReattachOutcome::Superseded;
    }

    let id = SandboxId::new(sandbox_id);
    let mut created_wait_started: Option<Instant> = None;
    loop {
        match ctx.manager.observe(&id).await {
            Ok(observed)
                if pipe.instance_id.is_some() && observed.instance_id != pipe.instance_id =>
            {
                return ReattachOutcome::Dead(format!(
                    "sandbox instance changed while reattaching stdout (status {:?})",
                    observed.status
                ));
            }
            Ok(observed) if observed.status.can_open_io() => {
                return match ctx.manager.open_io(&id).await {
                    Ok(io) => {
                        let parts = io.into_parts();
                        if pipe.instance_id.is_some() && parts.instance_id != pipe.instance_id {
                            return ReattachOutcome::Dead(
                                "sandbox instance changed while opening stdout".to_owned(),
                            );
                        }
                        if let Some(wait_started) = created_wait_started {
                            info!(
                                component = COMPONENT_SESSION_RUNTIME,
                                event = "session_stdout_pump_created_recovered",
                                thread_key = %thread_key,
                                sandbox_id,
                                execution_id,
                                wait_ms = duration_millis_u64(wait_started.elapsed()),
                                "sandbox became ready while reattaching session stdout pump"
                            );
                        }
                        let new_pipe = session_pipe_from_parts(parts.stdin, parts.instance_id);
                        ctx.sandbox_pipes
                            .insert(sandbox_id.to_owned(), new_pipe.clone());
                        spawn_stderr_drain(sandbox_id.to_owned(), parts.stderr);
                        ReattachOutcome::Reattached {
                            pipe: new_pipe,
                            stdout: parts.stdout,
                            guard: parts.guard,
                        }
                    }
                    Err(error) => ReattachOutcome::Retryable(format!(
                        "sandbox stdout reattach failed: {error}"
                    )),
                };
            }
            Ok(observed)
                if observed.status == SandboxStatus::Created
                    && observed.reason.is_none()
                    && pipe.instance_id.is_some() =>
            {
                let wait_started = *created_wait_started.get_or_insert_with(|| {
                    warn!(
                        component = COMPONENT_SESSION_RUNTIME,
                        event = "session_stdout_pump_waiting_for_created",
                        thread_key = %thread_key,
                        sandbox_id,
                        execution_id,
                        timeout_ms = duration_millis_u64(SESSION_PIPE_CREATED_REATTACH_TIMEOUT),
                        "sandbox is temporarily not ready while reattaching session stdout pump"
                    );
                    Instant::now()
                });
                let elapsed = wait_started.elapsed();
                if elapsed >= SESSION_PIPE_CREATED_REATTACH_TIMEOUT {
                    return ReattachOutcome::Dead(format!(
                        "sandbox remained in transitional Created state for {} ms while reattaching stdout",
                        duration_millis_u64(SESSION_PIPE_CREATED_REATTACH_TIMEOUT)
                    ));
                }
                sleep(
                    SESSION_PIPE_REATTACH_DELAY
                        .min(SESSION_PIPE_CREATED_REATTACH_TIMEOUT - elapsed),
                )
                .await;
            }
            Ok(observed) => {
                return ReattachOutcome::Dead(sandbox_dead_detail(
                    &observed.status,
                    observed.reason.as_deref(),
                ));
            }
            Err(SandboxError::NotFound(_)) => {
                return ReattachOutcome::Dead("sandbox no longer exists".to_owned());
            }
            Err(error) => {
                return ReattachOutcome::Retryable(format!("sandbox status check failed: {error}"));
            }
        }
    }
}

async fn recover_detached_terminal_output(
    ctx: &RuntimeContext,
    thread_key: &ThreadKey,
    sandbox_id: &str,
    execution: &SessionExecution,
) -> Result<bool, SessionRuntimeError> {
    let since = execution.started_at.unwrap_or(execution.created_at);
    let id = SandboxId::new(sandbox_id);
    let lines = match ctx
        .manager
        .read_output_since(&id, Some(SystemTime::from(since)))
        .await
    {
        Ok(lines) => lines,
        Err(SandboxError::Unsupported { .. }) => return Ok(false),
        Err(error) => {
            warn!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "session_stdout_recorded_output_read_failed",
                thread_key = %thread_key,
                execution_id = %execution.execution_id,
                sandbox_id,
                %error,
                "failed to read recorded sandbox output; reattaching live"
            );
            return Ok(false);
        }
    };

    let Some(terminal) = terminal_output_from_lines(&lines) else {
        return Ok(false);
    };

    info!(
        component = COMPONENT_SESSION_RUNTIME,
        event = "session_stdout_pump_recovered",
        thread_key = %thread_key,
        execution_id = %execution.execution_id,
        sandbox_id,
        mode = "recorded_output",
        "recovered detached stdout pump from recorded sandbox output"
    );
    let _ = ctx
        .store
        .append_event(
            thread_key,
            Some(&execution.execution_id),
            "session.stdout_pump_recovered",
            json!({ "sandbox_id": sandbox_id, "mode": "recorded_output" }),
        )
        .await;
    record_terminal_output(
        ctx,
        thread_key,
        sandbox_id,
        &execution.execution_id,
        terminal,
    )
    .await?;
    Ok(true)
}

async fn fail_detached_execution(
    ctx: &RuntimeContext,
    thread_key: &ThreadKey,
    sandbox_id: &str,
    execution_id: &str,
    detail: &str,
) {
    let error = format!("sandbox stdout closed before terminal output; {detail}");
    if let Err(record_error) = record_terminal_output(
        ctx,
        thread_key,
        sandbox_id,
        execution_id,
        TerminalOutput::Failed { error },
    )
    .await
    {
        warn!(
            component = COMPONENT_SESSION_RUNTIME,
            event = "session_stdout_detached_fail_record_failed",
            thread_key = %thread_key,
            execution_id,
            sandbox_id,
            error = %record_error,
            "failed to record detached stdout failure"
        );
    }
}

async fn run_stdout_pump(
    ctx: RuntimeContext,
    thread_key: ThreadKey,
    sandbox_id: &str,
    stdout: SandboxRead,
    _guard: SandboxIoGuard,
) -> Result<StdoutPumpEnd, SessionRuntimeError> {
    let span = info_span!(
        "centaur.api_rs.session.stdout_pump",
        component = COMPONENT_SESSION_RUNTIME,
        event = "session_stdout_pump",
        "centaur.thread_key" = thread_key.as_str(),
        "centaur.sandbox_id" = sandbox_id,
        thread_key = %thread_key,
        sandbox_id,
    );
    async {
        let mut stdout = FramedRead::new(stdout, LinesCodec::new());
        info!(
            component = COMPONENT_SESSION_RUNTIME,
            event = "session_stdout_pump_started",
            thread_key = %thread_key,
            sandbox_id,
            "session stdout pump started"
        );
        let mut output_state = StdoutPumpState::default();
        let mut reported_lost_stdout_ownership = HashSet::new();
        let mut line_count = 0_u64;
        while let Some(line) = stdout.next().await {
            let line = match line {
                Ok(line) => line,
                Err(error) => {
                    let message = stdout_pump_error_message(&error);
                    record_stdout_pump_failure(&ctx, &thread_key, sandbox_id, message).await?;
                    return Ok(StdoutPumpEnd::Idle);
                }
            };
            line_count += 1;
            let output_value = serde_json::from_str::<Value>(&line).ok();
            if let Some(harness_thread_id) = harness_thread_id_from_output_line(&line)
                && let Err(error) = ctx
                    .store
                    .update_harness_thread_id(&thread_key, Some(&harness_thread_id))
                    .await
            {
                warn!(%thread_key, %harness_thread_id, %error, "failed to persist harness thread id");
            }
            let active_execution = ctx.store.active_execution_for_thread(&thread_key).await?;
            let execution_id = active_execution
                .as_ref()
                .map(|execution| execution.execution_id.as_str());
            let Some(output_execution_id) = output_state.execution_for_line(execution_id, &line)
            else {
                // Output no execution owns never reaches a client: a harness
                // turn that ran after its execution ended, or a finished
                // turn's late output while a newer execution runs.
                let reason = if execution_id.is_some() {
                    "stale_execution"
                } else {
                    "no_active_execution"
                };
                record_session_stdout_line_dropped(reason);
                let turn_id = output_value
                    .as_ref()
                    .and_then(|value| turn_ids(value).into_iter().next())
                    .unwrap_or_default();
                if output_state.first_drop_for_turn(&turn_id) {
                    warn!(
                        component = COMPONENT_SESSION_RUNTIME,
                        event = "session_stdout_line_dropped",
                        thread_key = %thread_key,
                        sandbox_id,
                        reason,
                        harness_turn_id = %turn_id,
                        active_execution_id = execution_id.unwrap_or(""),
                        "dropped sandbox output no execution owns"
                    );
                }
                continue;
            };
            let first_token_execution = active_execution
                .as_ref()
                .filter(|execution| {
                    execution.execution_id == output_execution_id
                        && output_state.should_record_first_token(
                            &output_execution_id,
                            output_value.as_ref(),
                        )
                })
                .cloned();
            let execution_span = ctx
                .execution_spans
                .lock()
                .await
                .get(&output_execution_id)
                .cloned();
            let output_span = output_state.stdout_span_for_execution(
                execution_span.as_ref(),
                &thread_key,
                sandbox_id,
                &output_execution_id,
            );
            let Some(output_event) = append_output_line(
                &ctx,
                &thread_key,
                &output_execution_id,
                &line,
            )
            .instrument(output_span.clone())
            .await?
            else {
                if reported_lost_stdout_ownership.insert(output_execution_id.clone()) {
                    warn!(
                        component = COMPONENT_SESSION_RUNTIME,
                        event = "session_stdout_owner_lost",
                        thread_key = %thread_key,
                        execution_id = %output_execution_id,
                        sandbox_id,
                        stdout_owner_id = %ctx.stdout_owner_id,
                        "stdout pump does not own execution output; skipping row until ownership changes"
                    );
                }
                output_state.forget(&output_execution_id);
                continue;
            };
            if reported_lost_stdout_ownership.remove(&output_execution_id) {
                info!(
                    component = COMPONENT_SESSION_RUNTIME,
                    event = "session_stdout_owner_recovered",
                    thread_key = %thread_key,
                    execution_id = %output_execution_id,
                    sandbox_id,
                    stdout_owner_id = %ctx.stdout_owner_id,
                    "stdout pump resumed execution output after ownership changed"
                );
            }
            if let Some(execution) = first_token_execution {
                record_first_token_observation(
                    &ctx,
                    &thread_key,
                    &execution,
                    &output_event,
                    &mut output_state,
                )
                .await;
            }
            if let Some(execution) = active_execution
                && execution.execution_id == output_execution_id
                && let Some(terminal) = output_state.observe(&output_execution_id, &line)
            {
                record_terminal_output(
                    &ctx,
                    &thread_key,
                    sandbox_id,
                    &output_execution_id,
                    terminal,
                )
                .instrument(output_span)
                .await?;
                ctx.execution_spans.lock().await.remove(&output_execution_id);
                output_state.forget(&output_execution_id);
            }
        }
        let active_execution = ctx.store.active_execution_for_thread(&thread_key).await?;
        ctx.store
            .append_event(
                &thread_key,
                None,
                "session.stdout_eof",
                json!({
                    "sandbox_id": sandbox_id,
                }),
            )
            .await?;
        info!(
            component = COMPONENT_SESSION_RUNTIME,
            event = "session_stdout_pump_completed",
            thread_key = %thread_key,
            sandbox_id,
            output_line_count = line_count,
            "session stdout pump completed"
        );
        match active_execution {
            Some(execution) => Ok(StdoutPumpEnd::EofActiveExecution {
                execution: Box::new(execution),
                lines_pumped: line_count,
            }),
            None => Ok(StdoutPumpEnd::Idle),
        }
    }
    .instrument(span)
    .await
}

async fn record_stdout_pump_failure(
    ctx: &RuntimeContext,
    thread_key: &ThreadKey,
    sandbox_id: &str,
    error: String,
) -> Result<(), SessionRuntimeError> {
    let active_execution = ctx.store.active_execution_for_thread(thread_key).await?;
    let execution_id = active_execution
        .as_ref()
        .map(|execution| execution.execution_id.as_str());
    ctx.store
        .append_event(
            thread_key,
            execution_id,
            "session.stdout_pump_failed",
            json!({
                "sandbox_id": sandbox_id,
                "error": error.as_str(),
                "terminalized_execution": execution_id.is_some(),
            }),
        )
        .await?;
    if let Some(execution) = active_execution {
        record_terminal_output(
            ctx,
            thread_key,
            sandbox_id,
            &execution.execution_id,
            TerminalOutput::Failed { error },
        )
        .await?;
    }
    Ok(())
}

async fn record_first_token_observation(
    ctx: &RuntimeContext,
    thread_key: &ThreadKey,
    execution: &SessionExecution,
    output_event: &SessionEvent,
    output_state: &mut StdoutPumpState,
) {
    match ctx
        .store
        .execution_event_exists(&execution.execution_id, SESSION_FIRST_TOKEN_EVENT)
        .await
    {
        Ok(true) => {
            output_state.mark_first_token_recorded(&execution.execution_id);
            return;
        }
        Ok(false) => {}
        Err(error) => {
            warn!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "session_first_token_marker_check_failed",
                thread_key = %thread_key,
                execution_id = %execution.execution_id,
                %error,
                "failed to check existing first-token marker"
            );
        }
    }

    let Some(latency) = first_token_latency(execution, output_event) else {
        output_state.mark_first_token_recorded(&execution.execution_id);
        return;
    };
    let harness_label = match ctx.store.get_session(thread_key).await {
        Ok(session) => session.harness_type.to_string(),
        Err(error) => {
            warn!(%thread_key, %error, "failed to load session for first-token metric labels");
            "unknown".to_owned()
        }
    };
    let latency_ms = duration_millis_u64(latency);
    if let Err(error) = ctx
        .store
        .append_event(
            thread_key,
            Some(&execution.execution_id),
            SESSION_FIRST_TOKEN_EVENT,
            json!({
                "execution_id": execution.execution_id.as_str(),
                "thread_key": thread_key.as_str(),
                "harness_type": harness_label.as_str(),
                "latency_ms": latency_ms,
                "output_event_id": output_event.event_id,
            }),
        )
        .await
    {
        warn!(
            component = COMPONENT_SESSION_RUNTIME,
            event = "session_first_token_marker_append_failed",
            thread_key = %thread_key,
            execution_id = %execution.execution_id,
            output_event_id = output_event.event_id,
            %error,
            "failed to append first-token marker"
        );
    }
    record_session_first_token_latency(&harness_label, latency);
    output_state.mark_first_token_recorded(&execution.execution_id);
    info!(
        component = COMPONENT_SESSION_RUNTIME,
        event = "session_first_token_observed",
        thread_key = %thread_key,
        execution_id = %execution.execution_id,
        harness_type = %harness_label,
        latency_ms,
        output_event_id = output_event.event_id,
        "session first answer token observed"
    );
}

fn first_token_latency(
    execution: &SessionExecution,
    output_event: &SessionEvent,
) -> Option<Duration> {
    let started_at = execution.started_at.unwrap_or(execution.created_at);
    (output_event.created_at - started_at).try_into().ok()
}

#[derive(Default)]
struct StdoutPumpState {
    final_answer_text_by_execution: HashMap<String, FinalAnswerText>,
    first_token_recorded_by_execution: HashSet<String>,
    turn_execution_by_id: HashMap<String, String>,
    item_execution_by_id: HashMap<String, String>,
    stdout_span_by_execution: HashMap<String, Span>,
    /// Harness turns whose dropped output was already logged.
    dropped_turn_ids: HashSet<String>,
}

impl StdoutPumpState {
    /// Whether this is the first dropped line of `turn_id`, so each orphaned
    /// turn logs once rather than once per streamed delta.
    fn first_drop_for_turn(&mut self, turn_id: &str) -> bool {
        if self.dropped_turn_ids.len() >= 1024 {
            self.dropped_turn_ids.clear();
        }
        self.dropped_turn_ids.insert(turn_id.to_owned())
    }

    fn execution_for_line(
        &mut self,
        active_execution_id: Option<&str>,
        line: &str,
    ) -> Option<String> {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            return active_execution_id.map(ToOwned::to_owned);
        };

        if let Some(known_execution_id) = self.known_execution_for_value(&value) {
            if active_execution_id == Some(known_execution_id.as_str()) {
                self.remember_value_execution(&value, &known_execution_id);
                return Some(known_execution_id);
            }
            if terminal_output(
                &value,
                self.final_answer_text_by_execution
                    .get(&known_execution_id)
                    .map(|answer| answer.text.as_str())
                    .unwrap_or(""),
            )
            .is_some()
            {
                self.forget(&known_execution_id);
            }
            return None;
        }

        let active_execution_id = active_execution_id?;
        self.remember_value_execution(&value, active_execution_id);
        Some(active_execution_id.to_owned())
    }

    fn observe(&mut self, execution_id: &str, line: &str) -> Option<TerminalOutput> {
        let value: Value = serde_json::from_str(line).ok()?;
        if let Some(answer) = self.final_answer_text_by_execution.get_mut(execution_id) {
            answer.observe(&value);
            return terminal_output(&value, &answer.text);
        }
        let answer = self
            .final_answer_text_by_execution
            .entry(execution_id.to_owned())
            .or_default();
        answer.observe(&value);
        terminal_output(&value, &answer.text)
    }

    fn should_record_first_token(&self, execution_id: &str, value: Option<&Value>) -> bool {
        if self
            .first_token_recorded_by_execution
            .contains(execution_id)
            || self
                .final_answer_text_by_execution
                .get(execution_id)
                .is_some_and(|answer| !answer.text.trim().is_empty())
        {
            return false;
        }

        let Some(value) = value else {
            return false;
        };
        if output_line_final_answer_text(value).is_some() {
            return true;
        }
        matches!(
            terminal_output(value, ""),
            Some(TerminalOutput::Completed {
                result_text: Some(_),
                ..
            })
        )
    }

    fn mark_first_token_recorded(&mut self, execution_id: &str) {
        self.first_token_recorded_by_execution
            .insert(execution_id.to_owned());
    }

    fn forget(&mut self, execution_id: &str) {
        self.final_answer_text_by_execution.remove(execution_id);
        self.first_token_recorded_by_execution.remove(execution_id);
        self.turn_execution_by_id
            .retain(|_, mapped_execution_id| mapped_execution_id != execution_id);
        self.item_execution_by_id
            .retain(|_, mapped_execution_id| mapped_execution_id != execution_id);
        self.stdout_span_by_execution.remove(execution_id);
    }

    fn stdout_span_for_execution(
        &mut self,
        parent: Option<&Span>,
        thread_key: &ThreadKey,
        sandbox_id: &str,
        execution_id: &str,
    ) -> Span {
        if let Some(span) = self.stdout_span_by_execution.get(execution_id) {
            return span.clone();
        }
        let span = new_stdout_pump_span(parent, thread_key, sandbox_id, execution_id);
        self.stdout_span_by_execution
            .insert(execution_id.to_owned(), span.clone());
        span
    }

    fn known_execution_for_value(&self, value: &Value) -> Option<String> {
        for turn_id in turn_ids(value) {
            if let Some(execution_id) = self.turn_execution_by_id.get(&turn_id) {
                return Some(execution_id.clone());
            }
        }
        for item_id in item_ids(value) {
            if let Some(execution_id) = self.item_execution_by_id.get(&item_id) {
                return Some(execution_id.clone());
            }
        }
        None
    }

    fn remember_value_execution(&mut self, value: &Value, execution_id: &str) {
        for turn_id in turn_ids(value) {
            self.turn_execution_by_id
                .insert(turn_id, execution_id.to_owned());
        }
        for item_id in item_ids(value) {
            self.item_execution_by_id
                .insert(item_id, execution_id.to_owned());
        }
    }
}

fn new_stdout_pump_span(
    parent: Option<&Span>,
    thread_key: &ThreadKey,
    sandbox_id: &str,
    execution_id: &str,
) -> Span {
    if let Some(parent) = parent {
        info_span!(
            parent: parent,
            "centaur.api_rs.session.stdout_pump",
            component = COMPONENT_SESSION_RUNTIME,
            event = "session_stdout_pump",
            "centaur.thread_key" = thread_key.as_str(),
            "centaur.execution_id" = execution_id,
            "centaur.sandbox_id" = sandbox_id,
            thread_key = %thread_key,
            execution_id,
            sandbox_id,
        )
    } else {
        info_span!(
            "centaur.api_rs.session.stdout_pump",
            component = COMPONENT_SESSION_RUNTIME,
            event = "session_stdout_pump",
            "centaur.thread_key" = thread_key.as_str(),
            "centaur.execution_id" = execution_id,
            "centaur.sandbox_id" = sandbox_id,
            thread_key = %thread_key,
            execution_id,
            sandbox_id,
        )
    }
}

#[derive(Debug, Eq, PartialEq)]
enum TerminalOutput {
    Completed {
        reason: &'static str,
        result_text: Option<String>,
    },
    Cancelled {
        reason: &'static str,
    },
    Failed {
        error: String,
    },
}

async fn record_terminal_output(
    ctx: &RuntimeContext,
    thread_key: &ThreadKey,
    sandbox_id: &str,
    execution_id: &str,
    terminal: TerminalOutput,
) -> Result<(), SessionRuntimeError> {
    let mut failure_class = None;
    let (terminal_execution, terminal_status) = match terminal {
        TerminalOutput::Completed {
            reason,
            result_text,
        } => {
            let Some(execution) = ctx
                .store
                .complete_execution_if_active_and_stdout_owner(execution_id, &ctx.stdout_owner_id)
                .await?
            else {
                return Ok(());
            };
            spawn_turn_requester_release(ctx.clone(), thread_key.clone());
            let mut payload = json!({
                "execution_id": execution_id,
                "thread_key": thread_key.as_str(),
                "completion_reason": reason,
            });
            if let (Some(result_text), Some(object)) =
                (result_text.as_deref(), payload.as_object_mut())
            {
                object.insert("result_text".to_owned(), json!(result_text));
            }
            ctx.store
                .append_event(
                    thread_key,
                    Some(execution_id),
                    "session.execution_completed",
                    payload,
                )
                .await?;
            (execution, "completed")
        }
        TerminalOutput::Cancelled { reason } => {
            let Some(execution) = ctx
                .store
                .cancel_execution_if_active_and_stdout_owner(
                    execution_id,
                    &ctx.stdout_owner_id,
                    reason,
                )
                .await?
            else {
                return Ok(());
            };
            spawn_turn_requester_release(ctx.clone(), thread_key.clone());
            ctx.store
                .append_event(
                    thread_key,
                    Some(execution_id),
                    "session.execution_cancelled",
                    json!({
                        "execution_id": execution_id,
                        "thread_key": thread_key.as_str(),
                        "reason": reason,
                    }),
                )
                .await?;
            (execution, "cancelled")
        }
        TerminalOutput::Failed { error } => {
            failure_class = Some(terminal_failure_class(&error));
            let Some(execution) = ctx
                .store
                .fail_execution_if_active_and_stdout_owner(
                    execution_id,
                    &ctx.stdout_owner_id,
                    &error,
                )
                .await?
            else {
                return Ok(());
            };
            spawn_turn_requester_release(ctx.clone(), thread_key.clone());
            ctx.store
                .append_event(
                    thread_key,
                    Some(execution_id),
                    "session.execution_failed",
                    json!({
                        "execution_id": execution_id,
                        "thread_key": thread_key.as_str(),
                        "error": error.as_str(),
                    }),
                )
                .await?;
            (execution, "failed")
        }
    };
    if let Some(span) = ctx.execution_spans.lock().await.remove(execution_id) {
        finish_execution_trace_span(&span, terminal_status);
    }
    if let Err(error) = ctx
        .store
        .touch_sandbox_activity(thread_key, sandbox_id)
        .await
    {
        warn!(
            component = COMPONENT_SESSION_RUNTIME,
            event = "session_sandbox_activity_touch_failed",
            thread_key = %thread_key,
            execution_id,
            sandbox_id,
            %error,
            "failed to touch sandbox activity after terminal output"
        );
    }
    record_finished_execution_metric(
        &ctx.store,
        thread_key,
        &terminal_execution,
        terminal_status,
        failure_class,
    )
    .await;
    if let Some(idle_timeout) = idle_timeout_from_execution(&terminal_execution) {
        spawn_idle_pause(
            ctx.clone(),
            thread_key.clone(),
            terminal_execution.execution_id,
            sandbox_id.to_owned(),
            idle_timeout,
        );
    }
    Ok(())
}

fn spawn_max_duration_failure(
    ctx: RuntimeContext,
    thread_key: ThreadKey,
    execution_id: String,
    max_duration: Duration,
    idle_timeout: Option<Duration>,
) {
    tokio::spawn(async move {
        sleep(max_duration).await;
        if let Err(error) = record_max_duration_failure(
            &ctx,
            &thread_key,
            &execution_id,
            max_duration,
            idle_timeout,
        )
        .await
        {
            warn!(%thread_key, %execution_id, %error, "max duration failure task failed");
        }
    });
}

fn spawn_stdout_owner_renewer(ctx: RuntimeContext, execution_id: String) {
    tokio::spawn(async move {
        loop {
            sleep(STDOUT_OWNER_RENEW_INTERVAL).await;
            match ctx
                .store
                .renew_stdout_owner(&execution_id, &ctx.stdout_owner_id, STDOUT_OWNER_LEASE)
                .await
            {
                Ok(true) => {}
                Ok(false) => break,
                Err(error) => {
                    warn!(
                        component = COMPONENT_SESSION_RUNTIME,
                        event = "session_stdout_owner_renew_failed",
                        execution_id,
                        stdout_owner_id = %ctx.stdout_owner_id,
                        %error,
                        "failed to renew stdout owner lease"
                    );
                    break;
                }
            }
        }
    });
}

async fn record_max_duration_failure(
    ctx: &RuntimeContext,
    thread_key: &ThreadKey,
    execution_id: &str,
    max_duration: Duration,
    idle_timeout: Option<Duration>,
) -> Result<(), SessionRuntimeError> {
    let max_duration_ms = duration_millis_u64(max_duration);
    let error = format!("execution exceeded max_duration_ms={max_duration_ms}");
    let Some(execution) = ctx
        .store
        .fail_execution_if_active_and_stdout_owner(execution_id, &ctx.stdout_owner_id, &error)
        .await?
    else {
        return Ok(());
    };
    spawn_turn_requester_release(ctx.clone(), thread_key.clone());
    if let Some(span) = ctx.execution_spans.lock().await.remove(execution_id) {
        finish_execution_trace_span(&span, "failed");
    }
    if let Err(error) = ctx.store.touch_session_sandbox_activity(thread_key).await {
        warn!(
            component = COMPONENT_SESSION_RUNTIME,
            event = "session_sandbox_activity_touch_failed",
            thread_key = %thread_key,
            execution_id,
            %error,
            "failed to touch sandbox activity after max duration"
        );
    }
    ctx.store
        .append_event(
            thread_key,
            Some(execution_id),
            "session.execution_failed",
            json!({
                "execution_id": execution_id,
                "thread_key": thread_key.as_str(),
                "error": error,
                "reason": "max_duration_exceeded",
                "max_duration_ms": max_duration_ms,
            }),
        )
        .await?;
    record_finished_execution_metric(
        &ctx.store,
        thread_key,
        &execution,
        "failed",
        Some("timeout"),
    )
    .await;
    if let Some(idle_timeout) = idle_timeout.or_else(|| idle_timeout_from_execution(&execution))
        && let Some(sandbox_id) = ctx.store.get_session(thread_key).await?.sandbox_id
    {
        spawn_idle_pause(
            ctx.clone(),
            thread_key.clone(),
            execution_id.to_owned(),
            sandbox_id,
            idle_timeout,
        );
    }
    Ok(())
}

/// Unbind the turn's requester from a Linear thread's proxy once the turn
/// ends, however it ends: every path that records a terminal execution calls
/// this. Everyone who comments on an issue shares its sandbox, so a process one
/// person's turn left running must not keep making proxied calls with that
/// person's credentials. Slack threads keep the binding: their requester is
/// already rebound per turn, and an unbind there would add a proxy round trip
/// to every turn. Rebinding to the conversation principal alone is a no-op
/// when no requester is bound. The unbind holds the thread's proxy-binding
/// lock, as a dispatch's resume and rebind and an idle pause do, so none of
/// them interleave across api-rs replicas: a turn that is already queued
/// keeps its binding, and a turn queued while the unbind runs rebinds after
/// it. A sandbox that is no longer running is left for resume to rebind.
///
/// A failed unbind retries with backoff. If every attempt fails, the binding
/// lasts until the thread's next turn rebinds the proxy or the idle pause
/// stops the sandbox's processes.
fn spawn_turn_requester_release(ctx: RuntimeContext, thread_key: ThreadKey) {
    if !unbinds_requester_at_turn_end(&thread_key) {
        return;
    }
    tokio::spawn(async move {
        let mut delays = REQUESTER_RELEASE_RETRY_DELAYS.iter();
        loop {
            let Err(error) = release_turn_requester(&ctx, &thread_key).await else {
                return;
            };
            let Some(delay) = delays.next() else {
                warn!(
                    component = COMPONENT_SESSION_RUNTIME,
                    event = "session_requester_release_failed",
                    thread_key = %thread_key,
                    %error,
                    "failed to unbind the turn requester from the sandbox proxy"
                );
                return;
            };
            info!(
                component = COMPONENT_SESSION_RUNTIME,
                event = "session_requester_release_retry",
                thread_key = %thread_key,
                %error,
                retry_in_ms = duration_millis_u64(*delay),
                "retrying the turn requester unbind"
            );
            sleep(*delay).await;
        }
    });
}

fn unbinds_requester_at_turn_end(thread_key: &ThreadKey) -> bool {
    thread_key.as_str().starts_with("linear:")
}

/// The thread's proxy-binding lock, for threads whose requester is unbound at
/// turn end; `None` elsewhere, where no unbind can interleave with a rebind.
async fn lock_proxy_binding_for_unbind(
    store: &PgSessionStore,
    thread_key: &ThreadKey,
) -> Result<Option<ProxyBindingLock>, SessionRuntimeError> {
    if !unbinds_requester_at_turn_end(thread_key) {
        return Ok(None);
    }
    Ok(Some(store.lock_proxy_binding(thread_key).await?))
}

async fn release_turn_requester(
    ctx: &RuntimeContext,
    thread_key: &ThreadKey,
) -> Result<(), SessionRuntimeError> {
    let _binding = ctx.store.lock_proxy_binding(thread_key).await?;
    let session = ctx.store.get_session(thread_key).await?;
    let (Some(principal_id), Some(sandbox_id)) = (
        session.iron_control_principal.as_deref(),
        session.sandbox_id.as_deref(),
    ) else {
        return Ok(());
    };
    if ctx
        .store
        .active_execution_for_thread(thread_key)
        .await?
        .is_some()
    {
        return Ok(());
    }
    let id = SandboxId::new(sandbox_id);
    // A paused or stopped sandbox has no process left to make proxied calls,
    // and repairing its proxy here would recreate one for it. Resume rebinds
    // the proxy before the next turn runs. Any other status, including one the
    // backend cannot read, may still have processes running, so it unbinds.
    match ctx.manager.status(&id).await {
        Ok(SandboxStatus::Suspended | SandboxStatus::Stopped | SandboxStatus::Gone)
        | Err(SandboxError::NotFound(_)) => return Ok(()),
        Ok(SandboxStatus::Running | SandboxStatus::Created | SandboxStatus::Unknown(_)) => {}
        Err(error) => return Err(SessionRuntimeError::Sandbox(error)),
    }
    ctx.manager
        .ensure_iron_control_proxy_resources(&id, principal_id, None, &session.proxy_labels)
        .await?;
    Ok(())
}

fn spawn_idle_pause(
    ctx: RuntimeContext,
    thread_key: ThreadKey,
    execution_id: String,
    sandbox_id: String,
    idle_timeout: Duration,
) {
    tokio::spawn(async move {
        sleep(idle_timeout).await;
        if let Err(error) = record_idle_pause(
            &ctx,
            &thread_key,
            &execution_id,
            &sandbox_id,
            Some(idle_timeout),
        )
        .await
        {
            warn!(%thread_key, %execution_id, %sandbox_id, %error, "idle pause task failed");
        }
    });
}

/// Pauses an idle session's sandbox and records why: its idle timeout, or an
/// operator request (`idle_timeout` is `None`). Returns whether it paused; a
/// sandbox that is no longer the session's, a newer or unfinished execution,
/// and an already-suspended sandbox are left alone.
async fn record_idle_pause(
    ctx: &RuntimeContext,
    thread_key: &ThreadKey,
    execution_id: &str,
    sandbox_id: &str,
    idle_timeout: Option<Duration>,
) -> Result<bool, SessionRuntimeError> {
    // Pausing tears down the sandbox's proxy, so it holds the thread's
    // proxy-binding lock as rebinds and unbinds do.
    let _binding = lock_proxy_binding_for_unbind(&ctx.store, thread_key).await?;
    let latest_execution = ctx.store.latest_execution_for_thread(thread_key).await?;
    let session = ctx.store.get_session(thread_key).await?;
    if !should_pause_idle_sandbox(
        &session,
        latest_execution.as_ref(),
        execution_id,
        sandbox_id,
    ) {
        return Ok(false);
    }

    let id = SandboxId::new(sandbox_id);
    match ctx.manager.status(&id).await {
        Ok(SandboxStatus::Suspended | SandboxStatus::Stopped | SandboxStatus::Gone) => {
            return Ok(false);
        }
        Ok(SandboxStatus::Running | SandboxStatus::Created) => {}
        Ok(SandboxStatus::Unknown(_)) => return Ok(false),
        Err(SandboxError::NotFound(_)) => return Ok(false),
        Err(error) => {
            record_idle_pause_failure(
                &ctx.store,
                thread_key,
                execution_id,
                sandbox_id,
                idle_timeout,
                &error.to_string(),
            )
            .await?;
            return Err(SessionRuntimeError::Sandbox(error));
        }
    }

    ctx.sandbox_pipes.remove(sandbox_id);
    match ctx.manager.pause(&id).await {
        Ok(()) => {
            ctx.store
                .append_event(
                    thread_key,
                    Some(execution_id),
                    "session.sandbox_paused",
                    pause_event_payload(thread_key, execution_id, sandbox_id, idle_timeout),
                )
                .await?;
        }
        Err(error) => {
            record_idle_pause_failure(
                &ctx.store,
                thread_key,
                execution_id,
                sandbox_id,
                idle_timeout,
                &error.to_string(),
            )
            .await?;
            return Err(SessionRuntimeError::Sandbox(error));
        }
    }
    Ok(true)
}

async fn record_idle_pause_failure(
    store: &PgSessionStore,
    thread_key: &ThreadKey,
    execution_id: &str,
    sandbox_id: &str,
    idle_timeout: Option<Duration>,
    error: &str,
) -> Result<(), SessionRuntimeError> {
    let mut payload = pause_event_payload(thread_key, execution_id, sandbox_id, idle_timeout);
    payload["error"] = json!(error);
    store
        .append_event(
            thread_key,
            Some(execution_id),
            "session.sandbox_pause_failed",
            payload,
        )
        .await?;
    Ok(())
}

fn pause_event_payload(
    thread_key: &ThreadKey,
    execution_id: &str,
    sandbox_id: &str,
    idle_timeout: Option<Duration>,
) -> Value {
    let mut payload = json!({
        "execution_id": execution_id,
        "thread_key": thread_key.as_str(),
        "sandbox_id": sandbox_id,
        "reason": if idle_timeout.is_some() { "idle_timeout" } else { "requested" },
    });
    if let Some(idle_timeout) = idle_timeout {
        payload["idle_timeout_ms"] = json!(duration_millis_u64(idle_timeout));
    }
    payload
}

fn should_pause_idle_sandbox(
    session: &Session,
    latest_execution: Option<&SessionExecution>,
    execution_id: &str,
    sandbox_id: &str,
) -> bool {
    if session.sandbox_id.as_deref() != Some(sandbox_id) {
        return false;
    }
    let Some(execution) = latest_execution else {
        return false;
    };
    if execution.execution_id != execution_id {
        return false;
    }
    matches!(
        execution.status,
        ExecutionStatus::Completed | ExecutionStatus::Failed | ExecutionStatus::Cancelled
    )
}

fn duration_millis_u64(duration: Duration) -> u64 {
    duration.as_millis().min(u128::from(u64::MAX)) as u64
}

fn clean_persona_id(value: &str) -> Option<&str> {
    let value = value.trim();
    if value.is_empty() { None } else { Some(value) }
}

fn resolve_persona_context(
    personas: Option<&PersonaRegistry>,
    persona_id: Option<&str>,
    defaulted: bool,
    capabilities: &SessionSandboxCapabilities,
) -> Result<Option<PersonaContext>, SessionRuntimeError> {
    let Some(persona_id) = persona_id else {
        return Ok(None);
    };
    let Some(registry) = personas else {
        return Err(SessionRuntimeError::BadRequest(format!(
            "persona {persona_id:?} was requested but no persona registry is configured"
        )));
    };
    registry
        .context_for_access(persona_id, defaulted, &capabilities.repo_cache)
        .map(Some)
        .map_err(SessionRuntimeError::BadRequest)
}

fn resolve_persona_selection(
    personas: Option<&PersonaRegistry>,
    requested_persona_id: Option<&str>,
    capabilities: &SessionSandboxCapabilities,
) -> Result<PersonaResolution, SessionRuntimeError> {
    let requested = requested_persona_id.and_then(clean_persona_id);
    let Some(registry) = personas else {
        return Ok(PersonaResolution {
            persona_id: None,
            context: None,
            unavailable_requested_persona_id: requested.map(str::to_owned),
        });
    };
    let (selected, unavailable_requested_persona_id) = match requested {
        Some(persona_id) if registry.get(persona_id).is_some() => (Some(persona_id), None),
        Some(persona_id) => (
            registry.default_persona_id_for_access(&capabilities.repo_cache),
            Some(persona_id.to_owned()),
        ),
        None => (
            registry.default_persona_id_for_access(&capabilities.repo_cache),
            None,
        ),
    };
    let defaulted = selected.is_some() && selected != requested;
    let context = resolve_persona_context(Some(registry), selected, defaulted, capabilities)?;
    Ok(PersonaResolution {
        persona_id: selected.map(str::to_owned),
        context,
        unavailable_requested_persona_id,
    })
}

fn resolve_session_harness<'a>(
    selection: &'a HarnessSelection,
    existing_harness: Option<&'a HarnessType>,
    pinned_harness: Option<&'a HarnessType>,
) -> &'a HarnessType {
    match selection {
        HarnessSelection::Explicit(requested) => requested,
        HarnessSelection::Default(fallback) => {
            existing_harness.or(pinned_harness).unwrap_or(fallback)
        }
    }
}

fn upsert_spec_env(spec: &mut SandboxSpec, name: &str, value: String) {
    if let Some(existing) = spec.env.iter_mut().find(|env| env.name == name) {
        existing.value = value;
    } else {
        spec.env
            .push(centaur_sandbox_core::EnvVar::new(name, value));
    }
}

fn sandbox_capabilities_match(
    existing: Option<&SessionSandboxCapabilities>,
    desired: &SessionSandboxCapabilities,
) -> bool {
    existing.map_or_else(
        || desired.is_default_enabled(),
        |existing| existing == desired,
    )
}

fn sandbox_repo_cache_access_from_principal(
    principal: &centaur_iron_control::Principal,
) -> SessionRepoCacheAccess {
    match principal
        .labels
        .get(SANDBOX_REPO_CACHE_LABEL)
        .map(|value| value.trim().to_ascii_lowercase())
    {
        Some(value) if value == "all" => SessionRepoCacheAccess::All,
        Some(value) if value == "public" => SessionRepoCacheAccess::Public,
        Some(_) => SessionRepoCacheAccess::None,
        None => SessionRepoCacheAccess::None,
    }
}

fn sandbox_capabilities_from_principal(
    principal: &centaur_iron_control::Principal,
) -> SessionSandboxCapabilities {
    SessionSandboxCapabilities {
        repo_cache: sandbox_repo_cache_access_from_principal(principal),
        observability_enabled: principal.sandbox_observability_enabled,
    }
}

fn union_sandbox_capabilities(
    primary: SessionSandboxCapabilities,
    fallback: SessionSandboxCapabilities,
) -> SessionSandboxCapabilities {
    let repo_cache = match (primary.repo_cache, fallback.repo_cache) {
        (SessionRepoCacheAccess::All, _) | (_, SessionRepoCacheAccess::All) => {
            SessionRepoCacheAccess::All
        }
        (SessionRepoCacheAccess::Public, _) | (_, SessionRepoCacheAccess::Public) => {
            SessionRepoCacheAccess::Public
        }
        (SessionRepoCacheAccess::None, SessionRepoCacheAccess::None) => {
            SessionRepoCacheAccess::None
        }
    };
    SessionSandboxCapabilities {
        repo_cache,
        observability_enabled: primary.observability_enabled || fallback.observability_enabled,
    }
}

fn apply_sandbox_capabilities(spec: &mut SandboxSpec, capabilities: &SessionSandboxCapabilities) {
    spec.capabilities = BackendSandboxCapabilities {
        repo_cache: match capabilities.repo_cache {
            SessionRepoCacheAccess::None => RepoCacheAccess::None,
            SessionRepoCacheAccess::Public => RepoCacheAccess::Public,
            SessionRepoCacheAccess::All => RepoCacheAccess::All,
        },
        observability_enabled: capabilities.observability_enabled,
    };
    upsert_spec_env(
        spec,
        "CENTAUR_SANDBOX_REPO_CACHE_ENABLED",
        capabilities.repo_cache_enabled().to_string(),
    );
    upsert_spec_env(
        spec,
        "CENTAUR_SANDBOX_REPO_CACHE_ACCESS",
        capabilities.repo_cache.as_str().to_owned(),
    );
    match capabilities.repo_cache {
        SessionRepoCacheAccess::None => {
            spec.mounts
                .retain(|mount| mount.target_path != SANDBOX_REPOS_MOUNT_PATH);
            remove_spec_env(spec, CENTAUR_SKILL_DIRS_ENV);
        }
        SessionRepoCacheAccess::Public => {
            scope_repo_cache_mounts_to_public(spec);
            scope_skill_dirs_to_public(spec);
        }
        SessionRepoCacheAccess::All => {
            remove_spec_env(spec, CENTAUR_PUBLIC_SKILL_DIRS_ENV);
        }
    }
    remove_spec_env(spec, CENTAUR_PUBLIC_SKILL_DIRS_ENV);
}

fn tool_host_tool_filter_from_spec(
    mut spec: SandboxSpec,
    capabilities: &SessionSandboxCapabilities,
) -> ToolHostToolFilter {
    apply_sandbox_capabilities(&mut spec, capabilities);
    ToolHostToolFilter {
        allowlist: spec
            .env
            .iter()
            .find(|env| env.name == "TOOL_ALLOWLIST")
            .map(|env| env.value.clone()),
        blocklist: spec
            .env
            .iter()
            .find(|env| env.name == "TOOL_BLOCKLIST")
            .map(|env| env.value.clone()),
    }
}

fn scope_repo_cache_mounts_to_public(spec: &mut SandboxSpec) {
    for mount in spec
        .mounts
        .iter_mut()
        .filter(|mount| mount.target_path == SANDBOX_REPOS_MOUNT_PATH)
    {
        match &mut mount.kind {
            centaur_sandbox_core::MountKind::Bind { source_path } => {
                *source_path = format!(
                    "{}/{}",
                    source_path.trim_end_matches('/'),
                    PUBLIC_REPO_CACHE_SUBPATH
                );
            }
            centaur_sandbox_core::MountKind::NamedVolume(_) => {
                mount.sub_path = Some(PUBLIC_REPO_CACHE_SUBPATH.to_owned());
            }
            centaur_sandbox_core::MountKind::EmptyDir => {}
        }
    }
}

fn scope_skill_dirs_to_public(spec: &mut SandboxSpec) {
    let public_skill_dirs = spec
        .env
        .iter()
        .find(|env| env.name == CENTAUR_PUBLIC_SKILL_DIRS_ENV)
        .map(|env| env.value.trim().to_owned())
        .filter(|value| !value.is_empty());
    match public_skill_dirs {
        Some(public_skill_dirs) => upsert_spec_env(spec, CENTAUR_SKILL_DIRS_ENV, public_skill_dirs),
        None => remove_spec_env(spec, CENTAUR_SKILL_DIRS_ENV),
    }
}

fn apply_persona_spec(mut spec: SandboxSpec, persona: Option<&PersonaContext>) -> SandboxSpec {
    let persona_prompt_path = format!("{SANDBOX_AGENT_HOME}/AGENTS_PERSONA.md");
    for name in [
        "AGENT_PERSONA",
        "CENTAUR_PERSONA_ID",
        "CENTAUR_PERSONA_PROMPT_HASH",
        "CENTAUR_PERSONA_SOURCE_PATH",
        "CENTAUR_PERSONA_SOURCE_REF",
    ] {
        remove_spec_env(&mut spec, name);
    }
    spec.files
        .retain(|file| file.target_path != persona_prompt_path);
    let Some(persona) = persona else {
        return spec;
    };
    upsert_spec_env(&mut spec, "AGENT_PERSONA", persona.persona_id.clone());
    upsert_spec_env(&mut spec, "CENTAUR_PERSONA_ID", persona.persona_id.clone());
    spec.files.push(SandboxFile::new(
        persona_prompt_path,
        persona.prompt.clone(),
    ));
    upsert_spec_env(
        &mut spec,
        "CENTAUR_PERSONA_PROMPT_HASH",
        persona.prompt_hash.clone(),
    );
    upsert_spec_env(
        &mut spec,
        "CENTAUR_PERSONA_SOURCE_PATH",
        persona.source_path.clone(),
    );
    if let Some(source_ref) = persona.source_ref.as_ref() {
        upsert_spec_env(&mut spec, "CENTAUR_PERSONA_SOURCE_REF", source_ref.clone());
    }
    spec
}

fn remove_spec_env(spec: &mut SandboxSpec, name: &str) {
    spec.env.retain(|env| env.name != name);
}

fn add_persona_metadata(metadata: &mut Value, context: &PersonaContext) {
    if let Value::Object(object) = metadata {
        object.insert("persona".to_owned(), json!(context));
    }
}

async fn record_finished_execution_metric(
    store: &PgSessionStore,
    thread_key: &ThreadKey,
    execution: &SessionExecution,
    status: &'static str,
    failure_class: Option<&'static str>,
) {
    let harness_label = match store.get_session(thread_key).await {
        Ok(session) => session.harness_type.to_string(),
        Err(error) => {
            warn!(%thread_key, %error, "failed to load session for execution metric labels");
            "unknown".to_owned()
        }
    };
    record_session_execution_finished(&harness_label, status, execution_duration(execution));
    if let Some(failure_class) = failure_class {
        record_session_failure(&harness_label, failure_class);
    }
}

fn execution_duration(execution: &SessionExecution) -> Option<Duration> {
    let started_at = execution.started_at.unwrap_or(execution.created_at);
    let completed_at = execution.completed_at?;
    (completed_at - started_at).try_into().ok()
}

fn runtime_error_failure_class(error: &SessionRuntimeError) -> &'static str {
    match error {
        SessionRuntimeError::BadRequest(_) => "bad_request",
        SessionRuntimeError::ShuttingDown => "shutting_down",
        SessionRuntimeError::Store(_) => "store",
        SessionRuntimeError::Sandbox(SandboxError::NotFound(_)) => "sandbox_not_found",
        SessionRuntimeError::Sandbox(SandboxError::Unsupported { .. }) => "sandbox_unsupported",
        SessionRuntimeError::Sandbox(SandboxError::NotReady(_)) => "sandbox_not_ready",
        SessionRuntimeError::Sandbox(SandboxError::Io { .. }) => "sandbox_io",
        SessionRuntimeError::Sandbox(SandboxError::Backend { .. }) => "sandbox_backend",
        SessionRuntimeError::Sandbox(SandboxError::InvalidSpec(_)) => "sandbox_invalid_spec",
        SessionRuntimeError::IronControl(_) => "iron_control",
        SessionRuntimeError::Brain(_) => "brain",
        SessionRuntimeError::CapacityExceeded { .. } => "capacity",
        SessionRuntimeError::SystemPrompt(_) => "system_prompt",
    }
}

fn terminal_failure_class(error: &str) -> &'static str {
    let error = error.to_ascii_lowercase();
    // Capacity deaths are checked first because they arrive wrapped in the
    // generic stdout-closed message and would otherwise read as `sandbox_io`.
    // They are worth their own class: raising a memory limit and relieving node
    // pressure are different actions, and neither is a harness problem.
    if error.contains("oomkilled") {
        return "oom";
    }
    if error.contains("evicted") {
        return "evicted";
    }
    if error.contains("max_duration") || error.contains("timeout") || error.contains("timed out") {
        return "timeout";
    }
    if error.contains("execution orphaned") {
        return "orphaned";
    }
    if error.contains("sandbox stdout") || error.contains("stdout closed") {
        return "sandbox_io";
    }
    "harness"
}

/// The detail recorded when a sandbox can no longer serve io.
///
/// The backend's termination reason is appended when it has one. Without it
/// every death reads as the same "no longer accepts io" string, and an
/// OOMKilled turn is indistinguishable from a harness fault unless someone
/// reads pod status before the kubelet collects the pod.
fn sandbox_dead_detail(status: &SandboxStatus, reason: Option<&str>) -> String {
    match reason {
        Some(reason) => {
            format!("sandbox no longer accepts io (status {status:?}, reason {reason})")
        }
        None => format!("sandbox no longer accepts io (status {status:?})"),
    }
}

fn should_attach_session_pipe(status: &SandboxStatus) -> bool {
    status.can_open_io()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ExistingSandboxAction {
    Reuse,
    ResumeOrReplace,
    Replace,
}

fn existing_sandbox_action(status: &SandboxStatus) -> ExistingSandboxAction {
    match status {
        SandboxStatus::Running => ExistingSandboxAction::Reuse,
        SandboxStatus::Created | SandboxStatus::Suspended => ExistingSandboxAction::ResumeOrReplace,
        SandboxStatus::Stopped | SandboxStatus::Gone | SandboxStatus::Unknown(_) => {
            ExistingSandboxAction::Replace
        }
    }
}

fn is_event_stream_attach_race(error: &SessionRuntimeError) -> bool {
    matches!(
        error,
        SessionRuntimeError::Sandbox(SandboxError::NotReady(_))
    )
}

fn terminal_output(value: &Value, prior_final_answer_text: &str) -> Option<TerminalOutput> {
    let method = value.get("method").and_then(Value::as_str);
    let event_type = value.get("type").and_then(Value::as_str);

    if matches!(method, Some("error" | "turn/failed"))
        || matches!(event_type, Some("error" | "turn.failed"))
    {
        // Codex emits intermediate `error` notifications with willRetry=true
        // while reconnecting a dropped model stream. Those are not terminal.
        if error_notification_will_retry(value) && matches!(method.or(event_type), Some("error")) {
            return None;
        }
        return Some(TerminalOutput::Failed {
            error: terminal_error_text(value),
        });
    }

    if method == Some("turn/completed") {
        return Some(completed_turn_terminal_output(
            value,
            prior_final_answer_text,
        ));
    }

    match event_type {
        Some("turn.completed") => Some(completed_turn_terminal_output(
            value,
            prior_final_answer_text,
        )),
        Some("turn.done") => Some(completed_terminal_output(value, "turn_done")),
        Some("result") => {
            if result_is_failure(value) {
                Some(TerminalOutput::Failed {
                    error: terminal_error_text(value),
                })
            } else {
                Some(completed_terminal_output(value, "result"))
            }
        }
        _ => None,
    }
}

fn completed_turn_terminal_output(value: &Value, prior_final_answer_text: &str) -> TerminalOutput {
    match turn_completion_status(value).as_deref() {
        Some("completed" | "succeeded" | "success") | None => {
            completed_terminal_output_with_fallback(
                value,
                "turn_completed",
                prior_final_answer_text,
            )
        }
        Some("interrupted") => TerminalOutput::Cancelled {
            reason: "turn_interrupted",
        },
        Some(_status) if !prior_final_answer_text.trim().is_empty() => {
            completed_terminal_output_with_fallback(
                value,
                "turn_completed",
                prior_final_answer_text,
            )
        }
        Some(status) => TerminalOutput::Failed {
            error: format!("turn completed with status {status} before final answer"),
        },
    }
}

fn completed_terminal_output(value: &Value, reason: &'static str) -> TerminalOutput {
    completed_terminal_output_with_fallback(value, reason, "")
}

fn completed_terminal_output_with_fallback(
    value: &Value,
    reason: &'static str,
    fallback_text: &str,
) -> TerminalOutput {
    let result_text = terminal_payload_text(value).trim().to_owned();
    let result_text = if result_text.is_empty() {
        fallback_text.trim().to_owned()
    } else {
        result_text
    };
    TerminalOutput::Completed {
        reason,
        result_text: (!result_text.is_empty()).then_some(result_text),
    }
}

fn turn_completion_status(value: &Value) -> Option<String> {
    [
        &["turn", "status"][..],
        &["params", "turn", "status"][..],
        &["status"][..],
        &["params", "status"][..],
    ]
    .into_iter()
    .filter_map(|path| string_at_path(value, path))
    .next()
}

enum FinalAnswerTextUpdate {
    Append(String),
    Replace(String),
}

/// Final-answer text folded from one execution's output lines. Item-protocol
/// deltas carry no phase, so the deltas of an agent message that completes as
/// commentary are removed again.
#[derive(Default)]
struct FinalAnswerText {
    text: String,
    /// The byte range of `text` each agent message appended since the last
    /// canonical replacement, in order.
    runs: Vec<(Option<String>, Range<usize>)>,
}

impl FinalAnswerText {
    fn observe(&mut self, value: &Value) {
        match output_line_final_answer_text(value) {
            Some(FinalAnswerTextUpdate::Append(delta)) => {
                let item_id = item_ids(value).into_iter().next();
                let start = self.text.len();
                self.text.push_str(&delta);
                match self.runs.last_mut() {
                    Some((run_item_id, run)) if *run_item_id == item_id => {
                        run.end = self.text.len()
                    }
                    _ => self.runs.push((item_id, start..self.text.len())),
                }
            }
            Some(FinalAnswerTextUpdate::Replace(canonical)) => {
                self.text = canonical;
                self.runs.clear();
            }
            None => {
                if let Some(item) = completed_agent_message(value)
                    && item.get("phase").and_then(Value::as_str) == Some("commentary")
                {
                    let commentary_ids = item_ids(value);
                    let mut removed = 0;
                    self.runs.retain_mut(|(item_id, run)| {
                        *run = run.start - removed..run.end - removed;
                        let commentary = item_id
                            .as_ref()
                            .is_some_and(|item_id| commentary_ids.contains(item_id));
                        if commentary {
                            self.text.drain(run.clone());
                            removed += run.len();
                        }
                        !commentary
                    });
                }
            }
        }
    }
}

fn output_line_final_answer_text(value: &Value) -> Option<FinalAnswerTextUpdate> {
    let method = value.get("method").and_then(Value::as_str);
    let event_type = value.get("type").and_then(Value::as_str);
    if matches!(method, Some("item/agentMessage/delta"))
        || matches!(event_type, Some("item.agentMessage.delta"))
    {
        let text = terminal_payload_text(value).trim().to_owned();
        return (!text.is_empty()).then_some(FinalAnswerTextUpdate::Append(text));
    }
    if event_type == Some("assistant") {
        let text = terminal_payload_text(value).trim().to_owned();
        return (!text.is_empty()).then_some(FinalAnswerTextUpdate::Replace(text));
    }
    if let Some(item) = completed_agent_message(value)
        && matches!(
            item.get("phase").and_then(Value::as_str),
            Some("final_answer" | "answer") | None
        )
    {
        let text = terminal_payload_text(item).trim().to_owned();
        return (!text.is_empty()).then_some(FinalAnswerTextUpdate::Replace(text));
    }
    None
}

fn completed_agent_message(value: &Value) -> Option<&Value> {
    let method = value.get("method").and_then(Value::as_str);
    let event_type = value.get("type").and_then(Value::as_str);
    if method != Some("item/completed") && event_type != Some("item.completed") {
        return None;
    }
    let item = value
        .get("item")
        .or_else(|| value.get("params").and_then(|params| params.get("item")))?;
    matches!(
        item.get("type").and_then(Value::as_str),
        Some("agentMessage" | "agent_message")
    )
    .then_some(item)
}

fn turn_ids(value: &Value) -> Vec<String> {
    [
        &["turn_id"][..],
        &["turnId"][..],
        &["turn", "id"][..],
        &["params", "turnId"][..],
        &["params", "turn", "id"][..],
    ]
    .into_iter()
    .filter_map(|path| string_at_path(value, path))
    .collect()
}

fn item_ids(value: &Value) -> Vec<String> {
    [
        &["item_id"][..],
        &["itemId"][..],
        &["item", "id"][..],
        &["params", "itemId"][..],
        &["params", "item", "id"][..],
    ]
    .into_iter()
    .filter_map(|path| string_at_path(value, path))
    .collect()
}

fn string_at_path(value: &Value, path: &[&str]) -> Option<String> {
    let mut current = value;
    for key in path {
        current = current.get(*key)?;
    }
    let text = current.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn result_is_failure(value: &Value) -> bool {
    matches!(
        value.get("subtype").and_then(Value::as_str),
        Some("error" | "failure" | "failed")
    )
}

fn error_notification_will_retry(value: &Value) -> bool {
    matches!(
        value
            .pointer("/params/willRetry")
            .or_else(|| value.get("willRetry"))
            .and_then(Value::as_bool),
        Some(true)
    )
}

fn nested_codex_error_text(value: &Value) -> Option<String> {
    let error = value
        .pointer("/params/error")
        .or_else(|| value.get("error"))?;
    if !error.is_object() {
        return None;
    }
    let message = error.get("message").and_then(Value::as_str).unwrap_or("");
    let details = error
        .get("additionalDetails")
        .and_then(Value::as_str)
        .unwrap_or("");
    let text = match (message.is_empty(), details.is_empty()) {
        (false, false) if !message.contains(details) => format!("{message}: {details}"),
        (false, _) => message.to_owned(),
        (true, false) => details.to_owned(),
        (true, true) => return None,
    };
    Some(text)
}

fn terminal_error_text(value: &Value) -> String {
    for key in ["error", "message", "result", "text"] {
        if let Some(text) = value.get(key).and_then(Value::as_str)
            && !text.trim().is_empty()
        {
            return text.trim().to_owned();
        }
    }
    if let Some(text) = nested_codex_error_text(value) {
        return text;
    }
    terminal_payload_text(value)
        .trim()
        .to_owned()
        .if_empty("terminal harness output reported failure")
}

fn terminal_payload_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(values) => values
            .iter()
            .map(terminal_payload_text)
            .find(|text| !text.trim().is_empty())
            .unwrap_or_default(),
        Value::Object(object) => {
            for key in [
                "result",
                "result_text",
                "text",
                "final_text",
                "message",
                "delta",
                "content",
                "params",
                "payload",
            ] {
                if let Some(text) = object.get(key).map(terminal_payload_text)
                    && !text.trim().is_empty()
                {
                    return text;
                }
            }
            String::new()
        }
        _ => String::new(),
    }
}

trait StringExt {
    fn if_empty(self, fallback: &str) -> String;
}

impl StringExt for String {
    fn if_empty(self, fallback: &str) -> String {
        if self.is_empty() {
            fallback.to_owned()
        } else {
            self
        }
    }
}

async fn drain_stderr(mut stderr: SandboxRead) -> Result<(), SessionRuntimeError> {
    io::copy(&mut stderr, &mut io::sink())
        .await
        .map_err(|err| {
            SessionRuntimeError::Sandbox(SandboxError::io_source("drain stderr", err))
        })?;
    Ok(())
}

async fn write_input_lines(
    pipe: &SessionPipe,
    input_lines: &[String],
    thread_key: &ThreadKey,
    execution_id: &str,
    sandbox_id: Option<&str>,
) -> Result<(), SessionRuntimeError> {
    let sandbox_id = sandbox_id.unwrap_or("");
    let span = info_span!(
        "centaur.api_rs.sandbox.write_input",
        component = COMPONENT_SESSION_RUNTIME,
        event = "sandbox_write_input",
        "centaur.thread_key" = thread_key.as_str(),
        "centaur.execution_id" = execution_id,
        "centaur.sandbox_id" = sandbox_id,
        thread_key = %thread_key,
        execution_id,
        sandbox_id,
        input_line_count = input_lines.len(),
    );
    async {
        let mut stdin = pipe.stdin.lock().await;
        for line in input_lines {
            stdin.send(line).await.map_err(codec_error_to_runtime)?;
        }
        info!(
            component = COMPONENT_SESSION_RUNTIME,
            event = "sandbox_write_input_completed",
            thread_key = %thread_key,
            execution_id,
            sandbox_id,
            input_line_count = input_lines.len(),
            "sandbox input written"
        );
        Ok(())
    }
    .instrument(span)
    .await
}

const EXECUTION_TRACEPARENT_METADATA_KEY: &str = "centaur.traceparent";

/// Execution trace identity injected into sandbox stdin lines so harness spans
/// join the durable execution trace. The traceparent is persisted before input
/// delivery and can therefore be reused by steering and restart recovery.
#[derive(Clone, Debug)]
struct SessionTraceContext {
    traceparent: Option<String>,
    execution_id: Option<String>,
}

impl SessionTraceContext {
    #[cfg(test)]
    fn new(execution_span: Option<&Span>, persisted_traceparent: Option<String>) -> Self {
        Self::for_execution(execution_span, persisted_traceparent, None)
    }

    fn for_execution(
        execution_span: Option<&Span>,
        persisted_traceparent: Option<String>,
        execution_id: Option<&str>,
    ) -> Self {
        Self {
            traceparent: execution_span
                .and_then(centaur_telemetry::traceparent_for_span)
                .or(persisted_traceparent),
            execution_id: execution_id.map(ToOwned::to_owned),
        }
    }
}

fn execution_traceparent(execution: &SessionExecution) -> Option<&str> {
    execution
        .metadata
        .get(EXECUTION_TRACEPARENT_METADATA_KEY)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn finish_execution_trace_span(span: &Span, status: &str) {
    span.record(
        "lmnr.span.output",
        serde_json::json!({ "status": status }).to_string(),
    );
    span.record(
        "otel.status_code",
        if status == "failed" { "ERROR" } else { "OK" },
    );
}

/// Pins every user turn to the persona's model. The pin overrides a
/// requested model and drops a requested provider, which may not serve it.
/// A reasoning effort chosen for a different requested model is dropped too,
/// so the pinned model runs its default effort instead of rejecting the turn.
fn input_lines_with_persona_model(input_lines: Vec<String>, model: &str) -> Vec<String> {
    input_lines
        .into_iter()
        .map(|line| input_line_with_pins(line, Some(model), None, true))
        .collect()
}

/// Pins a user turn's model and/or thinking level (reasoning effort).
fn input_line_with_pins(
    line: String,
    model: Option<&str>,
    thinking: Option<&str>,
    override_existing: bool,
) -> String {
    if model.is_none() && thinking.is_none() {
        return line;
    }
    let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(&line) else {
        return line;
    };
    if map.get("type").and_then(Value::as_str) != Some("user") {
        return line;
    }
    let caller_model = map
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_owned);
    let caller_reasoning = map
        .get("reasoning")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .is_some();

    if let Some(model) = model
        && (override_existing || caller_model.is_none())
    {
        if caller_model.as_deref().is_some_and(|m| m != model) {
            map.remove("reasoning");
        }
        map.insert("model".to_owned(), json!(model));
        map.remove("provider");
    }
    if let Some(thinking) = thinking
        && (override_existing || (!caller_reasoning && caller_model.is_none()))
    {
        map.insert("reasoning".to_owned(), json!(thinking));
    }
    Value::Object(map).to_string()
}

fn input_lines_with_session_context(
    thread_key: &ThreadKey,
    trace: &SessionTraceContext,
    input_lines: &[String],
) -> Vec<String> {
    input_lines
        .iter()
        .map(|line| input_line_with_session_context(thread_key, trace, line))
        .collect()
}

fn input_line_with_session_context(
    thread_key: &ThreadKey,
    trace: &SessionTraceContext,
    line: &str,
) -> String {
    let Ok(mut value) = serde_json::from_str::<Value>(line) else {
        return line.to_owned();
    };
    let Value::Object(map) = &mut value else {
        return line.to_owned();
    };
    map.entry("thread_key")
        .or_insert_with(|| Value::String(thread_key.as_str().to_owned()));
    // `traceparent` is the sole execution trace authority. A legacy or
    // caller-supplied trace_id must not split harness spans into another trace.
    map.remove("trace_id");
    if let Some(traceparent) = &trace.traceparent {
        map.entry("traceparent")
            .or_insert_with(|| Value::String(traceparent.clone()));
    }
    if let Some(execution_id) = trace.execution_id.as_deref() {
        let trace_metadata = map
            .entry("trace_metadata")
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if let Value::Object(metadata) = trace_metadata {
            metadata
                .entry("execution_id")
                .or_insert_with(|| Value::String(execution_id.to_owned()));
        }
    }
    if let Some(destination) = thread_key.chat_destination() {
        prepend_user_note(map, destination.context_line());
    }
    merge_session_context(map, session_context_for_thread(thread_key));
    serde_json::to_string(&value).unwrap_or_else(|_| line.to_owned())
}

/// The requester note for a Linear turn run as the linked Console user. It
/// mirrors slackbotv2's `# Requester Context` block, so the system prompt's
/// rule to copy its `Prompted by:` line applies to Linear turns too.
fn linked_requester_note(attribution: &LinkedRequesterAttribution) -> String {
    let mut lines = vec![
        "# Requester Context".to_owned(),
        String::new(),
        "The Linear user who prompted this turn linked their account in Console. \
         This turn runs with their credentials."
            .to_owned(),
        format!("- Name: {}", attribution.name),
    ];
    match attribution.github_login.as_deref() {
        Some(login) => lines.extend([
            format!("- GitHub handle: @{login}"),
            "- GitHub handle source: the requester's Console GitHub connection".to_owned(),
            "- GitHub handle verified: yes".to_owned(),
            String::new(),
            "## GitHub PR Attribution".to_owned(),
            String::new(),
            format!(
                "- If you create a GitHub PR for this Linear request, the PR body MUST contain \
                 this standalone line: `Prompted by: @{login}`"
            ),
            format!("- Assign the PR to the requester when possible: `{login}`"),
        ]),
        None => lines.extend([
            "- GitHub handle: unavailable".to_owned(),
            "- GitHub handle verified: no".to_owned(),
            String::new(),
            "## GitHub PR Attribution".to_owned(),
            String::new(),
            format!(
                "- If you create a GitHub PR for this Linear request, the PR body MUST contain \
                 this standalone line: `Prompted by: {}`",
                attribution.name
            ),
            "- Do not infer a GitHub username from the requester's name or email.".to_owned(),
        ]),
    }
    lines.join("\n")
}

/// Prepend `note` to every user turn in `lines`; other lines pass through.
fn input_lines_with_user_note(lines: Vec<String>, note: &str) -> Vec<String> {
    lines
        .into_iter()
        .map(|line| {
            let Ok(mut value) = serde_json::from_str::<Value>(&line) else {
                return line;
            };
            let Value::Object(map) = &mut value else {
                return line;
            };
            prepend_user_note(map, note.to_owned());
            serde_json::to_string(&value).unwrap_or(line)
        })
        .collect()
}

/// Prepend a terse note to a user turn's content.
///
/// The static system prompt is shared by every sandbox, so per-turn notes are
/// the agent's authoritative signal for where its reply lands (the chat
/// surface). Notes are added only to `user`
/// turns whose content is an array of message parts; every other shape is left
/// untouched.
fn prepend_user_note(map: &mut serde_json::Map<String, Value>, note: String) {
    if map.get("type").and_then(Value::as_str) != Some("user") {
        return;
    }
    let Some(Value::Array(content)) = map.get_mut("message").and_then(|m| m.get_mut("content"))
    else {
        return;
    };
    content.insert(0, json!({ "type": "text", "text": note }));
}

fn merge_session_context(
    map: &mut serde_json::Map<String, Value>,
    context: Option<serde_json::Map<String, Value>>,
) {
    let Some(context) = context else {
        return;
    };
    let entry = map
        .entry("session_context")
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    let Value::Object(existing) = entry else {
        return;
    };
    for (key, value) in context {
        existing.entry(key).or_insert(value);
    }
}

/// Build the structured per-turn session context for a thread, mirroring the
/// `/api/session` response shape (`{ platform, <slack|discord|linear|github>: { .. } }`).
///
/// Resolved from the same [`ChatDestination`] the session-context route uses, so
/// the structured context the agent sees in its input is consistent with what
/// tools read back from the API. Returns `None` for non-platform threads (e.g.
/// `api:` keys), which carry no chat destination and get no `session_context`.
fn session_context_for_thread(thread_key: &ThreadKey) -> Option<serde_json::Map<String, Value>> {
    let destination = thread_key.chat_destination()?;
    let mut context = serde_json::Map::new();
    context.insert(
        "platform".to_owned(),
        Value::String(destination.platform().to_owned()),
    );
    let (platform_key, block) = match destination {
        ChatDestination::Slack {
            channel_id,
            thread_ts,
        } => {
            let mut slack = serde_json::Map::new();
            slack.insert("channel_id".to_owned(), Value::String(channel_id));
            slack.insert("thread_ts".to_owned(), Value::String(thread_ts));
            ("slack", slack)
        }
        ChatDestination::Discord {
            guild_id,
            channel_id,
            thread_id,
        } => {
            let mut discord = serde_json::Map::new();
            discord.insert("guild_id".to_owned(), Value::String(guild_id));
            discord.insert("channel_id".to_owned(), Value::String(channel_id));
            if let Some(thread_id) = thread_id {
                discord.insert("thread_id".to_owned(), Value::String(thread_id));
            }
            ("discord", discord)
        }
        ChatDestination::Linear {
            issue_id,
            comment_id,
            agent_session_id,
        } => {
            let mut linear = serde_json::Map::new();
            linear.insert("issue_id".to_owned(), Value::String(issue_id));
            if let Some(comment_id) = comment_id {
                linear.insert("comment_id".to_owned(), Value::String(comment_id));
            }
            if let Some(agent_session_id) = agent_session_id {
                linear.insert(
                    "agent_session_id".to_owned(),
                    Value::String(agent_session_id),
                );
            }
            ("linear", linear)
        }
        ChatDestination::Github {
            owner,
            repo,
            number,
            kind,
            review_comment_id,
        } => {
            let mut github = serde_json::Map::new();
            github.insert("owner".to_owned(), Value::String(owner));
            github.insert("repo".to_owned(), Value::String(repo));
            github.insert("number".to_owned(), Value::Number(number.into()));
            github.insert("kind".to_owned(), Value::String(kind.as_str().to_owned()));
            if let Some(review_comment_id) = review_comment_id {
                github.insert(
                    "review_comment_id".to_owned(),
                    Value::Number(review_comment_id.into()),
                );
            }
            ("github", github)
        }
    };
    context.insert(platform_key.to_owned(), Value::Object(block));
    Some(context)
}

fn steering_input_lines(
    thread_key: &ThreadKey,
    messages: &[SessionMessageInput],
    message_ids: &[String],
) -> Vec<String> {
    messages
        .iter()
        .zip(message_ids)
        .filter_map(|(message, message_id)| steering_input_line(thread_key, message, message_id))
        .collect()
}

fn steering_input_line(
    thread_key: &ThreadKey,
    message: &SessionMessageInput,
    message_id: &str,
) -> Option<String> {
    if message.role != MessageRole::User {
        return None;
    }
    serde_json::to_string(&json!({
        "type": "user",
        "thread_key": thread_key.as_str(),
        "trace_metadata": {
            "source": "session.append_messages",
            "action": "steer_active_execution",
            "message_id": message_id,
            "metadata": message.metadata.clone(),
        },
        // The harness names the steer's userMessage item with it, tying the
        // item in the execution's output to the session message.
        "client_user_message_id": message_id,
        "message": {
            "role": message.role.as_ref(),
            "content": message.parts.clone(),
        },
    }))
    .ok()
}

fn interrupt_input_line(thread_key: &ThreadKey, reason: &str) -> String {
    serde_json::to_string(&json!({
        "type": "interrupt",
        "thread_key": thread_key.as_str(),
        "trace_metadata": {
            "source": "session.interrupt_active_execution",
            "action": "interrupt_active_execution",
            "reason": reason,
        },
    }))
    .expect("interrupt input line serializes")
}

async fn append_output_line(
    ctx: &RuntimeContext,
    thread_key: &ThreadKey,
    execution_id: &str,
    line: &str,
) -> Result<Option<SessionEvent>, SessionRuntimeError> {
    let safe_line = redact_sensitive_text(line);
    let event = ctx
        .store
        .append_event_if_stdout_owner(
            thread_key,
            execution_id,
            &ctx.stdout_owner_id,
            STDOUT_OWNER_LEASE,
            SESSION_OUTPUT_LINE_EVENT,
            Value::String(safe_line),
        )
        .await?;
    Ok(event)
}

fn redact_sensitive_text(input: &str) -> String {
    let bearer_redacted = redact_bearer_tokens(input);
    let env_redacted = redact_sensitive_env_assignments(&bearer_redacted);
    redact_prefixed_tokens(&env_redacted)
}

fn redact_bearer_tokens(input: &str) -> String {
    const BEARER: &str = "bearer ";
    let lower = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut index = 0;

    while let Some(relative) = lower[index..].find(BEARER) {
        let start = index + relative;
        let token_start = start + BEARER.len();
        let token_end = consume_sensitive_token(input, token_start);
        out.push_str(&input[index..token_start]);
        if token_end > token_start {
            out.push_str("[REDACTED_TOKEN]");
            index = token_end;
        } else {
            index = token_start;
        }
    }

    out.push_str(&input[index..]);
    out
}

fn redact_sensitive_env_assignments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut index = 0;

    while let Some(relative) = input[index..].find('=') {
        let equals = index + relative;
        let key_start = env_key_start(input, equals);
        let key = &input[key_start..equals];
        out.push_str(&input[index..=equals]);
        if is_sensitive_env_key(key) {
            let token_start = equals + 1;
            let token_end = consume_sensitive_token(input, token_start);
            if token_end > token_start {
                out.push_str("[REDACTED_TOKEN]");
                index = token_end;
                continue;
            }
        }
        index = equals + 1;
    }

    out.push_str(&input[index..]);
    out
}

fn redact_prefixed_tokens(input: &str) -> String {
    const PREFIXES: &[&str] = &[
        "sbx1.",
        "xoxa-",
        "xoxb-",
        "xoxp-",
        "xoxr-",
        "xoxs-",
        "sk-ant-",
        "sk-",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
    ];

    let mut out = String::with_capacity(input.len());
    let mut index = 0;
    while index < input.len() {
        if let Some(prefix) = PREFIXES
            .iter()
            .find(|prefix| should_redact_prefixed_token(input, index, prefix))
        {
            let token_end = consume_sensitive_token(input, index + prefix.len());
            out.push_str("[REDACTED_TOKEN]");
            index = token_end;
            continue;
        }

        let ch = input[index..].chars().next().expect("valid char boundary");
        out.push(ch);
        index += ch.len_utf8();
    }

    out
}

fn should_redact_prefixed_token(input: &str, index: usize, prefix: &str) -> bool {
    if !input[index..].starts_with(prefix) || !has_token_boundary_before(input, index) {
        return false;
    }

    let token_start = index + prefix.len();
    let token_end = consume_sensitive_token(input, token_start);
    if token_end == token_start {
        return false;
    }

    if prefix.starts_with("sk-") {
        return token_end.saturating_sub(token_start) >= 16;
    }

    true
}

fn has_token_boundary_before(input: &str, index: usize) -> bool {
    if index == 0 {
        return true;
    }

    input[..index]
        .chars()
        .next_back()
        .is_none_or(|ch| !is_sensitive_token_char(ch))
}

fn consume_sensitive_token(input: &str, start: usize) -> usize {
    let mut end = start;
    for (relative, ch) in input[start..].char_indices() {
        if !is_sensitive_token_char(ch) {
            break;
        }
        end = start + relative + ch.len_utf8();
    }
    end
}

fn is_sensitive_token_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '=' | '+' | '/' | '.' | ':')
}

fn env_key_start(input: &str, equals: usize) -> usize {
    let mut start = equals;
    for (index, ch) in input[..equals].char_indices().rev() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-') {
            start = index;
        } else {
            break;
        }
    }
    start
}

fn is_sensitive_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    upper.contains("API_KEY")
        || upper.contains("TOKEN")
        || upper.contains("SECRET")
        || upper.contains("PASSWORD")
}

async fn execution_still_active(
    store: &PgSessionStore,
    thread_key: &ThreadKey,
    execution_id: &str,
) -> bool {
    matches!(
        store.active_execution_for_thread(thread_key).await,
        Ok(Some(execution)) if execution.execution_id == execution_id
    )
}

fn is_transient_steering_startup_error(error: &SessionRuntimeError) -> bool {
    matches!(
        error,
        SessionRuntimeError::Sandbox(SandboxError::NotFound(_))
            | SessionRuntimeError::Sandbox(SandboxError::NotReady(_))
    )
}

fn harness_thread_id_from_output_line(line: &str) -> Option<String> {
    let value: Value = serde_json::from_str(line).ok()?;
    let event_type = value.get("type").and_then(Value::as_str);
    if event_type != Some("thread.started") {
        return None;
    }
    value
        .get("thread_id")
        .or_else(|| value.get("threadId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|thread_id| !thread_id.is_empty())
        .map(ToOwned::to_owned)
}

fn validate_input_lines(lines: &[String]) -> Result<(), SessionRuntimeError> {
    for (index, line) in lines.iter().enumerate() {
        if line.contains('\n') || line.contains('\r') {
            return Err(SessionRuntimeError::BadRequest(format!(
                "input_lines[{index}] must be one line"
            )));
        }
    }
    Ok(())
}

fn stdout_pump_error_message(error: &LinesCodecError) -> String {
    match error {
        LinesCodecError::MaxLineLengthExceeded => {
            "sandbox stdout line exceeded codec maximum length".to_owned()
        }
        LinesCodecError::Io(error) => format!("sandbox stdout I/O failed: {error}"),
    }
}

fn codec_error_to_runtime(error: LinesCodecError) -> SessionRuntimeError {
    let context = error.to_string();
    SessionRuntimeError::Sandbox(SandboxError::Io {
        context,
        source: Some(Box::new(error)),
    })
}

fn duration_options(
    idle_timeout_ms: Option<u64>,
    max_duration_ms: Option<u64>,
) -> Result<(Option<Duration>, Option<Duration>), SessionRuntimeError> {
    let idle_timeout = idle_timeout_ms.map(nonzero_duration_millis).transpose()?;
    let max_duration = max_duration_ms.map(nonzero_duration_millis).transpose()?;

    if let (Some(idle_timeout), Some(max_duration)) = (idle_timeout, max_duration)
        && idle_timeout > max_duration
    {
        return Err(SessionRuntimeError::BadRequest(
            "idle_timeout_ms must be less than or equal to max_duration_ms".to_owned(),
        ));
    }

    Ok((idle_timeout, max_duration))
}

fn nonzero_duration_millis(value: u64) -> Result<Duration, SessionRuntimeError> {
    if value == 0 {
        return Err(SessionRuntimeError::BadRequest(
            "duration values must be greater than zero".to_owned(),
        ));
    }
    Ok(Duration::from_millis(value))
}

/// Executions created by the removed MCP v1 tool host are marked with
/// `mcp_tool_host_call` metadata.
fn is_legacy_mcp_tool_host_execution(execution: &SessionExecution) -> bool {
    execution
        .metadata
        .get("mcp_tool_host_call")
        .and_then(Value::as_bool)
        == Some(true)
}

/// The system prompt section listing Console skills, one line each; `None`
/// when there are none.
fn prompt_skills_section(skills: &[PromptSkill]) -> Option<String> {
    if skills.is_empty() {
        return None;
    }
    let mut section = format!(
        "[Console skills]\n|When a task matches one of these skills, read it with \
         `tools.{SKILLS_CONNECTOR}.read({{ identifier: \"<name>\" }})` and follow it before acting."
    );
    for skill in skills {
        // One line per skill, whatever the description holds.
        let description = skill.description.split_whitespace().collect::<Vec<_>>();
        section.push_str(&format!("\n- {}: {}", skill.name, description.join(" ")));
    }
    Some(section)
}

/// The deployment tool filter as a Code Mode policy: comma-separated lists,
/// where unset or empty means no restriction.
fn codemode_tool_policy(filter: &ToolHostToolFilter) -> ToolPolicy {
    fn split(raw: Option<&str>) -> Option<Vec<String>> {
        let entries = raw?
            .split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .map(str::to_owned)
            .collect::<std::collections::BTreeSet<_>>();
        (!entries.is_empty()).then(|| entries.into_iter().collect())
    }
    ToolPolicy {
        allowlist: split(filter.allowlist.as_deref()),
        blocklist: split(filter.blocklist.as_deref()),
    }
}

fn unix_now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or_default()
}

pub fn tool_host_thread_key(principal_id: &str) -> Result<ThreadKey, SessionRuntimeError> {
    ThreadKey::parse(format!("mcp:{}", principal_id.trim()))
        .map_err(|error| SessionRuntimeError::BadRequest(error.to_string()))
}

fn proxy_labels_from_session_metadata(
    thread_key: &ThreadKey,
    metadata: &Value,
) -> BTreeMap<String, String> {
    let mut labels = BTreeMap::new();
    insert_metadata_string_label(
        &mut labels,
        "centaur.slack_user_id",
        metadata.get("slack_user_id"),
    );
    insert_metadata_string_label(
        &mut labels,
        "centaur.slack_team_id",
        metadata.get("slack_team_id"),
    );
    insert_metadata_string_label(
        &mut labels,
        "centaur.slack_channel_id",
        metadata.get("slack_channel_id"),
    );
    if !labels.contains_key("centaur.slack_channel_id")
        && let Some(channel_id) = slack_conversation_id(thread_key)
    {
        labels.insert("centaur.slack_channel_id".to_owned(), channel_id.to_owned());
    }
    labels
}

fn insert_metadata_string_label(
    labels: &mut BTreeMap<String, String>,
    label: &str,
    value: Option<&Value>,
) {
    let Some(value) = value.and_then(Value::as_str).map(str::trim) else {
        return;
    };
    if !value.is_empty() {
        labels.insert(label.to_owned(), value.to_owned());
    }
}

fn slack_conversation_id(thread_key: &ThreadKey) -> Option<String> {
    if let Some(ChatDestination::Slack { channel_id, .. }) = thread_key.chat_destination() {
        return Some(channel_id);
    }
    None
}

fn execution_metadata(
    metadata: Option<Value>,
    idle_timeout_ms: Option<u64>,
    max_duration_ms: Option<u64>,
    persona_model: Option<&str>,
) -> Value {
    let mut metadata = default_metadata(metadata);
    if let Value::Object(object) = &mut metadata {
        // A persona-pinned model overrides whatever model the caller recorded.
        if let Some(model) = persona_model {
            object.insert("model".to_owned(), json!(model));
        }
        if let Some(value) = idle_timeout_ms {
            object.insert("idle_timeout_ms".to_owned(), json!(value));
        }
        if let Some(value) = max_duration_ms {
            object.insert("max_duration_ms".to_owned(), json!(value));
        }
    }
    metadata
}

fn persisted_execute_request(input: &ExecuteSessionInput) -> Result<Value, SessionRuntimeError> {
    serde_json::to_value(input).map_err(|error| {
        SessionRuntimeError::BadRequest(format!(
            "session execution request could not be persisted: {error}"
        ))
    })
}

fn deserialize_persisted_execute_request(
    execution_id: &str,
    request: Value,
) -> Result<ExecuteSessionInput, SessionRuntimeError> {
    serde_json::from_value(request).map_err(|error| {
        SessionRuntimeError::BadRequest(format!(
            "execution {execution_id} has an invalid persisted request: {error}"
        ))
    })
}

fn idle_timeout_from_execution(execution: &SessionExecution) -> Option<Duration> {
    execution
        .metadata
        .get("idle_timeout_ms")
        .and_then(Value::as_u64)
        .and_then(|value| nonzero_duration_millis(value).ok())
}

fn max_duration_from_execution(execution: &SessionExecution) -> Option<Duration> {
    execution
        .metadata
        .get("max_duration_ms")
        .and_then(Value::as_u64)
        .and_then(|value| nonzero_duration_millis(value).ok())
}

/// Folds recorded sandbox output the same way the live stdout pump does,
/// returning the first terminal outcome (with its accumulated final answer)
/// if the recorded history already contains the end of the turn.
fn terminal_output_from_lines(lines: &[String]) -> Option<TerminalOutput> {
    let mut final_answer_text = FinalAnswerText::default();
    for line in lines {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        final_answer_text.observe(&value);
        if let Some(terminal) = terminal_output(&value, &final_answer_text.text) {
            return Some(terminal);
        }
    }
    None
}

/// Reject harnesses whose runtime is not configured. `nanocode` sessions only
/// work when the out-of-sandbox brain is wired in; without it the request is a
/// bad request rather than a sandbox-create failure.
fn harness_admission(
    harness: &HarnessType,
    brain: Option<&BrainClient>,
) -> Result<(), SessionRuntimeError> {
    if matches!(harness, HarnessType::Nanocode) && brain.is_none() {
        return Err(SessionRuntimeError::BadRequest(
            "harness nanocode is not enabled".to_owned(),
        ));
    }
    Ok(())
}

/// Largest base64 image payload reassembled from `attachment.chunk` lines for a
/// `nanocode` turn (matches `centaur-brain`'s 32 MiB turn body limit with headroom).
const MAX_BRAIN_REASSEMBLED_IMAGE_B64_CHARS: usize = 24 * 1024 * 1024;

struct StagedImageBuffer {
    data: String,
    next_index: u64,
    complete: bool,
    invalid: bool,
}

impl StagedImageBuffer {
    fn new() -> Self {
        Self {
            data: String::new(),
            next_index: 0,
            complete: false,
            invalid: false,
        }
    }
}

/// Reassemble leading `attachment.chunk` lines into the `user` line's
/// `type: "attachment"` blocks for `nanocode` turns.
///
/// Only chunks referenced by an image attachment in the turn are buffered,
/// under a single aggregate per-turn base64 budget
/// ([`MAX_BRAIN_REASSEMBLED_IMAGE_B64_CHARS`]), and each assembly must have
/// contiguous `chunkIndex` values starting at `0` with exactly one `final: true`
/// chunk. Large non-image attachments drop `stagedAttachmentId` while keeping
/// their metadata (`name`, `mimeType`, `size`, `fileId`) so the model can fetch
/// them on demand via Code Mode without bloating the turn payload.
fn fold_brain_input_lines(input_lines: Vec<String>) -> Vec<String> {
    if input_lines.len() <= 1 {
        return input_lines;
    }
    let mut chunk_lines = Vec::new();
    let mut remaining = Vec::with_capacity(input_lines.len());
    let mut parsed_remaining: Vec<Option<Value>> = Vec::with_capacity(input_lines.len());
    let mut referenced_image_ids: std::collections::HashSet<String> =
        std::collections::HashSet::new();

    for line in input_lines {
        if let Ok(value) = serde_json::from_str::<Value>(&line) {
            if value.get("type").and_then(Value::as_str) == Some("attachment.chunk") {
                chunk_lines.push(value);
                continue;
            }
            if let Some(parts) = value.pointer("/message/content").and_then(Value::as_array) {
                for part in parts {
                    if part.get("type").and_then(Value::as_str) != Some("attachment") {
                        continue;
                    }
                    let Some(staged_id) = part
                        .get("stagedAttachmentId")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                    else {
                        continue;
                    };
                    if is_supported_brain_image_attachment(part) {
                        referenced_image_ids.insert(staged_id.to_owned());
                    }
                }
            }
            parsed_remaining.push(Some(value));
            remaining.push(line);
        } else {
            parsed_remaining.push(None);
            remaining.push(line);
        }
    }

    if chunk_lines.is_empty() {
        return remaining;
    }

    let mut staged: HashMap<String, StagedImageBuffer> = HashMap::new();
    let mut total_buffered_chars: usize = 0;

    for value in chunk_lines {
        let Some(id) = value
            .get("attachmentId")
            .or_else(|| value.get("attachment_id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        if !referenced_image_ids.contains(id) {
            continue;
        }
        let entry = staged
            .entry(id.to_owned())
            .or_insert_with(StagedImageBuffer::new);
        if entry.invalid {
            continue;
        }
        let Some(chunk_index) = value.get("chunkIndex").and_then(Value::as_u64) else {
            entry.invalid = true;
            entry.data.clear();
            continue;
        };
        let is_final = value.get("final").and_then(Value::as_bool).unwrap_or(false);
        if entry.complete || chunk_index != entry.next_index {
            entry.invalid = true;
            entry.data.clear();
            continue;
        }
        let chunk = value
            .get("dataBase64")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if total_buffered_chars.saturating_add(chunk.len()) > MAX_BRAIN_REASSEMBLED_IMAGE_B64_CHARS
        {
            entry.invalid = true;
            entry.data.clear();
            continue;
        }
        total_buffered_chars += chunk.len();
        entry.data.push_str(chunk);
        entry.next_index += 1;
        if is_final {
            entry.complete = true;
        }
    }

    for (line, parsed) in remaining.iter_mut().zip(parsed_remaining) {
        let Some(mut value) = parsed else {
            continue;
        };
        let Some(parts) = value
            .pointer_mut("/message/content")
            .and_then(Value::as_array_mut)
        else {
            continue;
        };
        let mut changed = false;
        for part in parts {
            let Some(obj) = part.as_object_mut() else {
                continue;
            };
            if obj.get("type").and_then(Value::as_str) != Some("attachment") {
                continue;
            }
            let Some(staged_id) = obj
                .get("stagedAttachmentId")
                .and_then(Value::as_str)
                .map(str::to_owned)
            else {
                continue;
            };
            obj.remove("stagedAttachmentId");
            if let Some(buf) = staged.remove(&staged_id)
                && !buf.invalid
                && buf.complete
            {
                obj.insert("dataBase64".to_owned(), Value::String(buf.data));
            }
            changed = true;
        }
        if changed && let Ok(serialized) = serde_json::to_string(&value) {
            *line = serialized;
        }
    }
    remaining
}

fn is_supported_brain_image_attachment(part: &Value) -> bool {
    if let Some(mime) = part
        .get("mimeType")
        .or_else(|| part.get("mime_type"))
        .and_then(Value::as_str)
    {
        return matches!(
            mime.split(';')
                .next()
                .unwrap_or(mime)
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "image/png" | "image/jpeg" | "image/jpg" | "image/gif" | "image/webp"
        );
    }
    matches!(
        part.get("name")
            .and_then(Value::as_str)
            .and_then(|n| n.rsplit_once('.'))
            .map(|(_, e)| e.to_ascii_lowercase())
            .as_deref(),
        Some("png" | "jpg" | "jpeg" | "gif" | "webp")
    )
}

/// A `nanocode` input line is one blocks-protocol JSON object, exactly what
/// api-rs would have written to a sandbox's stdin.
fn brain_input_line(line: &str) -> Result<Value, SessionRuntimeError> {
    let value: Value = serde_json::from_str(line).map_err(|error| {
        SessionRuntimeError::BadRequest(format!(
            "nanocode input lines must be blocks-protocol JSON objects: {error}"
        ))
    })?;
    if !value.is_object() {
        return Err(SessionRuntimeError::BadRequest(
            "nanocode input lines must be blocks-protocol JSON objects".to_owned(),
        ));
    }
    Ok(value)
}

/// The execution-shaped view of a brain turn. The execution id is the brain
/// request id and the status is the brain's status string, so callers of the
/// existing `/execute` contract see no difference.
fn brain_session_execution(
    thread_key: &ThreadKey,
    submitted: &TurnSubmitted,
    idempotency_key: Option<String>,
    fallback_model: Option<&str>,
    fallback_reasoning: Option<&str>,
) -> SessionExecution {
    let now = time::OffsetDateTime::now_utc();
    let mut metadata = serde_json::Map::new();
    if let Some(model) = submitted
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .or(fallback_model)
    {
        metadata.insert("model".to_owned(), json!(model));
    }
    if let Some(reasoning) = submitted
        .reasoning
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .or(fallback_reasoning)
    {
        metadata.insert("reasoning".to_owned(), json!(reasoning));
    }
    SessionExecution {
        execution_id: submitted.request_id.clone(),
        idempotency_key,
        thread_key: thread_key.clone(),
        status: brain_execution_status(&submitted.status),
        metadata: Value::Object(metadata),
        error: None,
        created_at: now,
        updated_at: now,
        started_at: None,
        completed_at: None,
    }
}

fn brain_execution_status(status: &str) -> ExecutionStatus {
    status
        .trim()
        .parse::<ExecutionStatus>()
        .unwrap_or(ExecutionStatus::Queued)
}

#[derive(Debug, Error)]
pub enum SessionRuntimeError {
    #[error("{0}")]
    BadRequest(String),
    #[error("{0}")]
    SystemPrompt(String),
    #[error("control plane is shutting down")]
    ShuttingDown,
    #[error(transparent)]
    Store(#[from] SessionStoreError),
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
    #[error(transparent)]
    Brain(#[from] BrainError),
    #[error(transparent)]
    IronControl(#[from] centaur_iron_control::IronControlError),
    #[error(
        "sandbox running capacity exceeded during {operation}: running={running}, max_running={max_running}"
    )]
    CapacityExceeded {
        max_running: usize,
        running: usize,
        operation: &'static str,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use centaur_sandbox_core::MountKind;
    use centaur_session_core::SessionStatus;
    use serde_json::json;
    use time::OffsetDateTime;

    /// A runtime whose store is a lazy pool: it never connects, so tests that
    /// exercise only brain paths work without Postgres.
    fn nanocode_test_runtime(brain: &BrainClient) -> SessionRuntime {
        let pool =
            sqlx::PgPool::connect_lazy("postgres://postgres:postgres@localhost/centaur_test")
                .expect("create lazy pool");
        SessionRuntime::new(
            PgSessionStore::new(pool),
            SandboxRuntime::backend(
                Arc::new(crate::adoption_tests::MockBackend::new(
                    SandboxStatus::Running,
                    Vec::new(),
                )),
                SandboxSpec::new("test"),
            ),
            crate::adoption_tests::AdmissionProbeRegistrar,
        )
        .with_brain(Some(Arc::new(brain.clone())))
    }

    fn nanocode_test_thread_key() -> ThreadKey {
        ThreadKey::try_from("slack:T1:C1:1773364194.179929".to_owned()).unwrap()
    }

    fn nanocode_test_session(thread_key: &ThreadKey) -> Session {
        Session {
            thread_key: thread_key.clone(),
            title: None,
            sandbox_id: None,
            sandbox_capabilities: None,
            harness_type: HarnessType::Nanocode,
            harness_thread_id: None,
            persona_id: None,
            status: SessionStatus::Active,
            iron_control_principal: Some("prn_test".to_owned()),
            proxy_labels: BTreeMap::new(),
            sandbox_last_active_at: None,
            created_at: OffsetDateTime::now_utc(),
            updated_at: OffsetDateTime::now_utc(),
        }
    }

    fn nanocode_turn_input(idempotency_key: Option<&str>) -> ExecuteSessionInput {
        ExecuteSessionInput {
            idempotency_key: idempotency_key.map(ToOwned::to_owned),
            metadata: Some(json!({"source": "brain-test"})),
            input_lines: vec![
                json!({
                    "type": "user",
                    "message": {
                        "role": "user",
                        "content": [{"type": "text", "text": "hello brain"}],
                    },
                })
                .to_string(),
            ],
            idle_timeout_ms: None,
            max_duration_ms: None,
        }
    }

    fn nanocode_steer_line(thread_key: &ThreadKey) -> String {
        json!({
            "type": "user",
            "thread_key": thread_key.as_str(),
            "client_user_message_id": "msg_2",
            "message": {
                "role": "user",
                "content": [{"type": "text", "text": "one more thing"}],
            },
        })
        .to_string()
    }

    #[tokio::test]
    async fn nanocode_execute_submits_one_turn_with_a_stable_request_id() {
        let fake_brain = crate::fake_brain::FakeBrain::start().await;
        let brain = BrainClient::new(fake_brain.url(), fake_brain.signer()).unwrap();
        let runtime = nanocode_test_runtime(&brain);
        let thread_key = nanocode_test_thread_key();
        let session = nanocode_test_session(&thread_key);
        let expected_request_id = brain::request_id(&thread_key, Some("1773364194.179929"));

        let execution = runtime
            .submit_brain_turn(
                &brain,
                &thread_key,
                &session,
                nanocode_turn_input(Some("1773364194.179929")),
            )
            .await
            .expect("submit brain turn");
        assert_eq!(execution.execution_id, expected_request_id);
        assert_eq!(execution.thread_key, thread_key);
        assert_eq!(execution.status, ExecutionStatus::Queued);
        assert_eq!(
            execution.idempotency_key.as_deref(),
            Some("1773364194.179929")
        );

        // A retried execute with the same idempotency key is the same turn.
        let retried = runtime
            .submit_brain_turn(
                &brain,
                &thread_key,
                &session,
                nanocode_turn_input(Some("1773364194.179929")),
            )
            .await
            .expect("resubmit brain turn");
        assert_eq!(retried.execution_id, expected_request_id);

        let turns = fake_brain.recorded_turns();
        assert_eq!(turns.len(), 2);
        for turn in &turns {
            assert_eq!(turn.thread_key, thread_key.as_str());
            assert_eq!(turn.body["request_id"], expected_request_id.as_str());
            assert_eq!(turn.body["steer"], false);
            // The submitted line is what api-rs would have written to a
            // sandbox's stdin: thread key plus the caller's message.
            assert_eq!(turn.body["input_line"]["type"], "user");
            assert_eq!(turn.body["input_line"]["thread_key"], thread_key.as_str());
            assert_eq!(
                turn.body["input_line"]["trace_metadata"]["execution_id"],
                expected_request_id.as_str()
            );
            let content = turn.body["input_line"]["message"]["content"]
                .as_array()
                .expect("turn content parts");
            assert!(
                content.iter().any(|part| part["text"] == "hello brain"),
                "the caller's message rides in the turn line: {content:?}"
            );
        }

        // No idempotency key: a fresh turn each time.
        let first = runtime
            .submit_brain_turn(&brain, &thread_key, &session, nanocode_turn_input(None))
            .await
            .expect("submit keyless turn");
        let second = runtime
            .submit_brain_turn(&brain, &thread_key, &session, nanocode_turn_input(None))
            .await
            .expect("submit second keyless turn");
        assert_ne!(first.execution_id, second.execution_id);
        assert!(first.execution_id.starts_with("exe_"));
    }

    #[tokio::test]
    async fn nanocode_turns_carry_a_code_mode_token_for_the_session_principal() {
        use centaur_codemode_protocol::token::{TurnTokenVerifier, testing};

        let fake_brain = crate::fake_brain::FakeBrain::start().await;
        let brain = BrainClient::new(fake_brain.url(), fake_brain.signer()).unwrap();
        let thread_key = nanocode_test_thread_key();
        let session = nanocode_test_session(&thread_key);

        // Without a signer the turn carries no token and gets no tools.
        nanocode_test_runtime(&brain)
            .submit_brain_turn(&brain, &thread_key, &session, nanocode_turn_input(None))
            .await
            .expect("submit turn without a signer");
        assert!(
            fake_brain.recorded_turns()[0]
                .body
                .get("tool_token")
                .is_none()
        );

        let (private, public) = testing::pair();
        let runtime = nanocode_test_runtime(&brain).with_codemode_token_signer(Some(Arc::new(
            TurnTokenSigner::from_pem(private.as_bytes()).unwrap(),
        )));
        let execution = runtime
            .submit_brain_turn(&brain, &thread_key, &session, nanocode_turn_input(None))
            .await
            .expect("submit turn with a signer");
        let turns = fake_brain.recorded_turns();
        let token = turns[1].body["tool_token"]
            .as_str()
            .expect("the turn carries a Code Mode token");
        let claims = TurnTokenVerifier::from_pem(public.as_bytes())
            .unwrap()
            .verify(token)
            .expect("the token verifies with the public key");
        assert_eq!(claims.sub, "prn_test");
        assert_eq!(claims.thread_key, thread_key.as_str());
        assert_eq!(claims.execution_id, execution.execution_id);

        // A session with no principal gets no token.
        let mut unowned = session.clone();
        unowned.iron_control_principal = None;
        runtime
            .submit_brain_turn(&brain, &thread_key, &unowned, nanocode_turn_input(None))
            .await
            .expect("submit turn without a principal");
        assert!(
            fake_brain.recorded_turns()[2]
                .body
                .get("tool_token")
                .is_none()
        );
    }

    #[tokio::test]
    async fn nanocode_turns_carry_a_principal_only_hands_token_when_hands_are_on() {
        use centaur_codemode_protocol::token::{HANDS_AUDIENCE, TurnTokenVerifier, testing};

        let fake_brain = crate::fake_brain::FakeBrain::start().await;
        let brain = BrainClient::new(fake_brain.url(), fake_brain.signer()).unwrap();
        let thread_key = nanocode_test_thread_key();
        let session = nanocode_test_session(&thread_key);
        let (private, public) = testing::pair();
        let signed = || {
            nanocode_test_runtime(&brain).with_codemode_token_signer(Some(Arc::new(
                TurnTokenSigner::from_pem(private.as_bytes()).unwrap(),
            )))
        };

        // Hands off: no hands token, even with a signer.
        signed()
            .submit_brain_turn(&brain, &thread_key, &session, nanocode_turn_input(None))
            .await
            .expect("submit turn with hands off");
        assert!(
            fake_brain.recorded_turns()[0]
                .body
                .get("hands_token")
                .is_none()
        );

        let execution = signed()
            .with_hands_tokens(true)
            .submit_brain_turn(&brain, &thread_key, &session, nanocode_turn_input(None))
            .await
            .expect("submit turn with hands on");
        let turns = fake_brain.recorded_turns();
        let token = turns[1].body["hands_token"]
            .as_str()
            .expect("the turn carries a hands token");
        let claims = TurnTokenVerifier::from_pem_for(public.as_bytes(), HANDS_AUDIENCE)
            .unwrap()
            .verify(token)
            .expect("the hands token verifies for the hands audience");
        assert_eq!(claims.sub, "prn_test");
        assert_eq!(claims.requester, None, "a hand never carries a requester");
        assert_eq!(claims.thread_key, thread_key.as_str());
        assert_eq!(claims.execution_id, execution.execution_id);
        assert!(
            TurnTokenVerifier::from_pem(public.as_bytes())
                .unwrap()
                .verify(token)
                .is_err(),
            "the Code Mode verifier rejects a hands token"
        );

        let mut unowned = session.clone();
        unowned.iron_control_principal = None;
        signed()
            .with_hands_tokens(true)
            .submit_brain_turn(&brain, &thread_key, &unowned, nanocode_turn_input(None))
            .await
            .expect("submit turn without a principal");
        assert!(
            fake_brain.recorded_turns()[2]
                .body
                .get("hands_token")
                .is_none(),
            "a session with no principal gets no hands token"
        );
    }

    #[tokio::test]
    async fn nanocode_turns_carry_the_custom_system_prompt() {
        struct Fixed(Result<Option<String>, String>);

        #[async_trait::async_trait]
        impl SystemPromptSource for Fixed {
            async fn system_prompt(&self) -> Result<Option<String>, String> {
                self.0.clone()
            }
        }

        let fake_brain = crate::fake_brain::FakeBrain::start().await;
        let brain = BrainClient::new(fake_brain.url(), fake_brain.signer()).unwrap();
        let thread_key = nanocode_test_thread_key();
        let session = nanocode_test_session(&thread_key);
        let sources: [Option<Result<Option<String>, String>>; 4] = [
            None,
            Some(Ok(Some("Answer in French.".to_owned()))),
            Some(Ok(None)),
            Some(Err("the console database is down".to_owned())),
        ];
        for source in sources {
            nanocode_test_runtime(&brain)
                .with_system_prompt_source(
                    source.map(|prompt| Arc::new(Fixed(prompt)) as Arc<dyn SystemPromptSource>),
                )
                .submit_brain_turn(&brain, &thread_key, &session, nanocode_turn_input(None))
                .await
                .expect("submit turn");
        }
        let prompts = fake_brain
            .recorded_turns()
            .into_iter()
            .map(|turn| turn.body.get("system_prompt").cloned())
            .collect::<Vec<_>>();
        // Only a set prompt is sent: no source, an unset prompt, and one that
        // cannot be read all send none.
        assert_eq!(
            prompts,
            [None, Some(json!("Answer in French.")), None, None]
        );
    }

    #[tokio::test]
    async fn nanocode_turns_with_the_skills_connector_list_the_principals_skills() {
        use centaur_codemode_protocol::token::testing;

        struct Skills(Result<Vec<PromptSkill>, String>);

        #[async_trait::async_trait]
        impl SystemPromptSource for Skills {
            async fn system_prompt(&self) -> Result<Option<String>, String> {
                Ok(Some("Org rules.".to_owned()))
            }

            async fn prompt_skills(&self, principal_id: &str) -> Result<Vec<PromptSkill>, String> {
                assert_eq!(principal_id, "prn_test");
                self.0.clone()
            }
        }

        let listed = Ok(vec![PromptSkill {
            name: "incident-triage".to_owned(),
            description: "Triage an\n  incident.".to_owned(),
        }]);
        let fake_brain = crate::fake_brain::FakeBrain::start().await;
        let brain = BrainClient::new(fake_brain.url(), fake_brain.signer()).unwrap();
        let thread_key = nanocode_test_thread_key();
        let session = nanocode_test_session(&thread_key);
        let (private, _) = testing::pair();
        let signer = Arc::new(TurnTokenSigner::from_pem(private.as_bytes()).unwrap());
        let spec = |env: Option<(&str, &str)>| match env {
            Some((name, value)) => SandboxSpec::new("test").env(name, value),
            None => SandboxSpec::new("test"),
        };
        let down = Err("the console database is down".to_owned());
        let runs = [
            (Some(Arc::clone(&signer)), spec(None), listed.clone()),
            (
                Some(Arc::clone(&signer)),
                spec(Some(("TOOL_ALLOWLIST", "slack,centaur_skills"))),
                listed.clone(),
            ),
            // Without Code Mode, or with the connector blocked or not allowed,
            // the turn cannot read them, so none are listed. Neither a failed
            // read nor an empty list adds a section.
            (None, spec(None), listed.clone()),
            (
                Some(Arc::clone(&signer)),
                spec(Some(("TOOL_BLOCKLIST", SKILLS_CONNECTOR))),
                listed.clone(),
            ),
            (
                Some(Arc::clone(&signer)),
                spec(Some(("TOOL_ALLOWLIST", "slack"))),
                listed,
            ),
            (Some(Arc::clone(&signer)), spec(None), down),
            (Some(signer), spec(None), Ok(Vec::new())),
        ];
        for (signer, spec, skills) in runs {
            let pool =
                sqlx::PgPool::connect_lazy("postgres://postgres:postgres@localhost/centaur_test")
                    .expect("create lazy pool");
            SessionRuntime::new(
                PgSessionStore::new(pool),
                SandboxRuntime::backend(
                    Arc::new(crate::adoption_tests::MockBackend::new(
                        SandboxStatus::Running,
                        Vec::new(),
                    )),
                    spec,
                ),
                crate::adoption_tests::AdmissionProbeRegistrar,
            )
            .with_brain(Some(Arc::new(brain.clone())))
            .with_codemode_token_signer(signer)
            .with_system_prompt_source(Some(Arc::new(Skills(skills))))
            .submit_brain_turn(&brain, &thread_key, &session, nanocode_turn_input(None))
            .await
            .expect("submit turn");
        }
        let prompts = fake_brain
            .recorded_turns()
            .into_iter()
            .map(|turn| turn.body["system_prompt"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        let (section, rest) = prompts[0].split_once("\n\n---\n\n").unwrap();
        assert!(section.starts_with("[Console skills]\n"), "{section}");
        assert!(section.contains("tools.centaur_skills.read"), "{section}");
        assert!(
            section.ends_with("\n- incident-triage: Triage an incident."),
            "{section}"
        );
        assert_eq!(rest, "Org rules.");
        assert_eq!(prompts[1], prompts[0]);
        assert!(
            prompts[2..].iter().all(|prompt| prompt == "Org rules."),
            "{prompts:?}"
        );
        assert_eq!(prompts.len(), 7);
    }

    #[tokio::test]
    async fn nanocode_bot_turns_compose_deployment_and_bot_system_prompts() {
        struct BotPrompts;

        #[async_trait::async_trait]
        impl SystemPromptSource for BotPrompts {
            async fn system_prompt(&self) -> Result<Option<String>, String> {
                Ok(Some("Org rules.".to_owned()))
            }

            async fn bot_config(&self, bot_slug: &str) -> Result<Option<BotBrainConfig>, String> {
                Ok((bot_slug == "ea").then(|| BotBrainConfig {
                    principal_id: Some("prn_bot_ea".to_owned()),
                    system_prompt: Some("You are the EA bot.".to_owned()),
                    model: Some("claude-opus-5-5".to_owned()),
                    thinking_level: Some("high".to_owned()),
                }))
            }
        }

        let fake_brain = crate::fake_brain::FakeBrain::start().await;
        let brain = BrainClient::new(fake_brain.url(), fake_brain.signer()).unwrap();
        let thread_key = ThreadKey::try_from("slack:bot:ea:C123:1700.1".to_owned()).unwrap();
        let session = nanocode_test_session(&thread_key);
        let input = ExecuteSessionInput {
            idempotency_key: None,
            metadata: None,
            input_lines: vec![
                json!({
                    "type": "user",
                    "model": "gpt-5.4",
                    "provider": "openai",
                    "reasoning": "low",
                    "message": { "role": "user", "content": [{ "type": "text", "text": "hi" }] }
                })
                .to_string(),
            ],
            idle_timeout_ms: None,
            max_duration_ms: None,
        };
        nanocode_test_runtime(&brain)
            .with_system_prompt_source(Some(Arc::new(BotPrompts)))
            .submit_brain_turn(&brain, &thread_key, &session, input)
            .await
            .expect("submit bot turn");
        let turns = fake_brain.recorded_turns();
        assert_eq!(
            turns[0].body.get("system_prompt"),
            Some(&json!("Org rules.\n\n---\n\nYou are the EA bot."))
        );
        assert_eq!(
            turns[0].body["input_line"]["model"],
            json!("claude-opus-5-5")
        );
        assert_eq!(turns[0].body["input_line"]["reasoning"], json!("high"));
        assert!(turns[0].body["input_line"].get("provider").is_none());
    }

    #[tokio::test]
    async fn nanocode_named_bot_dm_layers_bot_as_fallback_principal() {
        use centaur_codemode_protocol::token::{TurnTokenSigner, TurnTokenVerifier, testing};

        struct BotPrompts;

        #[async_trait::async_trait]
        impl SystemPromptSource for BotPrompts {
            async fn system_prompt(&self) -> Result<Option<String>, String> {
                Ok(None)
            }

            async fn bot_config(&self, bot_slug: &str) -> Result<Option<BotBrainConfig>, String> {
                Ok((bot_slug == "ea").then(|| BotBrainConfig {
                    principal_id: Some("prn_bot_ea".to_owned()),
                    system_prompt: Some("You are the EA bot.".to_owned()),
                    model: None,
                    thinking_level: None,
                }))
            }
        }

        let (private, public) = testing::pair();
        let signer = Arc::new(TurnTokenSigner::from_pem(private.as_bytes()).unwrap());
        let verifier = TurnTokenVerifier::from_pem(public.as_bytes()).unwrap();

        let fake_brain = crate::fake_brain::FakeBrain::start().await;
        let brain = BrainClient::new(fake_brain.url(), fake_brain.signer()).unwrap();
        let runtime = nanocode_test_runtime(&brain)
            .with_codemode_token_signer(Some(signer))
            .with_system_prompt_source(Some(Arc::new(BotPrompts)));

        // DM with named bot -> user's slack_dm principal is primary, bot is fallback.
        let dm_key = ThreadKey::try_from("slack:bot:ea:T1:D123:1700.1".to_owned()).unwrap();
        let mut dm_session = nanocode_test_session(&dm_key);
        dm_session.iron_control_principal = Some("prn_user_dm".to_owned());
        runtime
            .submit_brain_turn(&brain, &dm_key, &dm_session, nanocode_turn_input(None))
            .await
            .expect("submit dm turn");

        // Channel with named bot -> no fallback principal.
        let ch_key = ThreadKey::try_from("slack:bot:ea:T1:C123:1700.1".to_owned()).unwrap();
        let mut ch_session = nanocode_test_session(&ch_key);
        ch_session.iron_control_principal = Some("prn_bot_ea".to_owned());
        runtime
            .submit_brain_turn(&brain, &ch_key, &ch_session, nanocode_turn_input(None))
            .await
            .expect("submit channel turn");

        // DM where session principal is already the bot principal -> deduplicated to None.
        let dm_bot_only_key =
            ThreadKey::try_from("slack:bot:ea:T1:D999:1700.1".to_owned()).unwrap();
        let mut dm_bot_only = nanocode_test_session(&dm_bot_only_key);
        dm_bot_only.iron_control_principal = Some("prn_bot_ea".to_owned());
        runtime
            .submit_brain_turn(
                &brain,
                &dm_bot_only_key,
                &dm_bot_only,
                nanocode_turn_input(None),
            )
            .await
            .expect("submit bot-only dm turn");

        let turns = fake_brain.recorded_turns();
        assert_eq!(turns.len(), 3);

        let dm_claims = verifier
            .verify(turns[0].body["tool_token"].as_str().expect("dm token"))
            .expect("verify dm token");
        assert_eq!(dm_claims.principal(), "prn_user_dm");
        assert_eq!(dm_claims.fallback_principal.as_deref(), Some("prn_bot_ea"));

        let ch_claims = verifier
            .verify(turns[1].body["tool_token"].as_str().expect("channel token"))
            .expect("verify channel token");
        assert_eq!(ch_claims.principal(), "prn_bot_ea");
        assert_eq!(ch_claims.fallback_principal, None);

        let bot_only_claims = verifier
            .verify(
                turns[2].body["tool_token"]
                    .as_str()
                    .expect("bot-only token"),
            )
            .expect("verify bot-only token");
        assert_eq!(bot_only_claims.principal(), "prn_bot_ea");
        assert_eq!(bot_only_claims.fallback_principal, None);
    }

    #[tokio::test]
    async fn nanocode_principal_default_bot_fills_defaults_without_overriding_caller_model() {
        struct DefaultBotPrompts;

        #[async_trait::async_trait]
        impl SystemPromptSource for DefaultBotPrompts {
            async fn system_prompt(&self) -> Result<Option<String>, String> {
                Ok(Some("Org rules.".to_owned()))
            }

            async fn principal_default_bot_config(
                &self,
                principal_id: &str,
            ) -> Result<Option<BotBrainConfig>, String> {
                Ok((principal_id == "prn_test123").then(|| BotBrainConfig {
                    principal_id: None,
                    system_prompt: Some("You are the Eng persona.".to_owned()),
                    model: Some("claude-sonnet-5-5".to_owned()),
                    thinking_level: Some("medium".to_owned()),
                }))
            }
        }

        let fake_brain = crate::fake_brain::FakeBrain::start().await;
        let brain = BrainClient::new(fake_brain.url(), fake_brain.signer()).unwrap();
        let thread_key = ThreadKey::try_from("slack:C0ENG:1700.1".to_owned()).unwrap();
        let mut session = nanocode_test_session(&thread_key);
        session.iron_control_principal = Some("prn_test123".to_owned());
        let runtime = nanocode_test_runtime(&brain)
            .with_system_prompt_source(Some(Arc::new(DefaultBotPrompts)));

        // Without caller model/reasoning: default bot fills in prompt, model, and thinking.
        let default_exec = runtime
            .submit_brain_turn(
                &brain,
                &thread_key,
                &session,
                ExecuteSessionInput {
                    idempotency_key: None,
                    metadata: None,
                    input_lines: vec![
                        json!({
                            "type": "user",
                            "message": { "role": "user", "content": [{ "type": "text", "text": "hi" }] }
                        })
                        .to_string(),
                    ],
                    idle_timeout_ms: None,
                    max_duration_ms: None,
                },
            )
            .await
            .expect("submit default bot turn");

        // With caller model/reasoning: caller selection wins while default bot prompt still applies.
        let override_exec = runtime
            .submit_brain_turn(
                &brain,
                &thread_key,
                &session,
                ExecuteSessionInput {
                    idempotency_key: None,
                    metadata: None,
                    input_lines: vec![
                        json!({
                            "type": "user",
                            "model": "gpt-5.4",
                            "reasoning": "low",
                            "message": { "role": "user", "content": [{ "type": "text", "text": "override" }] }
                        })
                        .to_string(),
                    ],
                    idle_timeout_ms: None,
                    max_duration_ms: None,
                },
            )
            .await
            .expect("submit overridden turn");

        let turns = fake_brain.recorded_turns();
        assert_eq!(
            turns[0].body.get("system_prompt"),
            Some(&json!("Org rules.\n\n---\n\nYou are the Eng persona."))
        );
        assert_eq!(
            turns[0].body["input_line"]["model"],
            json!("claude-sonnet-5-5")
        );
        assert_eq!(turns[0].body["input_line"]["reasoning"], json!("medium"));
        assert_eq!(default_exec.metadata["model"], json!("claude-sonnet-5-5"));
        assert_eq!(default_exec.metadata["reasoning"], json!("medium"));

        assert_eq!(
            turns[1].body.get("system_prompt"),
            Some(&json!("Org rules.\n\n---\n\nYou are the Eng persona."))
        );
        assert_eq!(turns[1].body["input_line"]["model"], json!("gpt-5.4"));
        assert_eq!(turns[1].body["input_line"]["reasoning"], json!("low"));
        assert_eq!(override_exec.metadata["model"], json!("gpt-5.4"));
        assert_eq!(override_exec.metadata["reasoning"], json!("low"));
    }

    #[test]
    fn code_mode_policies_split_the_deployment_filter() {
        let policy = codemode_tool_policy(&ToolHostToolFilter {
            allowlist: Some(" slack, crunchbase,,slack".to_owned()),
            blocklist: Some(" ".to_owned()),
        });
        assert_eq!(
            policy.allowlist,
            Some(vec!["crunchbase".to_owned(), "slack".to_owned()])
        );
        assert_eq!(policy.blocklist, None);
        assert_eq!(
            codemode_tool_policy(&ToolHostToolFilter::default()),
            ToolPolicy::default()
        );
    }

    #[tokio::test]
    async fn nanocode_execute_rejects_input_that_is_not_one_line() {
        let fake_brain = crate::fake_brain::FakeBrain::start().await;
        let brain = BrainClient::new(fake_brain.url(), fake_brain.signer()).unwrap();
        let runtime = nanocode_test_runtime(&brain);
        let thread_key = nanocode_test_thread_key();
        let session = nanocode_test_session(&thread_key);

        for input_lines in [
            Vec::new(),
            vec!["{}".to_owned(), "{}".to_owned()],
            vec!["not json".to_owned()],
        ] {
            let error = runtime
                .submit_brain_turn(
                    &brain,
                    &thread_key,
                    &session,
                    ExecuteSessionInput {
                        idempotency_key: None,
                        metadata: None,
                        input_lines,
                        idle_timeout_ms: None,
                        max_duration_ms: None,
                    },
                )
                .await
                .expect_err("nanocode turns take one JSON line");
            assert!(matches!(error, SessionRuntimeError::BadRequest(_)));
        }
        assert!(fake_brain.recorded_turns().is_empty());
    }

    #[tokio::test]
    async fn nanocode_interrupt_maps_the_brain_response() {
        let fake_brain = crate::fake_brain::FakeBrain::start().await;
        let brain = BrainClient::new(fake_brain.url(), fake_brain.signer()).unwrap();
        let runtime = nanocode_test_runtime(&brain);
        let thread_key = nanocode_test_thread_key();

        // Nothing running: the existing response shape, with no execution.
        let idle = runtime
            .interrupt_brain_turn(&brain, &thread_key, "stop")
            .await
            .expect("interrupt idle thread");
        assert!(!idle.interrupted);
        assert_eq!(idle.execution_id, None);

        fake_brain.set_interrupt_response(json!({
            "interrupted": true,
            "request_id": "exe_running",
        }));
        let outcome = runtime
            .interrupt_brain_turn(&brain, &thread_key, "stop")
            .await
            .expect("interrupt running thread");
        assert!(outcome.interrupted);
        assert_eq!(outcome.execution_id.as_deref(), Some("exe_running"));

        let interrupts = fake_brain.recorded_interrupts();
        assert_eq!(interrupts.len(), 2);
        assert_eq!(interrupts[1].thread_key, thread_key.as_str());
        assert_eq!(interrupts[1].body["reason"], "stop");
    }

    #[test]
    fn fold_brain_input_lines_reassembles_staged_images_and_keeps_binary_metadata() {
        let lines = vec![
            json!({
                "type": "attachment.chunk",
                "attachmentId": "att-1",
                "chunkIndex": 0,
                "final": false,
                "dataBase64": "AQID"
            })
            .to_string(),
            json!({
                "type": "attachment.chunk",
                "attachmentId": "att-1",
                "chunkIndex": 1,
                "final": true,
                "dataBase64": "BA=="
            })
            .to_string(),
            json!({
                "type": "attachment.chunk",
                "attachmentId": "att-2",
                "chunkIndex": 0,
                "final": true,
                "dataBase64": "UEsDBAo="
            })
            .to_string(),
            json!({
                "type": "user",
                "message": {
                    "role": "user",
                    "content": [
                        {
                            "type": "attachment",
                            "attachment_type": "image",
                            "stagedAttachmentId": "att-1",
                            "fileId": "FIMG",
                            "name": "shot.png",
                            "mimeType": "image/png"
                        },
                        {
                            "type": "attachment",
                            "attachment_type": "file",
                            "stagedAttachmentId": "att-2",
                            "fileId": "FZIP",
                            "name": "archive.zip",
                            "mimeType": "application/zip"
                        }
                    ]
                }
            })
            .to_string(),
        ];

        let folded = fold_brain_input_lines(lines);
        assert_eq!(folded.len(), 1);
        let user: Value = serde_json::from_str(&folded[0]).unwrap();
        let content = user["message"]["content"].as_array().unwrap();
        assert_eq!(content[0]["dataBase64"], "AQIDBA==");
        assert!(content[0].get("stagedAttachmentId").is_none());
        assert_eq!(content[0]["fileId"], "FIMG");
        assert!(content[1].get("dataBase64").is_none());
        assert!(content[1].get("stagedAttachmentId").is_none());
        assert_eq!(content[1]["fileId"], "FZIP");
    }

    #[test]
    fn fold_brain_input_lines_rejects_out_of_order_or_unterminated_chunks() {
        let lines = vec![
            json!({
                "type": "attachment.chunk",
                "attachmentId": "att-bad-order",
                "chunkIndex": 1,
                "final": true,
                "dataBase64": "AQID"
            })
            .to_string(),
            json!({
                "type": "attachment.chunk",
                "attachmentId": "att-no-final",
                "chunkIndex": 0,
                "final": false,
                "dataBase64": "AQID"
            })
            .to_string(),
            json!({
                "type": "user",
                "message": {
                    "role": "user",
                    "content": [
                        {
                            "type": "attachment",
                            "attachment_type": "image",
                            "stagedAttachmentId": "att-bad-order",
                            "mimeType": "image/png"
                        },
                        {
                            "type": "attachment",
                            "attachment_type": "image",
                            "stagedAttachmentId": "att-no-final",
                            "mimeType": "image/png"
                        }
                    ]
                }
            })
            .to_string(),
        ];

        let folded = fold_brain_input_lines(lines);
        assert_eq!(folded.len(), 1);
        let user: Value = serde_json::from_str(&folded[0]).unwrap();
        let content = user["message"]["content"].as_array().unwrap();
        assert!(content[0].get("dataBase64").is_none());
        assert!(content[1].get("dataBase64").is_none());
    }

    #[tokio::test]
    async fn nanocode_steer_joins_the_running_brain_turn() {
        let fake_brain = crate::fake_brain::FakeBrain::start().await;
        fake_brain.set_thread_status(json!({
            "running": "exe_running",
            "queued": ["exe_queued"],
        }));
        let brain = BrainClient::new(fake_brain.url(), fake_brain.signer()).unwrap();
        let runtime = nanocode_test_runtime(&brain);
        let thread_key = nanocode_test_thread_key();
        let session = nanocode_test_session(&thread_key);

        let steered = runtime
            .submit_brain_steer(
                &brain,
                &thread_key,
                &session,
                vec![nanocode_steer_line(&thread_key)],
            )
            .await;
        assert_eq!(steered.status, SteeringStatus::Delivered);
        assert_eq!(steered.execution_id.as_deref(), Some("exe_running"));

        let status_requests = fake_brain.recorded_status_requests();
        assert_eq!(status_requests.len(), 1);
        assert_eq!(status_requests[0].thread_key, thread_key.as_str());

        let turns = fake_brain.recorded_turns();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].body["steer"], true);
        assert!(
            turns[0].body["request_id"]
                .as_str()
                .expect("steer request id")
                .starts_with("exe_")
        );
        assert_eq!(turns[0].body["input_line"]["type"], "user");
        assert_eq!(
            turns[0].body["input_line"]["client_user_message_id"],
            "msg_2"
        );
        assert_eq!(
            turns[0].body["input_line"]["trace_metadata"]["execution_id"],
            "exe_running"
        );
    }

    #[tokio::test]
    async fn nanocode_steer_without_a_running_turn_is_not_submitted() {
        for thread_status in [
            json!({"running": null, "queued": []}),
            // A queued-but-not-running turn does not accept a steer either: the
            // brain would make the line a turn of its own.
            json!({"running": null, "queued": ["exe_queued"]}),
        ] {
            let fake_brain = crate::fake_brain::FakeBrain::start().await;
            fake_brain.set_thread_status(thread_status);
            let brain = BrainClient::new(fake_brain.url(), fake_brain.signer()).unwrap();
            let runtime = nanocode_test_runtime(&brain);
            let thread_key = nanocode_test_thread_key();
            let session = nanocode_test_session(&thread_key);

            let idle = runtime
                .submit_brain_steer(
                    &brain,
                    &thread_key,
                    &session,
                    vec![nanocode_steer_line(&thread_key)],
                )
                .await;
            assert_eq!(idle.status, SteeringStatus::NoActiveExecution);
            assert_eq!(idle.execution_id, None);
            assert!(
                fake_brain.recorded_turns().is_empty(),
                "a steer with no running turn must not queue one in the brain"
            );
        }
    }

    #[tokio::test]
    async fn nanocode_steer_that_misses_the_turn_becomes_its_own_turn() {
        let fake_brain = crate::fake_brain::FakeBrain::start().await;
        fake_brain.set_thread_status(json!({"running": "exe_running", "queued": []}));
        // The running turn ended before the steer landed, so the brain queued
        // the line as a turn of its own.
        fake_brain.set_turn_response(json!({
            "request_id": "exe_new_turn",
            "status": "queued",
            "created": true,
            "steered": false,
        }));
        let brain = BrainClient::new(fake_brain.url(), fake_brain.signer()).unwrap();
        let runtime = nanocode_test_runtime(&brain);
        let thread_key = nanocode_test_thread_key();
        let session = nanocode_test_session(&thread_key);

        let outcome = runtime
            .submit_brain_steer(
                &brain,
                &thread_key,
                &session,
                vec![nanocode_steer_line(&thread_key)],
            )
            .await;
        assert_eq!(outcome.status, SteeringStatus::Delivered);
        assert_eq!(outcome.execution_id.as_deref(), Some("exe_new_turn"));
    }

    fn nanocode_test_signer() -> Arc<centaur_codemode_protocol::token::TurnTokenSigner> {
        let (private, _) = centaur_codemode_protocol::token::testing::pair();
        Arc::new(
            centaur_codemode_protocol::token::TurnTokenSigner::from_pem(private.as_bytes())
                .unwrap(),
        )
    }

    #[tokio::test]
    async fn nanocode_steer_reports_not_delivered_when_thread_status_fails() {
        let brain = BrainClient::new("http://127.0.0.1:1", nanocode_test_signer()).unwrap();
        let runtime = nanocode_test_runtime(&brain);
        let thread_key = nanocode_test_thread_key();
        let session = nanocode_test_session(&thread_key);

        let outcome = runtime
            .submit_brain_steer(
                &brain,
                &thread_key,
                &session,
                vec![nanocode_steer_line(&thread_key)],
            )
            .await;
        assert_eq!(outcome.status, SteeringStatus::NotDelivered);
        assert_eq!(outcome.execution_id, None);
    }

    #[test]
    fn nanocode_admission_requires_a_configured_brain() {
        let error =
            harness_admission(&HarnessType::Nanocode, None).expect_err("nanocode needs a brain");
        assert!(matches!(
            error,
            SessionRuntimeError::BadRequest(ref message)
                if message == "harness nanocode is not enabled"
        ));
        let brain = BrainClient::new("http://127.0.0.1:1", nanocode_test_signer()).unwrap();
        harness_admission(&HarnessType::Nanocode, Some(&brain)).unwrap();
        // Every other harness is unaffected by brain configuration.
        for harness in [
            HarnessType::Codex,
            HarnessType::ClaudeCode,
            HarnessType::Amp,
            HarnessType::Hermes,
            HarnessType::Pi,
            HarnessType::Omp,
        ] {
            harness_admission(&harness, None).unwrap();
        }
    }

    #[test]
    fn sandbox_repo_cache_label_controls_access() {
        assert_eq!(
            sandbox_repo_cache_access_from_principal(&test_principal(
                std::collections::BTreeMap::new()
            )),
            SessionRepoCacheAccess::None
        );
        for value in ["none", "private", "bogus"] {
            assert_eq!(
                sandbox_repo_cache_access_from_principal(&test_principal(
                    std::collections::BTreeMap::from([(
                        SANDBOX_REPO_CACHE_LABEL.to_owned(),
                        value.to_owned(),
                    )])
                )),
                SessionRepoCacheAccess::None
            );
        }
        assert_eq!(
            sandbox_repo_cache_access_from_principal(&test_principal(
                std::collections::BTreeMap::from([(
                    SANDBOX_REPO_CACHE_LABEL.to_owned(),
                    "public".to_owned(),
                )])
            )),
            SessionRepoCacheAccess::Public
        );
        assert_eq!(
            sandbox_repo_cache_access_from_principal(&test_principal(
                std::collections::BTreeMap::from([(
                    SANDBOX_REPO_CACHE_LABEL.to_owned(),
                    "all".to_owned(),
                )])
            )),
            SessionRepoCacheAccess::All
        );
    }

    #[test]
    fn public_repo_cache_scopes_bind_mount_to_public_projection() {
        let mut spec = SandboxSpec::new("mock").mount(Mount::new(
            MountKind::Bind {
                source_path: "/var/lib/centaur/repos".to_owned(),
            },
            SANDBOX_REPOS_MOUNT_PATH,
        ));
        let capabilities = SessionSandboxCapabilities {
            repo_cache: SessionRepoCacheAccess::Public,
            observability_enabled: true,
        };

        apply_sandbox_capabilities(&mut spec, &capabilities);

        assert_eq!(spec.capabilities.repo_cache, RepoCacheAccess::Public);
        assert_eq!(
            env_value(&spec, "CENTAUR_SANDBOX_REPO_CACHE_ACCESS"),
            Some("public")
        );
        assert_eq!(
            spec.mounts[0].kind,
            MountKind::Bind {
                source_path: "/var/lib/centaur/repos/public".to_owned(),
            }
        );
        assert_eq!(spec.mounts[0].sub_path, None);
    }

    #[test]
    fn public_repo_cache_scopes_named_volume_to_public_subpath() {
        let mut spec = SandboxSpec::new("mock").mount(Mount::new(
            MountKind::NamedVolume("centaur-repo-cache".to_owned()),
            SANDBOX_REPOS_MOUNT_PATH,
        ));
        let capabilities = SessionSandboxCapabilities {
            repo_cache: SessionRepoCacheAccess::Public,
            observability_enabled: true,
        };

        apply_sandbox_capabilities(&mut spec, &capabilities);

        assert_eq!(
            spec.mounts[0].kind,
            MountKind::NamedVolume("centaur-repo-cache".to_owned())
        );
        assert_eq!(spec.mounts[0].sub_path.as_deref(), Some("public"));
    }

    #[test]
    fn public_repo_cache_scopes_skill_dirs_to_public_dirs() {
        let mut spec = SandboxSpec::new("mock")
            .env(
                CENTAUR_SKILL_DIRS_ENV,
                "/home/agent/github/acme/private/.agents/skills:\
                 /home/agent/github/acme/public/.agents/skills",
            )
            .env(
                CENTAUR_PUBLIC_SKILL_DIRS_ENV,
                "/home/agent/github/acme/public/.agents/skills",
            );
        let capabilities = SessionSandboxCapabilities {
            repo_cache: SessionRepoCacheAccess::Public,
            observability_enabled: true,
        };

        apply_sandbox_capabilities(&mut spec, &capabilities);

        assert_eq!(
            env_value(&spec, CENTAUR_SKILL_DIRS_ENV),
            Some("/home/agent/github/acme/public/.agents/skills")
        );
        assert_eq!(env_value(&spec, CENTAUR_PUBLIC_SKILL_DIRS_ENV), None);
    }

    #[test]
    fn disabled_repo_cache_removes_repo_mount() {
        let mut spec = SandboxSpec::new("mock")
            .mount(Mount::new(
                MountKind::Bind {
                    source_path: "/var/lib/centaur/repos".to_owned(),
                },
                SANDBOX_REPOS_MOUNT_PATH,
            ))
            .mount(Mount::new(MountKind::EmptyDir, "/workspace"))
            .env(
                CENTAUR_SKILL_DIRS_ENV,
                "/home/agent/github/acme/private/.agents/skills",
            )
            .env(
                CENTAUR_PUBLIC_SKILL_DIRS_ENV,
                "/home/agent/github/acme/public/.agents/skills",
            );
        let capabilities = SessionSandboxCapabilities {
            repo_cache: SessionRepoCacheAccess::None,
            observability_enabled: true,
        };

        apply_sandbox_capabilities(&mut spec, &capabilities);

        assert_eq!(spec.capabilities.repo_cache, RepoCacheAccess::None);
        assert_eq!(spec.mounts.len(), 1);
        assert_eq!(spec.mounts[0].target_path, "/workspace");
        assert_eq!(env_value(&spec, CENTAUR_SKILL_DIRS_ENV), None);
        assert_eq!(env_value(&spec, CENTAUR_PUBLIC_SKILL_DIRS_ENV), None);
    }

    #[test]
    fn tool_host_tool_filter_uses_effective_capability_scoped_spec() {
        let spec = SandboxSpec::new("mock")
            .env("TOOL_ALLOWLIST", "alpha,beta")
            .env("TOOL_BLOCKLIST", "custom-script");
        let capabilities = SessionSandboxCapabilities {
            repo_cache: SessionRepoCacheAccess::None,
            observability_enabled: false,
        };

        let filter = tool_host_tool_filter_from_spec(spec, &capabilities);

        assert_eq!(filter.allowlist.as_deref(), Some("alpha,beta"));
        assert_eq!(filter.blocklist.as_deref(), Some("custom-script"));
    }

    fn test_principal(
        labels: std::collections::BTreeMap<String, String>,
    ) -> centaur_iron_control::Principal {
        centaur_iron_control::Principal {
            id: "prn_test".to_owned(),
            foreign_id: Some("slack-channel-t-c".to_owned()),
            name: "Test".to_owned(),
            labels,
            sandbox_observability_enabled: true,
        }
    }

    #[test]
    fn persona_registry_validates_default_and_omits_prompt_when_serialized() {
        let registry = PersonaRegistry::new(
            [PersonaDefinition {
                id: "eng".to_owned(),
                source_root: "/repo/tools".to_owned(),
                source_path: "/repo/tools/personas/eng".to_owned(),
                source_ref: Some("abc123".to_owned()),
                prompt_hash: "sha256:prompt".to_owned(),
                prompt: "secret prompt".to_owned(),
                models: BTreeMap::new(),
                harness: None,
            }],
            Some("eng".to_owned()),
            vec!["/repo/tools".to_owned()],
        )
        .unwrap();

        assert!(
            serde_json::to_value(registry.get("eng").unwrap())
                .unwrap()
                .get("prompt")
                .is_none()
        );
        let context = registry
            .context_for_access("eng", false, &SessionRepoCacheAccess::All)
            .unwrap();
        assert_eq!(context.prompt, "secret prompt");
        assert!(
            serde_json::to_value(context)
                .unwrap()
                .get("prompt")
                .is_none()
        );
        assert!(PersonaRegistry::new(Vec::new(), Some("missing".to_owned()), Vec::new()).is_err());
    }

    #[test]
    fn persona_registry_requires_model_for_pinned_harness() {
        let persona = |models: &[(&str, &str)]| PersonaDefinition {
            id: "pinned".to_owned(),
            source_root: "/repo/tools".to_owned(),
            source_path: "/repo/tools/personas/pinned".to_owned(),
            source_ref: None,
            prompt_hash: "sha256:pinned".to_owned(),
            prompt: "pinned prompt".to_owned(),
            models: models
                .iter()
                .map(|(harness, model)| ((*harness).to_owned(), (*model).to_owned()))
                .collect(),
            harness: Some(HarnessType::ClaudeCode),
        };

        assert!(PersonaRegistry::new([persona(&[])], None, Vec::new()).is_err());
        assert!(PersonaRegistry::new([persona(&[("codex", "gpt")])], None, Vec::new()).is_err());
        assert!(
            PersonaRegistry::new([persona(&[("claudecode", "opus")])], None, Vec::new()).is_ok()
        );
    }

    #[test]
    fn persona_registry_limits_public_access_to_public_source_roots() {
        let registry = PersonaRegistry::new(
            [
                PersonaDefinition {
                    id: "private".to_owned(),
                    source_root: "/repo/private/tools".to_owned(),
                    source_path: "/repo/private/tools/personas/private".to_owned(),
                    source_ref: None,
                    prompt_hash: "sha256:private".to_owned(),
                    prompt: "private prompt".to_owned(),
                    models: BTreeMap::new(),
                    harness: None,
                },
                PersonaDefinition {
                    id: "public".to_owned(),
                    source_root: "/repo/public/tools".to_owned(),
                    source_path: "/repo/public/tools/personas/public".to_owned(),
                    source_ref: None,
                    prompt_hash: "sha256:public".to_owned(),
                    prompt: "public prompt".to_owned(),
                    models: BTreeMap::new(),
                    harness: None,
                },
            ],
            Some("private".to_owned()),
            vec![
                "/repo/private/tools".to_owned(),
                "/repo/public/tools".to_owned(),
            ],
        )
        .unwrap()
        .with_public_source_roots(["/repo/public/tools".to_owned()]);

        assert_eq!(
            registry.default_persona_id_for_access(&SessionRepoCacheAccess::All),
            Some("private")
        );
        assert_eq!(
            registry.default_persona_id_for_access(&SessionRepoCacheAccess::Public),
            None
        );
        assert!(
            registry
                .context_for_access("private", false, &SessionRepoCacheAccess::Public)
                .is_err()
        );
        assert_eq!(
            registry
                .context_for_access("public", false, &SessionRepoCacheAccess::Public)
                .unwrap()
                .persona_id,
            "public"
        );
    }

    #[test]
    fn unavailable_requested_persona_uses_deployment_fallback() {
        let default_registry = PersonaRegistry::new(
            [PersonaDefinition {
                id: "eng".to_owned(),
                source_root: "/repo/tools".to_owned(),
                source_path: "/repo/tools/personas/eng".to_owned(),
                source_ref: None,
                prompt_hash: "sha256:eng".to_owned(),
                prompt: "engineering persona".to_owned(),
                models: BTreeMap::new(),
                harness: None,
            }],
            Some("eng".to_owned()),
            vec!["/repo/tools".to_owned()],
        )
        .unwrap();
        let empty_registry = PersonaRegistry::new(Vec::new(), None, Vec::new()).unwrap();

        for (registry, expected_persona_id) in [
            (Some(&default_registry), Some("eng")),
            (Some(&empty_registry), None),
            (None, None),
        ] {
            let resolution = resolve_persona_selection(
                registry,
                Some("honk"),
                &SessionSandboxCapabilities::default_enabled(),
            )
            .unwrap();

            assert_eq!(resolution.persona_id.as_deref(), expected_persona_id);
            assert_eq!(
                resolution
                    .context
                    .as_ref()
                    .map(|context| context.persona_id.as_str()),
                expected_persona_id
            );
            assert_eq!(
                resolution.unavailable_requested_persona_id.as_deref(),
                Some("honk")
            );
        }
    }

    #[test]
    fn session_harness_precedence_is_explicit_existing_persona_default() {
        let pinned = HarnessType::ClaudeCode;
        // Explicit always wins, on both new and existing sessions.
        for requested in [HarnessType::Nanocode, HarnessType::Codex, HarnessType::Pi] {
            let selection = HarnessSelection::Explicit(requested.clone());
            assert_eq!(
                resolve_session_harness(&selection, None, Some(&pinned)),
                &requested
            );
            assert_eq!(
                resolve_session_harness(&selection, Some(&HarnessType::ClaudeCode), Some(&pinned)),
                &requested
            );
        }
        // Default keeps an existing session's harness over persona default and fallback.
        let default_codex = HarnessSelection::Default(HarnessType::Codex);
        assert_eq!(
            resolve_session_harness(&default_codex, Some(&HarnessType::Amp), Some(&pinned)),
            &HarnessType::Amp
        );
        // Default uses persona's harness on a new session.
        assert_eq!(
            resolve_session_harness(&default_codex, None, Some(&pinned)),
            &HarnessType::ClaudeCode
        );
        assert_eq!(
            resolve_session_harness(
                &HarnessSelection::Default(HarnessType::Nanocode),
                None,
                Some(&pinned)
            ),
            &HarnessType::ClaudeCode
        );
        assert_eq!(
            resolve_session_harness(&default_codex, None, Some(&HarnessType::Nanocode)),
            &HarnessType::Nanocode
        );
        // Default falls back when neither existing session nor persona sets a harness.
        assert_eq!(
            resolve_session_harness(&default_codex, None, None),
            &HarnessType::Codex
        );
    }

    #[test]
    fn legacy_mcp_tool_host_executions_are_recognized_by_metadata() {
        let now = OffsetDateTime::now_utc();
        let execution = |metadata: Value| SessionExecution {
            execution_id: "exe-1".to_owned(),
            idempotency_key: None,
            thread_key: ThreadKey::parse("mcp:prn_test").unwrap(),
            status: ExecutionStatus::Queued,
            metadata,
            error: None,
            created_at: now,
            updated_at: now,
            started_at: None,
            completed_at: None,
        };

        assert!(is_legacy_mcp_tool_host_execution(&execution(
            json!({"mcp_tool_host_call": true, "tool": "slack"})
        )));
        assert!(!is_legacy_mcp_tool_host_execution(&execution(json!({}))));
        assert!(!is_legacy_mcp_tool_host_execution(&execution(
            json!({"mcp_tool_host_call": false})
        )));
    }

    #[test]
    fn tool_host_thread_key_trims_principal_id() {
        assert_eq!(
            tool_host_thread_key(" prn_test ").unwrap().as_str(),
            "mcp:prn_test"
        );
    }

    #[test]
    fn turn_completed_without_answer_text_is_terminal() {
        let event = json!({
            "type": "turn.completed",
            "turn": {"id": "turn-1", "status": "completed"},
        });

        assert_eq!(
            terminal_output(&event, ""),
            Some(TerminalOutput::Completed {
                reason: "turn_completed",
                result_text: None
            })
        );
    }

    #[test]
    fn turn_completed_after_answer_text_is_terminal() {
        let delta = json!({
            "method": "item/agentMessage/delta",
            "params": {"turnId": "turn-1", "delta": "Final answer"},
        });
        let terminal = json!({
            "method": "turn/completed",
            "params": {"turn": {"id": "turn-1", "status": "completed"}},
        });

        assert!(matches!(
            output_line_final_answer_text(&delta),
            Some(FinalAnswerTextUpdate::Append(_))
        ));
        assert_eq!(
            terminal_output(&terminal, "Final answer"),
            Some(TerminalOutput::Completed {
                reason: "turn_completed",
                result_text: Some("Final answer".to_owned())
            })
        );
    }

    #[test]
    fn turn_completed_uses_completed_agent_message_text_when_terminal_is_empty() {
        let completed = json!({
            "type": "item.completed",
            "item": {
                "id": "msg-final",
                "type": "agentMessage",
                "phase": "final_answer",
                "text": "1. No new findings.\n\n2. No writes were used."
            }
        });
        let terminal = json!({
            "type": "turn.completed",
            "turn": {"id": "turn-1", "status": "completed"},
        });

        let Some(FinalAnswerTextUpdate::Replace(final_text)) =
            output_line_final_answer_text(&completed)
        else {
            panic!("completed agentMessage should replace final answer text")
        };
        assert_eq!(
            terminal_output(&terminal, &final_text),
            Some(TerminalOutput::Completed {
                reason: "turn_completed",
                result_text: Some("1. No new findings.\n\n2. No writes were used.".to_owned())
            })
        );
    }

    #[test]
    fn interrupted_turn_completed_without_answer_is_cancelled() {
        let event = json!({
            "type": "turn.completed",
            "turn": {"id": "turn-1", "status": "interrupted"},
        });

        assert_eq!(
            terminal_output(&event, ""),
            Some(TerminalOutput::Cancelled {
                reason: "turn_interrupted"
            })
        );
    }

    #[test]
    fn interrupted_turn_completed_after_answer_stays_terminal() {
        let event = json!({
            "method": "turn/completed",
            "params": {"turn": {"id": "turn-1", "status": "interrupted"}},
        });

        assert_eq!(
            terminal_output(&event, "Final answer"),
            Some(TerminalOutput::Cancelled {
                reason: "turn_interrupted"
            })
        );
    }

    #[test]
    fn interrupted_turn_after_commentary_is_cancelled() {
        let lines = [
            r#"{"method":"turn/started","params":{"threadId":"thread-1","turn":{"id":"turn-1","status":"inProgress"}}}"#,
            r#"{"method":"item/started","params":{"threadId":"thread-1","turnId":"turn-1","item":{"id":"omp-msg-1-0","type":"agentMessage","phase":"commentary","text":""}}}"#,
            r#"{"method":"item/agentMessage/delta","params":{"threadId":"thread-1","turnId":"turn-1","itemId":"omp-msg-1-0","delta":"Need to fix the failing test:"}}"#,
            r#"{"method":"item/completed","params":{"threadId":"thread-1","turnId":"turn-1","item":{"id":"omp-msg-1-0","type":"agentMessage","phase":"commentary","text":"Need to fix the failing test:"}}}"#,
            r#"{"method":"turn/completed","params":{"threadId":"thread-1","turn":{"id":"turn-1","status":"interrupted","error":null}}}"#,
        ]
        .map(str::to_owned);

        assert_eq!(
            terminal_output_from_lines(&lines),
            Some(TerminalOutput::Cancelled {
                reason: "turn_interrupted"
            })
        );
    }

    #[test]
    fn turn_failed_after_commentary_is_not_completed() {
        let lines = [
            r#"{"method":"item/started","params":{"threadId":"thread-1","turnId":"turn-1","item":{"id":"msg-1","type":"agentMessage","phase":null,"text":""}}}"#,
            r#"{"method":"item/agentMessage/delta","params":{"threadId":"thread-1","turnId":"turn-1","itemId":"msg-1","delta":"Need to fix the failing test:"}}"#,
            r#"{"method":"item/completed","params":{"threadId":"thread-1","turnId":"turn-1","item":{"id":"msg-1","type":"agentMessage","phase":"commentary","text":"Need to fix the failing test:"}}}"#,
            r#"{"method":"turn/completed","params":{"threadId":"thread-1","turn":{"id":"turn-1","status":"failed","error":{"message":"provider request failed","codexErrorInfo":null,"additionalDetails":null}}}}"#,
        ]
        .map(str::to_owned);

        assert!(matches!(
            terminal_output_from_lines(&lines),
            Some(TerminalOutput::Failed { .. })
        ));
    }

    #[test]
    fn terminal_result_completes_even_without_prior_delta() {
        let event = json!({
            "type": "result",
            "result": {"text": "Final answer"},
        });

        assert_eq!(
            terminal_output(&event, ""),
            Some(TerminalOutput::Completed {
                reason: "result",
                result_text: Some("Final answer".to_owned())
            })
        );
    }

    #[test]
    fn turn_done_carries_terminal_result_text() {
        let event = json!({
            "type": "turn.done",
            "result": "Final answer",
        });

        assert_eq!(
            terminal_output(&event, ""),
            Some(TerminalOutput::Completed {
                reason: "turn_done",
                result_text: Some("Final answer".to_owned())
            })
        );
    }

    #[test]
    fn turn_failed_is_terminal_failure() {
        let event = json!({
            "type": "turn.failed",
            "error": "sandbox exited",
        });

        assert_eq!(
            terminal_output(&event, ""),
            Some(TerminalOutput::Failed {
                error: "sandbox exited".to_owned()
            })
        );
    }

    #[test]
    fn retryable_codex_error_notification_is_not_terminal() {
        let event = json!({
            "method": "error",
            "params": {
                "error": {
                    "message": "Reconnecting... 1/5",
                    "additionalDetails": "stream disconnected before completion: provider error",
                    "codexErrorInfo": { "responseStreamDisconnected": { "httpStatusCode": null } }
                },
                "threadId": "thread-1",
                "turnId": "turn-1",
                "willRetry": true
            }
        });

        assert_eq!(terminal_output(&event, ""), None);
    }

    #[test]
    fn exhausted_codex_error_notification_is_terminal_with_nested_text() {
        let event = json!({
            "method": "error",
            "params": {
                "error": {
                    "message": "Reconnecting... 5/5",
                    "additionalDetails": "stream disconnected before completion: provider error",
                },
                "threadId": "thread-1",
                "turnId": "turn-1",
                "willRetry": false
            }
        });

        assert_eq!(
            terminal_output(&event, ""),
            Some(TerminalOutput::Failed {
                error: "Reconnecting... 5/5: stream disconnected before completion: provider error"
                    .to_owned()
            })
        );
    }

    #[test]
    fn nested_terminal_text_is_normalized() {
        let event = json!({
            "result": {
                "message": {
                    "content": [{"type": "text", "text": "Final answer"}],
                },
            },
        });

        assert_eq!(terminal_payload_text(&event), "Final answer");
    }

    #[test]
    fn stdout_state_first_token_detection_uses_answer_text() {
        let state = StdoutPumpState::default();
        let turn_started = json!({"type": "turn.started", "turn_id": "turn-1"});
        let delta = json!({
            "type": "item.agentMessage.delta",
            "turnId": "turn-1",
            "itemId": "msg-1",
            "delta": "Hello"
        });
        let terminal_result = json!({"type": "result", "result": {"text": "Done"}});

        assert!(!state.should_record_first_token("exe-1", Some(&turn_started)));
        assert!(state.should_record_first_token("exe-1", Some(&delta)));
        assert!(state.should_record_first_token("exe-2", Some(&terminal_result)));
    }

    #[test]
    fn terminal_failure_class_is_low_cardinality() {
        assert_eq!(
            terminal_failure_class("sandbox stdout closed before terminal output"),
            "sandbox_io"
        );
        assert_eq!(
            terminal_failure_class("execution orphaned by control plane restart"),
            "orphaned"
        );
        assert_eq!(
            terminal_failure_class("turn failed: model error"),
            "harness"
        );
    }

    /// The capacity classes have to win over `sandbox_io`, because that is
    /// exactly the string they arrive wrapped in.
    #[test]
    fn terminal_failure_class_separates_capacity_deaths_from_io() {
        let oom = sandbox_dead_detail(&SandboxStatus::Stopped, Some("OOMKilled"));
        assert_eq!(
            terminal_failure_class(&format!(
                "sandbox stdout closed before terminal output; {oom}"
            )),
            "oom"
        );
        assert_eq!(
            terminal_failure_class(&format!(
                "sandbox stdout closed before terminal output; {}",
                sandbox_dead_detail(&SandboxStatus::Stopped, Some("Evicted"))
            )),
            "evicted"
        );
        // Without a reason the classification is unchanged.
        assert_eq!(
            terminal_failure_class(&format!(
                "sandbox stdout closed before terminal output; {}",
                sandbox_dead_detail(&SandboxStatus::Created, None)
            )),
            "sandbox_io"
        );
    }

    #[test]
    fn sandbox_dead_detail_names_the_termination_reason() {
        assert_eq!(
            sandbox_dead_detail(&SandboxStatus::Stopped, Some("OOMKilled")),
            "sandbox no longer accepts io (status Stopped, reason OOMKilled)"
        );
        assert_eq!(
            sandbox_dead_detail(&SandboxStatus::Created, None),
            "sandbox no longer accepts io (status Created)"
        );
    }

    #[test]
    fn execution_metadata_preserves_idle_and_max_duration() {
        let metadata = execution_metadata(
            Some(json!({"source": "test"})),
            Some(2_000),
            Some(5_000),
            None,
        );

        assert_eq!(metadata["source"], "test");
        assert_eq!(metadata["idle_timeout_ms"], 2_000);
        assert_eq!(metadata["max_duration_ms"], 5_000);
    }

    #[test]
    fn execution_traceparent_reads_durable_execution_metadata() {
        let execution = session_execution(
            "exe-trace",
            ExecutionStatus::Running,
            json!({
                "centaur.traceparent":
                    "00-0123456789abcdef0123456789abcdef-1111111111111111-01"
            }),
        );

        assert_eq!(
            execution_traceparent(&execution),
            Some("00-0123456789abcdef0123456789abcdef-1111111111111111-01")
        );
    }

    #[test]
    fn idle_timeout_is_read_from_execution_metadata() {
        let execution = session_execution(
            "exe-idle",
            ExecutionStatus::Completed,
            json!({"idle_timeout_ms": 1500}),
        );

        assert_eq!(
            idle_timeout_from_execution(&execution),
            Some(Duration::from_millis(1500))
        );
    }

    #[test]
    fn max_duration_is_read_from_execution_metadata() {
        let execution = session_execution(
            "exe-max",
            ExecutionStatus::Running,
            json!({"max_duration_ms": 210_000}),
        );
        assert_eq!(
            max_duration_from_execution(&execution),
            Some(Duration::from_millis(210_000))
        );

        let missing = session_execution("exe-max", ExecutionStatus::Running, json!({}));
        assert_eq!(max_duration_from_execution(&missing), None);

        let wrong_type = session_execution(
            "exe-max",
            ExecutionStatus::Running,
            json!({"max_duration_ms": "210000"}),
        );
        assert_eq!(max_duration_from_execution(&wrong_type), None);

        let zero = session_execution(
            "exe-max",
            ExecutionStatus::Running,
            json!({"max_duration_ms": 0}),
        );
        assert_eq!(max_duration_from_execution(&zero), None);
    }

    #[test]
    fn duration_options_pass_none_through() {
        assert_eq!(duration_options(None, None).unwrap(), (None, None));
        assert_eq!(
            duration_options(Some(1_000), None).unwrap(),
            (Some(Duration::from_millis(1_000)), None)
        );
        assert_eq!(
            duration_options(None, Some(2_000)).unwrap(),
            (None, Some(Duration::from_millis(2_000)))
        );
    }

    #[test]
    fn duration_options_reject_zero_values() {
        assert!(duration_options(Some(0), None).is_err());
        assert!(duration_options(None, Some(0)).is_err());
    }

    #[test]
    fn duration_options_reject_idle_above_max() {
        let error = duration_options(Some(3_000), Some(2_000)).unwrap_err();
        assert!(error.to_string().contains("less than or equal to"));
        assert_eq!(
            duration_options(Some(2_000), Some(2_000)).unwrap(),
            (
                Some(Duration::from_millis(2_000)),
                Some(Duration::from_millis(2_000))
            )
        );
    }

    #[test]
    fn sandbox_capabilities_match_requires_default_enabled_when_existing_is_none() {
        let default_enabled = SessionSandboxCapabilities::default_enabled();
        assert!(sandbox_capabilities_match(None, &default_enabled));

        let restricted = SessionSandboxCapabilities {
            repo_cache: SessionRepoCacheAccess::None,
            observability_enabled: false,
        };
        assert!(!sandbox_capabilities_match(None, &restricted));

        assert!(sandbox_capabilities_match(
            Some(&default_enabled),
            &default_enabled
        ));
        assert!(!sandbox_capabilities_match(
            Some(&restricted),
            &default_enabled
        ));
    }

    #[test]
    fn redacts_sensitive_values_from_output_lines() {
        let line = r#"{"type":"item.completed","item":{"aggregatedOutput":"Authorization: Bearer sbx1.threadpayload.signature\nSANDBOX_TOKEN=sbx1.otherpayload.othersig\nSLACK_BOT_TOKEN=xoxb-1234567890-abcdef\n"}}"#;

        let redacted = redact_sensitive_text(line);

        assert!(!redacted.contains("sbx1.threadpayload.signature"));
        assert!(!redacted.contains("sbx1.otherpayload.othersig"));
        assert!(!redacted.contains("xoxb-1234567890-abcdef"));
        assert!(redacted.contains("Authorization: Bearer [REDACTED_TOKEN]"));
        assert!(redacted.contains("SANDBOX_TOKEN=[REDACTED_TOKEN]"));
        assert!(redacted.contains("SLACK_BOT_TOKEN=[REDACTED_TOKEN]"));
    }

    #[test]
    fn prefixed_token_redaction_preserves_ordinary_hyphenated_words() {
        let line = "risk-adjusted PnL improved while sk-proj-abcdefghijklmnopqrstuvwxyz123456 stayed hidden";

        let redacted = redact_sensitive_text(line);

        assert!(redacted.contains("risk-adjusted PnL improved"));
        assert!(!redacted.contains("sk-proj-abcdefghijklmnopqrstuvwxyz123456"));
        assert!(redacted.contains("[REDACTED_TOKEN] stayed hidden"));
    }

    #[test]
    fn idle_pause_requires_latest_terminal_execution_and_same_sandbox() {
        let session = session_with_sandbox("asbx-1");
        let completed = session_execution("exe-1", ExecutionStatus::Completed, json!({}));
        let running = session_execution("exe-1", ExecutionStatus::Running, json!({}));
        let newer = session_execution("exe-2", ExecutionStatus::Completed, json!({}));

        assert!(should_pause_idle_sandbox(
            &session,
            Some(&completed),
            "exe-1",
            "asbx-1"
        ));
        assert!(!should_pause_idle_sandbox(
            &session,
            Some(&running),
            "exe-1",
            "asbx-1"
        ));
        assert!(!should_pause_idle_sandbox(
            &session,
            Some(&newer),
            "exe-1",
            "asbx-1"
        ));
        assert!(!should_pause_idle_sandbox(
            &session,
            Some(&completed),
            "exe-1",
            "asbx-other"
        ));
    }

    #[test]
    fn existing_sandbox_action_repairs_or_replaces_non_attachable_assignments() {
        assert_eq!(
            existing_sandbox_action(&SandboxStatus::Running),
            ExistingSandboxAction::Reuse
        );
        assert_eq!(
            existing_sandbox_action(&SandboxStatus::Suspended),
            ExistingSandboxAction::ResumeOrReplace
        );
        assert_eq!(
            existing_sandbox_action(&SandboxStatus::Created),
            ExistingSandboxAction::ResumeOrReplace
        );
        assert_eq!(
            existing_sandbox_action(&SandboxStatus::Stopped),
            ExistingSandboxAction::Replace
        );
        assert_eq!(
            existing_sandbox_action(&SandboxStatus::Gone),
            ExistingSandboxAction::Replace
        );
        assert_eq!(
            existing_sandbox_action(&SandboxStatus::Unknown("rollout missing".to_owned())),
            ExistingSandboxAction::Replace
        );
    }

    #[test]
    fn steering_startup_retries_only_transient_sandbox_errors() {
        let not_ready =
            SessionRuntimeError::Sandbox(SandboxError::NotReady("sandbox starting".to_owned()));
        let not_found = SessionRuntimeError::Sandbox(SandboxError::NotFound("asbx-1".to_owned()));
        let io = SessionRuntimeError::Sandbox(SandboxError::io("stdin closed"));
        let store = SessionRuntimeError::Store(SessionStoreError::NotFound {
            thread_key: "cli:test".to_owned(),
        });

        assert!(is_transient_steering_startup_error(&not_ready));
        assert!(is_transient_steering_startup_error(&not_found));
        assert!(!is_transient_steering_startup_error(&io));
        assert!(!is_transient_steering_startup_error(&store));
    }

    #[test]
    fn stdout_state_drops_late_output_from_inactive_turn() {
        let mut state = StdoutPumpState::default();
        let started = r#"{"type":"turn.started","turn_id":"turn-old"}"#;
        let delta = r#"{"type":"item.agentMessage.delta","turnId":"turn-old","itemId":"msg-old","delta":"late"}"#;

        assert_eq!(
            state.execution_for_line(Some("exe-old"), started),
            Some("exe-old".to_owned())
        );
        assert_eq!(state.execution_for_line(None, delta), None);
        assert_eq!(state.execution_for_line(Some("exe-new"), delta), None);
    }

    #[test]
    fn stdout_state_uses_final_agent_message_when_turn_completed_is_textless() {
        let mut state = StdoutPumpState::default();
        let started = r#"{"type":"turn.started","turn_id":"turn-1"}"#;
        let delta = r#"{"type":"item.agentMessage.delta","turnId":"turn-1","itemId":"msg-final","delta":"draft"}"#;
        let completed = r#"{"type":"item.completed","item":{"id":"msg-final","type":"agentMessage","phase":"final_answer","text":"Final canonical answer."}}"#;
        let terminal =
            r#"{"type":"turn.completed","turn":{"id":"turn-1","status":"completed"},"usage":null}"#;

        assert_eq!(
            state.execution_for_line(Some("exe-1"), started),
            Some("exe-1".to_owned())
        );
        assert_eq!(state.observe("exe-1", delta), None);
        assert_eq!(state.observe("exe-1", completed), None);
        assert_eq!(
            state.observe("exe-1", terminal),
            Some(TerminalOutput::Completed {
                reason: "turn_completed",
                result_text: Some("Final canonical answer.".to_owned())
            })
        );
    }

    #[test]
    fn stdout_state_ignores_commentary_deltas() {
        let mut state = StdoutPumpState::default();
        for line in [
            r#"{"method":"turn/started","params":{"threadId":"thread-1","turn":{"id":"turn-1","status":"inProgress"}}}"#,
            r#"{"method":"item/started","params":{"threadId":"thread-1","turnId":"turn-1","item":{"id":"msg-1","type":"agentMessage","phase":null,"text":""}}}"#,
            r#"{"method":"item/agentMessage/delta","params":{"threadId":"thread-1","turnId":"turn-1","itemId":"msg-1","delta":"Need to fix the failing test:"}}"#,
            r#"{"method":"item/started","params":{"threadId":"thread-1","turnId":"turn-1","item":{"id":"msg-2","type":"agentMessage","phase":null,"text":""}}}"#,
            r#"{"method":"item/agentMessage/delta","params":{"threadId":"thread-1","turnId":"turn-1","itemId":"msg-2","delta":"The failing test is fixed."}}"#,
            r#"{"method":"item/completed","params":{"threadId":"thread-1","turnId":"turn-1","item":{"id":"msg-1","type":"agentMessage","phase":"commentary","text":"Need to fix the failing test:"}}}"#,
        ] {
            assert_eq!(
                state.execution_for_line(Some("exe-1"), line),
                Some("exe-1".to_owned())
            );
            assert_eq!(state.observe("exe-1", line), None);
        }
        let terminal = r#"{"method":"turn/completed","params":{"threadId":"thread-1","turn":{"id":"turn-1","status":"completed","error":null}}}"#;

        assert_eq!(
            state.execution_for_line(Some("exe-1"), terminal),
            Some("exe-1".to_owned())
        );
        assert_eq!(
            state.observe("exe-1", terminal),
            Some(TerminalOutput::Completed {
                reason: "turn_completed",
                result_text: Some("The failing test is fixed.".to_owned())
            })
        );
    }

    #[test]
    fn steering_input_lines_forward_only_user_messages() {
        let thread_key = ThreadKey::parse("cli:test-steering").unwrap();
        let messages = vec![
            SessionMessageInput {
                client_message_id: None,
                role: MessageRole::User,
                parts: vec![json!({"type": "text", "text": "steer now"})],
                metadata: json!({"platform": "test"}),
            },
            SessionMessageInput {
                client_message_id: None,
                role: MessageRole::Assistant,
                parts: vec![json!({"type": "text", "text": "do not echo assistant"})],
                metadata: json!({}),
            },
        ];
        let message_ids = vec!["msg-user".to_owned(), "msg-assistant".to_owned()];

        let lines = steering_input_lines(&thread_key, &messages, &message_ids);
        assert_eq!(lines.len(), 1);

        let value: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(value["type"], "user");
        assert_eq!(value["thread_key"], "cli:test-steering");
        assert_eq!(value["trace_metadata"]["action"], "steer_active_execution");
        assert_eq!(value["trace_metadata"]["message_id"], "msg-user");
        assert_eq!(value["client_user_message_id"], "msg-user");
        assert_eq!(value["message"]["content"][0]["text"], "steer now");
    }

    #[test]
    fn stdout_pump_logs_each_dropped_turn_once() {
        let mut state = StdoutPumpState::default();
        assert!(state.first_drop_for_turn("turn-1"));
        assert!(!state.first_drop_for_turn("turn-1"));
        assert!(state.first_drop_for_turn("turn-2"));
    }

    #[test]
    fn harness_thread_id_is_extracted_from_thread_started_output() {
        assert_eq!(
            harness_thread_id_from_output_line(
                r#"{"type":"thread.started","thread_id":"codex-thread-1"}"#
            ),
            Some("codex-thread-1".to_owned())
        );
        assert_eq!(
            harness_thread_id_from_output_line(
                r#"{"type":"thread.started","threadId":"codex-thread-2"}"#
            ),
            Some("codex-thread-2".to_owned())
        );
        assert_eq!(
            harness_thread_id_from_output_line(r#"{"type":"turn.started","turn_id":"turn-1"}"#),
            None
        );
    }

    #[test]
    fn codex_workload_applies_mounts_to_sandbox_spec() {
        let workload = SandboxWorkloadMode::codex_app_server(
            "centaur-agent:latest",
            [("CENTAUR_API_URL".to_owned(), "http://api:8000".to_owned())],
            HarnessType::Codex,
        )
        .mount(
            Mount::new(
                MountKind::Bind {
                    source_path: "/host/github".to_owned(),
                },
                "/home/agent/github",
            )
            .read_only(),
        );
        let thread_key = ThreadKey::parse("chat:C123:1780000000.000000").unwrap();

        let spec = workload.spec(&thread_key, &HarnessType::Codex, None);

        assert_eq!(spec.mounts.len(), 1);
        assert_eq!(spec.mounts[0].target_path, "/home/agent/github");
        assert!(spec.mounts[0].read_only);
        assert_eq!(
            spec.mounts[0].kind,
            MountKind::Bind {
                source_path: "/host/github".to_owned(),
            }
        );
    }

    #[test]
    fn codex_workload_applies_resources_to_session_and_warm_specs() {
        let resources = ResourceRequirements::new()
            .request("cpu", "500m")
            .limit("memory", "4Gi");
        let workload = SandboxWorkloadMode::codex_app_server(
            "centaur-agent:latest",
            Vec::new(),
            HarnessType::Codex,
        )
        .resources(resources.clone());
        let thread_key = ThreadKey::parse("chat:C123:1780000000.000000").unwrap();

        let spec = workload.spec(&thread_key, &HarnessType::Codex, None);
        assert_eq!(spec.resources, Some(resources.clone()));
        assert_eq!(
            workload.warm_spec(&HarnessType::Codex, None).resources,
            Some(resources)
        );

        let unconstrained = SandboxWorkloadMode::codex_app_server(
            "centaur-agent:latest",
            Vec::new(),
            HarnessType::Codex,
        );
        let spec = unconstrained.spec(&thread_key, &HarnessType::Codex, None);
        assert_eq!(spec.resources, None);
    }

    #[test]
    fn codex_workload_reflects_resolved_persona_in_sandbox_spec() {
        let workload = SandboxWorkloadMode::codex_app_server(
            "centaur-agent:latest",
            [("AGENT_PERSONA".to_owned(), "stale".to_owned())],
            HarnessType::Codex,
        );
        let thread_key = ThreadKey::parse("chat:C123:1780000000.000000").unwrap();
        let persona = test_persona_context("eng");
        let expected_prompt_hash = persona.prompt_hash.clone();

        let spec = workload.spec(&thread_key, &HarnessType::Codex, Some(&persona));

        assert_eq!(env_value(&spec, "AGENT_PERSONA"), Some("eng"));
        assert_eq!(env_value(&spec, "CENTAUR_PERSONA_ID"), Some("eng"));
        assert_eq!(spec.files.len(), 1);
        assert_eq!(spec.files[0].target_path, "/home/agent/AGENTS_PERSONA.md");
        assert_eq!(spec.files[0].contents, "eng persona prompt");
        assert_eq!(
            env_value(&spec, "CENTAUR_PERSONA_PROMPT_HASH"),
            Some(expected_prompt_hash.as_str())
        );
        assert_eq!(
            env_value(&spec, "CENTAUR_PERSONA_SOURCE_REF"),
            Some("abc123")
        );
        assert_eq!(
            env_value(
                &workload.warm_spec(&HarnessType::Codex, None),
                "AGENT_PERSONA"
            ),
            None
        );
        assert!(
            workload
                .warm_spec(&HarnessType::Codex, None)
                .files
                .is_empty()
        );
    }

    #[test]
    fn codex_warm_spec_starts_profileless() {
        let workload = SandboxWorkloadMode::codex_app_server(
            "centaur-agent:latest",
            [("CENTAUR_API_URL".to_owned(), "http://api:8000".to_owned())],
            HarnessType::Codex,
        );
        let thread_key = ThreadKey::parse("chat:C123:1780000000.000000").unwrap();

        let claimed_spec = workload.spec(&thread_key, &HarnessType::ClaudeCode, None);
        let warm_spec = workload.warm_spec(&HarnessType::Codex, None);

        assert_eq!(
            env_value(&claimed_spec, "CENTAUR_THREAD_KEY"),
            Some(thread_key.as_str())
        );
        assert_eq!(env_value(&warm_spec, "CENTAUR_THREAD_KEY"), None);
    }

    #[test]
    fn codex_workload_pins_harness_via_container_args() {
        let workload = SandboxWorkloadMode::codex_app_server(
            "centaur-agent:latest",
            Vec::new(),
            HarnessType::Codex,
        );
        let thread_key = ThreadKey::parse("chat:C123:1780000000.000000").unwrap();

        let codex_spec = workload.spec(&thread_key, &HarnessType::Codex, None);
        let claude_spec = workload.spec(&thread_key, &HarnessType::ClaudeCode, None);
        let amp_spec = workload.spec(&thread_key, &HarnessType::Amp, None);
        let pi_spec = workload.spec(&thread_key, &HarnessType::Pi, None);
        let omp_spec = workload.spec(&thread_key, &HarnessType::Omp, None);

        assert_eq!(codex_spec.args, vec!["harness-server", "codex"]);
        assert_eq!(claude_spec.args, vec!["harness-server", "claude-code"]);
        assert_eq!(amp_spec.args, vec!["harness-server", "amp"]);
        assert_eq!(pi_spec.args, vec!["harness-server", "pi"]);
        assert_eq!(omp_spec.args, vec!["harness-server", "omp"]);
        // The image entrypoint must be preserved: only CMD is overridden.
        assert_eq!(codex_spec.command, None);
    }

    #[test]
    fn codex_workload_labels_session_sandbox_for_observability() {
        let workload = SandboxWorkloadMode::codex_app_server(
            "centaur-agent:latest",
            Vec::new(),
            HarnessType::Codex,
        );
        let thread_key = ThreadKey::parse("chat:C123:1780000000.000000").unwrap();

        let spec = workload.spec(&thread_key, &HarnessType::ClaudeCode, None);

        assert_eq!(
            spec.labels.get("centaur.ai/component").map(String::as_str),
            Some("session-sandbox")
        );
        assert_eq!(
            spec.labels.get("centaur.ai/harness").map(String::as_str),
            Some("claudecode")
        );
    }

    #[test]
    fn warm_spec_boots_the_pool_harness() {
        let workload = SandboxWorkloadMode::codex_app_server(
            "centaur-agent:latest",
            Vec::new(),
            HarnessType::Codex,
        );

        assert_eq!(
            workload.warm_spec(&HarnessType::ClaudeCode, None).args,
            vec!["harness-server", "claude-code"],
            "a warm pool boots its own harness, not the workload default"
        );
    }

    #[test]
    fn persona_model_overrides_requested_model_and_provider_on_user_turns() {
        let lines = input_lines_with_persona_model(
            vec![
                r#"{"type":"user","reasoning":"high"}"#.to_owned(),
                r#"{"type":"user","model":"pinned","reasoning":"high"}"#.to_owned(),
                r#"{"type":"user","model":"explicit","provider":"amazon-bedrock","reasoning":"ultra"}"#
                    .to_owned(),
                r#"{"type":"control","provider":"amazon-bedrock"}"#.to_owned(),
                "raw".to_owned(),
            ],
            "pinned",
        );
        let selections = lines
            .iter()
            .map(|line| {
                serde_json::from_str::<Value>(line).ok().map(|value| {
                    ["model", "provider", "reasoning"].map(|key| value.get(key).cloned())
                })
            })
            .collect::<Vec<_>>();

        assert_eq!(
            selections,
            [
                Some([Some(json!("pinned")), None, Some(json!("high"))]),
                Some([Some(json!("pinned")), None, Some(json!("high"))]),
                // The effort was chosen for the replaced model.
                Some([Some(json!("pinned")), None, None]),
                Some([None, Some(json!("amazon-bedrock")), None]),
                None,
            ]
        );
    }

    #[test]
    fn input_line_with_session_context_enriches_json_objects() {
        let thread_key = ThreadKey::parse("chat:C123:1780000000.000000").unwrap();
        let trace = SessionTraceContext::new(None, None);

        let line = input_line_with_session_context(&thread_key, &trace, r#"{"type":"user"}"#);
        let value: Value = serde_json::from_str(&line).unwrap();

        assert_eq!(value["type"], "user");
        assert_eq!(value["thread_key"], thread_key.as_str());
        assert!(value.get("trace_id").is_none());
        // Without an OpenTelemetry layer there is no execution context to forward.
        assert!(value.get("traceparent").is_none());
        assert!(value.get("session_context").is_none());
    }

    #[test]
    fn input_line_injects_bounded_execution_trace_metadata() {
        let thread_key = ThreadKey::parse("test:trace-metadata").unwrap();
        let trace = SessionTraceContext::for_execution(
            None,
            Some("00-0123456789abcdef0123456789abcdef-1111111111111111-01".to_owned()),
            Some("exe-123"),
        );

        let line = input_line_with_session_context(
            &thread_key,
            &trace,
            r#"{"type":"user","trace_metadata":{"action":"execute"}}"#,
        );
        let value: Value = serde_json::from_str(&line).unwrap();

        assert_eq!(value["trace_metadata"]["execution_id"], "exe-123");
        assert_eq!(value["trace_metadata"]["action"], "execute");
    }

    #[test]
    fn input_line_with_session_context_adds_slack_thread_context() {
        let thread_key = ThreadKey::parse("slack:T123:C123:1780000000.000000").unwrap();
        let trace = SessionTraceContext::new(None, None);

        let line = input_line_with_session_context(&thread_key, &trace, r#"{"type":"user"}"#);
        let value: Value = serde_json::from_str(&line).unwrap();

        assert_eq!(value["session_context"]["platform"], "slack");
        assert_eq!(value["session_context"]["slack"]["channel_id"], "C123");
        assert_eq!(
            value["session_context"]["slack"]["thread_ts"],
            "1780000000.000000"
        );
    }

    #[test]
    fn input_line_with_session_context_adds_discord_thread_context() {
        let thread_key = ThreadKey::parse("discord:111:222:333").unwrap();
        let trace = SessionTraceContext::new(None, None);

        let line = input_line_with_session_context(&thread_key, &trace, r#"{"type":"user"}"#);
        let value: Value = serde_json::from_str(&line).unwrap();

        assert_eq!(value["session_context"]["platform"], "discord");
        assert_eq!(value["session_context"]["discord"]["guild_id"], "111");
        assert_eq!(value["session_context"]["discord"]["channel_id"], "222");
        assert_eq!(value["session_context"]["discord"]["thread_id"], "333");
        assert!(value["session_context"].get("slack").is_none());
    }

    #[test]
    fn input_line_with_session_context_adds_linear_thread_context() {
        let thread_key = ThreadKey::parse("linear:ISSUE:s:SESS").unwrap();
        let trace = SessionTraceContext::new(None, None);

        let line = input_line_with_session_context(&thread_key, &trace, r#"{"type":"user"}"#);
        let value: Value = serde_json::from_str(&line).unwrap();

        assert_eq!(value["session_context"]["platform"], "linear");
        assert_eq!(value["session_context"]["linear"]["issue_id"], "ISSUE");
        assert_eq!(
            value["session_context"]["linear"]["agent_session_id"],
            "SESS"
        );
        // No comment in this key, so the optional field is omitted entirely.
        assert!(
            value["session_context"]["linear"]
                .get("comment_id")
                .is_none()
        );
    }

    #[test]
    fn input_line_with_session_context_adds_github_thread_context() {
        let thread_key = ThreadKey::parse("github:0xSplits/centaur:704:rc:99").unwrap();
        let trace = SessionTraceContext::new(None, None);

        let line = input_line_with_session_context(&thread_key, &trace, r#"{"type":"user"}"#);
        let value: Value = serde_json::from_str(&line).unwrap();

        assert_eq!(value["session_context"]["platform"], "github");
        assert_eq!(value["session_context"]["github"]["owner"], "0xSplits");
        assert_eq!(value["session_context"]["github"]["repo"], "centaur");
        assert_eq!(value["session_context"]["github"]["number"], 704);
        assert_eq!(value["session_context"]["github"]["kind"], "pr");
        assert_eq!(value["session_context"]["github"]["review_comment_id"], 99);
    }

    #[test]
    fn input_line_with_session_context_preserves_existing_session_context() {
        let thread_key = ThreadKey::parse("slack:T123:C123:1780000000.000000").unwrap();
        let trace = SessionTraceContext::new(None, None);

        let line = input_line_with_session_context(
            &thread_key,
            &trace,
            r#"{"type":"user","session_context":{"requester":{"github_handle":"@ada"},"platform":"custom"}}"#,
        );
        let value: Value = serde_json::from_str(&line).unwrap();

        assert_eq!(
            value["session_context"]["requester"]["github_handle"],
            "@ada"
        );
        assert_eq!(value["session_context"]["platform"], "custom");
        assert_eq!(value["session_context"]["slack"]["channel_id"], "C123");
    }

    #[test]
    fn input_line_with_session_context_preserves_existing_fields_and_non_json() {
        let thread_key = ThreadKey::parse("chat:C123:1780000000.000000").unwrap();
        let trace = SessionTraceContext {
            traceparent: Some("00-0123456789abcdef0123456789abcdef-0123456789abcdef-01".to_owned()),
            execution_id: None,
        };

        let line = input_line_with_session_context(
            &thread_key,
            &trace,
            r#"{"type":"user","thread_key":"chat:existing","trace_id":"caller-trace"}"#,
        );
        let value: Value = serde_json::from_str(&line).unwrap();

        assert_eq!(value["thread_key"], "chat:existing");
        assert!(value.get("trace_id").is_none());
        assert_eq!(
            value["traceparent"],
            "00-0123456789abcdef0123456789abcdef-0123456789abcdef-01"
        );
        assert_eq!(
            input_line_with_session_context(&thread_key, &trace, "raw"),
            "raw"
        );
    }

    #[test]
    fn input_line_prepends_discord_chat_surface_note_to_user_content() {
        let thread_key = ThreadKey::parse("discord:111:222:333").unwrap();
        let trace = SessionTraceContext::new(None, None);

        let line = input_line_with_session_context(
            &thread_key,
            &trace,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}"#,
        );
        let value: Value = serde_json::from_str(&line).unwrap();
        let content = value["message"]["content"].as_array().unwrap();

        // The note is prepended ahead of the original parts, which are preserved.
        assert_eq!(content.len(), 2);
        let note = content[0]["text"].as_str().unwrap();
        assert!(note.contains("Discord"));
        assert!(note.contains("222"));
        assert_eq!(content[1]["text"], "hi");
    }

    #[test]
    fn input_line_prepends_slack_channel_tool_policy_to_user_content() {
        let thread_key = ThreadKey::parse("slack:C123:123.456").unwrap();
        let trace = SessionTraceContext::new(None, None);

        let line = input_line_with_session_context(
            &thread_key,
            &trace,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}"#,
        );
        let value: Value = serde_json::from_str(&line).unwrap();
        let content = value["message"]["content"].as_array().unwrap();

        assert_eq!(content.len(), 2);
        let note = content[0]["text"].as_str().unwrap();
        assert!(note.contains("Slack channel"));
        assert!(note.contains("use proxied methods"));
        assert_eq!(content[1]["text"], "hi");
    }

    #[test]
    fn input_line_prepends_slack_dm_tool_policy_to_user_content() {
        let thread_key = ThreadKey::parse("slack:D123:123.456").unwrap();
        let trace = SessionTraceContext::new(None, None);

        let line = input_line_with_session_context(
            &thread_key,
            &trace,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}"#,
        );
        let value: Value = serde_json::from_str(&line).unwrap();
        let content = value["message"]["content"].as_array().unwrap();

        assert_eq!(content.len(), 2);
        let note = content[0]["text"].as_str().unwrap();
        assert!(note.contains("Slack DM"));
        assert!(note.contains("use direct (`*-direct`) methods"));
        assert_eq!(content[1]["text"], "hi");
    }

    #[test]
    fn input_line_prepends_linear_chat_surface_note_to_user_content() {
        let thread_key = ThreadKey::parse("linear:ISSUE:s:SESS").unwrap();
        let trace = SessionTraceContext::new(None, None);

        let line = input_line_with_session_context(
            &thread_key,
            &trace,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}"#,
        );
        let value: Value = serde_json::from_str(&line).unwrap();
        let content = value["message"]["content"].as_array().unwrap();

        assert_eq!(content.len(), 2);
        let note = content[0]["text"].as_str().unwrap();
        assert!(note.contains("Linear"));
        assert!(note.contains("ISSUE"));
        assert_eq!(content[1]["text"], "hi");
    }

    #[test]
    fn input_line_prepends_github_chat_surface_note_to_user_content() {
        let thread_key = ThreadKey::parse("github:0xSplits/centaur:issue:12").unwrap();
        let trace = SessionTraceContext::new(None, None);

        let line = input_line_with_session_context(
            &thread_key,
            &trace,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}"#,
        );
        let value: Value = serde_json::from_str(&line).unwrap();
        let content = value["message"]["content"].as_array().unwrap();

        assert_eq!(content.len(), 2);
        let note = content[0]["text"].as_str().unwrap();
        assert!(note.contains("GitHub"));
        assert!(note.contains("0xSplits/centaur#12"));
        assert_eq!(content[1]["text"], "hi");
    }

    #[test]
    fn input_line_leaves_content_untouched_without_a_chat_destination() {
        // A non-platform thread key resolves to no destination, so nothing is added.
        let thread_key = ThreadKey::parse("cli:test").unwrap();
        let trace = SessionTraceContext::new(None, None);

        let line = input_line_with_session_context(
            &thread_key,
            &trace,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}"#,
        );
        let value: Value = serde_json::from_str(&line).unwrap();
        let content = value["message"]["content"].as_array().unwrap();

        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["text"], "hi");
    }

    #[test]
    fn proxy_labels_from_session_metadata_use_centaur_slack_keys() {
        let thread_key = ThreadKey::parse("slack:T123:C123:1700000000.000000").unwrap();
        let labels = proxy_labels_from_session_metadata(
            &thread_key,
            &json!({
                "slack_user_id": "U123",
                "slack_team_id": "T123",
                "slack_channel_id": "C456",
                "slack_user_email": "ada@example.com"
            }),
        );

        assert_eq!(
            labels,
            BTreeMap::from([
                ("centaur.slack_channel_id".to_owned(), "C456".to_owned()),
                ("centaur.slack_team_id".to_owned(), "T123".to_owned()),
                ("centaur.slack_user_id".to_owned(), "U123".to_owned()),
            ])
        );
    }

    #[test]
    fn proxy_labels_from_session_metadata_does_not_infer_slack_channel_for_linear_keys() {
        let thread_key = ThreadKey::parse("linear:CEN-123:s:agent-session").unwrap();
        let labels = proxy_labels_from_session_metadata(
            &thread_key,
            &json!({
                "slack_user_id": "U123",
                "slack_team_id": "T123",
            }),
        );

        assert_eq!(
            labels,
            BTreeMap::from([
                ("centaur.slack_team_id".to_owned(), "T123".to_owned()),
                ("centaur.slack_user_id".to_owned(), "U123".to_owned()),
            ])
        );
    }

    fn session_with_sandbox(sandbox_id: &str) -> Session {
        let thread_key = ThreadKey::parse("cli:test-idle").unwrap();
        let now = OffsetDateTime::now_utc();
        Session {
            thread_key,
            title: None,
            sandbox_id: Some(sandbox_id.to_owned()),
            sandbox_capabilities: None,
            harness_type: HarnessType::Codex,
            harness_thread_id: None,
            persona_id: None,
            status: SessionStatus::Idle,
            iron_control_principal: None,
            proxy_labels: BTreeMap::new(),
            sandbox_last_active_at: Some(now),
            created_at: now,
            updated_at: now,
        }
    }

    fn session_execution(
        execution_id: &str,
        status: ExecutionStatus,
        metadata: serde_json::Value,
    ) -> SessionExecution {
        let thread_key = ThreadKey::parse("cli:test-idle").unwrap();
        let now = OffsetDateTime::now_utc();
        SessionExecution {
            execution_id: execution_id.to_owned(),
            idempotency_key: None,
            thread_key,
            status,
            metadata,
            error: None,
            created_at: now,
            updated_at: now,
            started_at: Some(now),
            completed_at: Some(now),
        }
    }

    pub(super) fn env_value<'a>(spec: &'a SandboxSpec, name: &str) -> Option<&'a str> {
        spec.env
            .iter()
            .find(|env| env.name == name)
            .map(|env| env.value.as_str())
    }

    fn test_persona_context(persona_id: &str) -> PersonaContext {
        let prompt = format!("{persona_id} persona prompt");
        PersonaContext {
            persona_id: persona_id.to_owned(),
            source_root: "/repo/tools".to_owned(),
            source_path: format!("/repo/tools/personas/{persona_id}"),
            source_ref: Some("abc123".to_owned()),
            prompt_hash: format!("sha256:{}", hex::encode(Sha256::digest(prompt.as_bytes()))),
            prompt,
            defaulted: false,
            overlay_chain: vec!["/repo/tools".to_owned()],
        }
    }
}

/// Integration tests for orphaned-execution adoption. They need a real
/// Postgres; set `SESSION_RUNTIME_TEST_DATABASE_URL` to run them (they skip
/// silently otherwise, mirroring `ABSURD_TEST_DATABASE_URL` in absurd-sdk).
#[cfg(test)]
mod adoption_tests {
    use std::{
        collections::{BTreeMap, BTreeSet},
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use centaur_sandbox_core::{ObservedSandbox, SandboxHandle, SandboxIo, SandboxResult};
    use tokio::{
        io::{AsyncWriteExt, DuplexStream},
        time::timeout,
    };

    use super::*;

    /// The adoption scan is database-wide, so concurrently running tests
    /// would adopt each other's executions. Serialize the module; every test
    /// fully terminalizes its own executions before releasing the lock.
    static TEST_LOCK: Mutex<()> = Mutex::const_new(());

    #[derive(Clone, Copy)]
    struct TestSessionPrincipalRegistrar;

    #[derive(Clone, Copy)]
    pub(crate) struct AdmissionProbeRegistrar;

    /// Fails every principal lookup, as when iron-control is unreachable.
    #[derive(Clone, Copy)]
    struct UnreachablePolicyRegistrar;

    #[async_trait::async_trait]
    impl SessionPrincipalRegistrar for UnreachablePolicyRegistrar {
        async fn register_session(
            &self,
            _thread_key: &str,
            _metadata: Option<&Value>,
            _create_if_missing: bool,
        ) -> Result<Principal, IronControlError> {
            Ok(test_principal("prn_test"))
        }

        async fn register_requester(
            &self,
            _thread_key: &str,
            _metadata: Option<&Value>,
            _create_if_missing: bool,
        ) -> Result<Option<Principal>, IronControlError> {
            Ok(None)
        }

        async fn get_principal(&self, principal: &str) -> Result<Principal, IronControlError> {
            let _ = principal;
            Err(IronControlError::ConsoleDb(
                centaur_console_db::Error::Database(sqlx::Error::PoolTimedOut),
            ))
        }
    }

    #[async_trait::async_trait]
    impl SessionPrincipalRegistrar for AdmissionProbeRegistrar {
        async fn register_session(
            &self,
            _thread_key: &str,
            _metadata: Option<&Value>,
            create_if_missing: bool,
        ) -> Result<Principal, IronControlError> {
            if create_if_missing {
                Err(IronControlError::PrincipalDerivation(
                    centaur_iron_control::PrincipalDerivationError::MissingSlackTeamId,
                ))
            } else {
                Err(IronControlError::SessionPrincipalNotPreapproved {
                    foreign_id: "slack-channel-t123-c123".to_owned(),
                })
            }
        }

        async fn register_requester(
            &self,
            _thread_key: &str,
            _metadata: Option<&Value>,
            _create_if_missing: bool,
        ) -> Result<Option<Principal>, IronControlError> {
            Ok(None)
        }

        async fn get_principal(&self, principal: &str) -> Result<Principal, IronControlError> {
            Ok(test_principal(principal))
        }
    }

    #[async_trait::async_trait]
    impl SessionPrincipalRegistrar for TestSessionPrincipalRegistrar {
        async fn register_session(
            &self,
            _thread_key: &str,
            _metadata: Option<&Value>,
            _create_if_missing: bool,
        ) -> Result<Principal, IronControlError> {
            Ok(test_principal("prn_test"))
        }

        async fn register_requester(
            &self,
            _thread_key: &str,
            _metadata: Option<&Value>,
            _create_if_missing: bool,
        ) -> Result<Option<Principal>, IronControlError> {
            Ok(None)
        }

        async fn get_principal(&self, principal: &str) -> Result<Principal, IronControlError> {
            Ok(test_principal(principal))
        }
    }

    fn test_principal(id: &str) -> Principal {
        Principal {
            id: id.to_owned(),
            foreign_id: Some("test".to_owned()),
            name: "Test".to_owned(),
            labels: BTreeMap::new(),
            sandbox_observability_enabled: true,
        }
    }

    #[tokio::test]
    async fn preapproved_admission_disables_principal_creation_before_store_access() {
        let pool =
            sqlx::PgPool::connect_lazy("postgres://postgres:postgres@localhost/centaur_test")
                .expect("create lazy pool");
        let runtime = SessionRuntime::new(
            PgSessionStore::new(pool),
            SandboxRuntime::backend(
                Arc::new(crate::adoption_tests::MockBackend::new(
                    SandboxStatus::Running,
                    Vec::new(),
                )),
                SandboxSpec::new("test"),
            ),
            crate::adoption_tests::AdmissionProbeRegistrar,
        )
        .with_session_principal_admission(SessionPrincipalAdmission::Preapproved);

        let error = runtime
            .create_or_get_admitted_session(
                &ThreadKey::try_from("slack:T123:C123:1773364194.179929".to_owned()).unwrap(),
                &HarnessType::Codex,
                None,
                None,
                HarnessConflictPolicy::Reject,
            )
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            SessionRuntimeError::IronControl(
                IronControlError::SessionPrincipalNotPreapproved { .. }
            )
        ));
    }

    #[tokio::test]
    async fn internal_sessions_keep_automatic_principal_creation() {
        let pool =
            sqlx::PgPool::connect_lazy("postgres://postgres:postgres@localhost/centaur_test")
                .expect("create lazy pool");
        let runtime = SessionRuntime::new(
            PgSessionStore::new(pool),
            SandboxRuntime::backend(
                Arc::new(crate::adoption_tests::MockBackend::new(
                    SandboxStatus::Running,
                    Vec::new(),
                )),
                SandboxSpec::new("test"),
            ),
            crate::adoption_tests::AdmissionProbeRegistrar,
        )
        .with_session_principal_admission(SessionPrincipalAdmission::Preapproved);

        let error = runtime
            .create_or_get_session(
                &ThreadKey::try_from("workflow:internal:test".to_owned()).unwrap(),
                &HarnessType::Codex,
                None,
                None,
                HarnessConflictPolicy::Reject,
            )
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            SessionRuntimeError::IronControl(IronControlError::PrincipalDerivation(_))
        ));
    }

    type ProxyEnsure = (String, String, Option<String>, BTreeMap<String, String>);

    pub(crate) struct MockBackend {
        ios: Mutex<VecDeque<SandboxIo>>,
        recorded_output: std::sync::Mutex<Vec<String>>,
        open_count: AtomicUsize,
        create_started: tokio::sync::Notify,
        create_gate: std::sync::Mutex<Option<Arc<tokio::sync::Notify>>>,
        status: std::sync::Mutex<SandboxStatus>,
        reason: std::sync::Mutex<Option<String>>,
        instance_id: std::sync::Mutex<String>,
        created_observed: tokio::sync::Notify,
        observed_statuses: std::sync::Mutex<BTreeMap<String, SandboxStatus>>,
        create_id: String,
        created_specs: std::sync::Mutex<Vec<SandboxSpec>>,
        resume_fails: AtomicBool,
        stop_fails: AtomicBool,
        stopped: std::sync::Mutex<Vec<String>>,
        proxy_ensures: std::sync::Mutex<Vec<ProxyEnsure>>,
        proxy_ensure_failures: AtomicUsize,
        missing_on_stop: std::sync::Mutex<BTreeSet<String>>,
        observability_enabled: std::sync::Mutex<Vec<String>>,
        observability_fails: AtomicBool,
    }

    impl MockBackend {
        pub(crate) fn new(status: SandboxStatus, recorded_output: Vec<String>) -> Self {
            Self {
                ios: Mutex::new(VecDeque::new()),
                recorded_output: std::sync::Mutex::new(recorded_output),
                open_count: AtomicUsize::new(0),
                create_started: tokio::sync::Notify::new(),
                create_gate: std::sync::Mutex::new(None),
                status: std::sync::Mutex::new(status),
                reason: std::sync::Mutex::new(None),
                instance_id: std::sync::Mutex::new("mock-instance".to_owned()),
                created_observed: tokio::sync::Notify::new(),
                observed_statuses: std::sync::Mutex::new(BTreeMap::new()),
                create_id: "mock-sbx".to_owned(),
                created_specs: std::sync::Mutex::new(Vec::new()),
                resume_fails: AtomicBool::new(false),
                stop_fails: AtomicBool::new(false),
                stopped: std::sync::Mutex::new(Vec::new()),
                proxy_ensures: std::sync::Mutex::new(Vec::new()),
                proxy_ensure_failures: AtomicUsize::new(0),
                missing_on_stop: std::sync::Mutex::new(BTreeSet::new()),
                observability_enabled: std::sync::Mutex::new(Vec::new()),
                observability_fails: AtomicBool::new(false),
            }
        }

        fn observability_enabled(&self) -> Vec<String> {
            self.observability_enabled.lock().unwrap().clone()
        }

        async fn push_io(&self, io: SandboxIo) {
            self.ios.lock().await.push_back(io);
        }

        fn opens(&self) -> usize {
            self.open_count.load(Ordering::SeqCst)
        }

        fn hold_create(&self) -> Arc<tokio::sync::Notify> {
            let gate = Arc::new(tokio::sync::Notify::new());
            *self.create_gate.lock().unwrap() = Some(gate.clone());
            gate
        }

        fn set_recorded_output(&self, recorded_output: Vec<String>) {
            *self.recorded_output.lock().unwrap() = recorded_output;
        }

        fn set_status(&self, status: SandboxStatus) {
            *self.status.lock().unwrap() = status;
        }

        fn set_reason(&self, reason: Option<&str>) {
            *self.reason.lock().unwrap() = reason.map(str::to_owned);
        }

        fn set_instance_id(&self, instance_id: &str) {
            *self.instance_id.lock().unwrap() = instance_id.to_owned();
        }

        fn set_observed_status(&self, sandbox_id: &str, status: SandboxStatus) {
            self.observed_statuses
                .lock()
                .unwrap()
                .insert(sandbox_id.to_owned(), status);
        }

        fn status_of(&self, sandbox_id: &str) -> Option<SandboxStatus> {
            self.observed_statuses
                .lock()
                .unwrap()
                .get(sandbox_id)
                .cloned()
        }

        fn fail_resume(&self) {
            self.resume_fails.store(true, Ordering::SeqCst);
        }

        fn fail_stop(&self) {
            self.stop_fails.store(true, Ordering::SeqCst);
        }

        fn mark_stop_missing(&self, sandbox_id: &str) {
            self.missing_on_stop
                .lock()
                .unwrap()
                .insert(sandbox_id.to_owned());
        }

        fn stopped(&self) -> Vec<String> {
            self.stopped.lock().unwrap().clone()
        }

        fn proxy_ensures(&self) -> Vec<ProxyEnsure> {
            self.proxy_ensures.lock().unwrap().clone()
        }

        fn fail_next_proxy_ensures(&self, count: usize) {
            self.proxy_ensure_failures.store(count, Ordering::SeqCst);
        }

        fn created_specs(&self) -> Vec<SandboxSpec> {
            self.created_specs.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl SandboxBackend for MockBackend {
        fn name(&self) -> &'static str {
            "mock"
        }

        async fn enable_observability(&self, id: &SandboxId) -> SandboxResult<()> {
            if self.observability_fails.load(Ordering::SeqCst) {
                return Err(SandboxError::backend("observability grant failed"));
            }
            self.observability_enabled
                .lock()
                .unwrap()
                .push(id.as_str().to_owned());
            Ok(())
        }

        async fn create(&self, spec: SandboxSpec) -> SandboxResult<SandboxHandle> {
            self.created_specs.lock().unwrap().push(spec);
            self.create_started.notify_one();
            let gate = self.create_gate.lock().unwrap().clone();
            if let Some(gate) = gate {
                gate.notified().await;
            }
            self.set_observed_status(&self.create_id, SandboxStatus::Running);
            Ok(SandboxHandle::new(
                SandboxId::new(self.create_id.clone()),
                "mock",
            ))
        }

        async fn open_io(&self, _id: &SandboxId) -> SandboxResult<SandboxIo> {
            self.open_count.fetch_add(1, Ordering::SeqCst);
            self.ios
                .lock()
                .await
                .pop_front()
                .ok_or_else(|| SandboxError::io("mock backend has no more ios"))
        }

        async fn read_output_since(
            &self,
            _id: &SandboxId,
            _since: Option<SystemTime>,
        ) -> SandboxResult<Vec<String>> {
            Ok(self.recorded_output.lock().unwrap().clone())
        }

        async fn status(&self, _id: &SandboxId) -> SandboxResult<SandboxStatus> {
            if let Some(status) = self.status_of(_id.as_str()) {
                return Ok(status);
            }
            Ok(self.status.lock().unwrap().clone())
        }

        async fn observe(&self, id: &SandboxId) -> SandboxResult<ObservedSandbox> {
            let status = self.status(id).await?;
            if status == SandboxStatus::Created {
                self.created_observed.notify_one();
            }
            Ok(ObservedSandbox::new(id.clone(), "mock", status)
                .with_reason(self.reason.lock().unwrap().clone())
                .with_instance_id(Some(self.instance_id.lock().unwrap().clone())))
        }

        async fn list_observed(&self) -> SandboxResult<Vec<ObservedSandbox>> {
            Ok(self
                .observed_statuses
                .lock()
                .unwrap()
                .iter()
                .map(|(id, status)| ObservedSandbox::new(id.as_str(), "mock", status.clone()))
                .collect())
        }

        async fn stop(&self, id: &SandboxId) -> SandboxResult<()> {
            if self.missing_on_stop.lock().unwrap().contains(id.as_str()) {
                return Err(SandboxError::NotFound(id.as_str().to_owned()));
            }
            if self.stop_fails.load(Ordering::SeqCst) {
                return Err(SandboxError::backend("stop failed"));
            }
            self.stopped.lock().unwrap().push(id.as_str().to_owned());
            self.set_observed_status(id.as_str(), SandboxStatus::Stopped);
            Ok(())
        }

        async fn ensure_iron_control_proxy_resources(
            &self,
            id: &SandboxId,
            principal_id: &str,
            requester_principal_id: Option<&str>,
            labels: &BTreeMap<String, String>,
        ) -> SandboxResult<()> {
            self.proxy_ensures.lock().unwrap().push((
                id.as_str().to_owned(),
                principal_id.to_owned(),
                requester_principal_id.map(ToOwned::to_owned),
                labels.clone(),
            ));
            if self
                .proxy_ensure_failures
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                })
                .is_ok()
            {
                return Err(SandboxError::backend("injected proxy ensure failure"));
            }
            Ok(())
        }

        async fn pause(&self, _id: &SandboxId) -> SandboxResult<()> {
            self.set_observed_status(_id.as_str(), SandboxStatus::Suspended);
            Ok(())
        }

        async fn resume(&self, _id: &SandboxId) -> SandboxResult<()> {
            if self.resume_fails.load(Ordering::SeqCst) {
                return Err(SandboxError::NotFound(_id.as_str().to_owned()));
            }
            self.set_observed_status(_id.as_str(), SandboxStatus::Running);
            Ok(())
        }
    }

    fn mock_io() -> (SandboxIo, DuplexStream, DuplexStream) {
        mock_io_for_instance("mock-instance")
    }

    fn mock_io_for_instance(instance_id: &str) -> (SandboxIo, DuplexStream, DuplexStream) {
        let (stdin_near, stdin_far) = tokio::io::duplex(64 * 1024);
        let (stdout_near, stdout_far) = tokio::io::duplex(64 * 1024);
        let (stderr_near, _stderr_far) = tokio::io::duplex(1024);
        let io = SandboxIo::new(
            Box::pin(stdin_near),
            Box::pin(stdout_near),
            Box::pin(stderr_near),
        )
        .with_instance_id(Some(instance_id.to_owned()));
        (io, stdout_far, stdin_far)
    }

    async fn wait_for_opens(backend: &MockBackend, expected: usize) {
        timeout(Duration::from_secs(10), async {
            while backend.opens() < expected {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timed out waiting for sandbox IO opens");
    }

    async fn claim_test_stdout_owner(runtime: &SessionRuntime, execution_id: &str) {
        runtime
            .claim_stdout_owner(execution_id)
            .await
            .expect("claim test stdout owner");
    }

    fn completed_output_lines(result_text: &str) -> Vec<String> {
        vec![
            json!({
                "type": "item.completed",
                "item": {
                    "id": "msg-1",
                    "type": "agentMessage",
                    "text": result_text,
                    "phase": "final_answer"
                }
            })
            .to_string(),
            json!({"type": "turn.completed", "turn": {"id": "turn-1", "status": "completed"}})
                .to_string(),
        ]
    }

    fn completed_output_bytes(result_text: &str) -> Vec<u8> {
        let mut output = completed_output_lines(result_text).join("\n");
        output.push('\n');
        output.into_bytes()
    }

    async fn test_store() -> Option<PgSessionStore> {
        let Ok(url) = std::env::var("SESSION_RUNTIME_TEST_DATABASE_URL") else {
            eprintln!("skipping: SESSION_RUNTIME_TEST_DATABASE_URL not set");
            return None;
        };
        let store = PgSessionStore::connect(&url)
            .await
            .expect("connect test db");
        store
            .run_migrations(centaur_session_sqlx::TextSearchBackend::Postgres)
            .await
            .expect("run migrations");
        Some(store)
    }

    async fn reset_test_store(store: &PgSessionStore) {
        sqlx::query("truncate table sessions restart identity cascade")
            .execute(store.pool())
            .await
            .expect("reset test db");
    }

    async fn orphaned_execution(
        store: &PgSessionStore,
        thread_key: &ThreadKey,
        sandbox_id: Option<&str>,
        running: bool,
    ) -> String {
        store
            .create_or_get_session(
                thread_key,
                &HarnessType::Codex,
                None,
                json!({}),
                Default::default(),
            )
            .await
            .expect("create session");
        if sandbox_id.is_some() {
            store
                .update_sandbox_id(thread_key, sandbox_id)
                .await
                .expect("set sandbox id");
        }
        let created = if running {
            store.create_execution(thread_key, None, json!({})).await
        } else {
            store
                .create_execution_with_request(
                    thread_key,
                    None,
                    json!({}),
                    persisted_execute_request(&ExecuteSessionInput {
                        idempotency_key: None,
                        metadata: Some(json!({"source": "adoption-test"})),
                        input_lines: vec![
                            json!({
                                "type": "user",
                                "message": {"content": [{"type": "text", "text": "recover me"}]}
                            })
                            .to_string(),
                        ],
                        idle_timeout_ms: None,
                        max_duration_ms: None,
                    })
                    .expect("serialize execution request"),
                )
                .await
        }
        .expect("create execution");
        let execution_id = created.execution.execution_id;
        if running {
            store
                .mark_execution_running(&execution_id)
                .await
                .expect("mark running");
        }
        execution_id
    }

    /// Ages a running pre-sandbox row past `PRE_SANDBOX_ORPHAN_GRACE` so
    /// adoption treats it as a genuine orphan instead of an assignment race.
    async fn backdate_execution(store: &PgSessionStore, execution_id: &str, seconds: f64) {
        let result = sqlx::query(
            "update session_executions \
             set created_at = created_at - make_interval(secs => $2), \
                 started_at = started_at - make_interval(secs => $2) \
             where execution_id = $1",
        )
        .bind(execution_id)
        .bind(seconds)
        .execute(store.pool())
        .await
        .expect("backdate execution");
        assert_eq!(result.rows_affected(), 1, "expected to backdate one row");
    }

    /// Expires an execution's stdout-owner lease in place, simulating an
    /// owner that died without releasing, deterministically (no sleeps
    /// racing real lease TTLs).
    async fn expire_stdout_lease(store: &PgSessionStore, execution_id: &str) {
        let result = sqlx::query(
            "update session_executions \
             set stdout_owner_lease_expires_at = now() - interval '1 second' \
             where execution_id = $1",
        )
        .bind(execution_id)
        .execute(store.pool())
        .await
        .expect("expire stdout lease");
        assert_eq!(result.rows_affected(), 1, "expected to expire one lease");
    }

    async fn wait_for_event(store: &PgSessionStore, thread_key: &ThreadKey, event_type: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let events = store
                .list_events_after(thread_key, 0, None, 1000)
                .await
                .expect("list events");
            if events.iter().any(|event| event.event_type == event_type) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {event_type}"
            );
            sleep(Duration::from_millis(25)).await;
        }
    }

    async fn wait_for_session_title(
        store: &PgSessionStore,
        thread_key: &ThreadKey,
        expected: &str,
    ) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let session = store.get_session(thread_key).await.expect("get session");
            if session.title.as_deref() == Some(expected) {
                return;
            }
            assert!(Instant::now() < deadline, "timed out waiting for title");
            sleep(Duration::from_millis(25)).await;
        }
    }

    async fn events(store: &PgSessionStore, thread_key: &ThreadKey) -> Vec<SessionEvent> {
        store
            .list_events_after(thread_key, 0, None, 1000)
            .await
            .expect("list events")
    }

    async fn session_metadata(store: &PgSessionStore, thread_key: &ThreadKey) -> Value {
        sqlx::query_scalar("select metadata from sessions where thread_key = $1")
            .bind(thread_key.as_str())
            .fetch_one(store.pool())
            .await
            .expect("load session metadata")
    }

    fn runtime_with(store: &PgSessionStore, backend: Arc<MockBackend>) -> SessionRuntime {
        SessionRuntime::new(
            store.clone(),
            SandboxRuntime::backend(backend, SandboxSpec::new("mock")),
            TestSessionPrincipalRegistrar,
        )
    }

    fn runtime_with_personas(store: &PgSessionStore, backend: Arc<MockBackend>) -> SessionRuntime {
        let definitions = ["old", "eng"].map(|persona_id| PersonaDefinition {
            id: persona_id.to_owned(),
            source_root: "/repo/tools".to_owned(),
            source_path: format!("/repo/tools/personas/{persona_id}"),
            source_ref: Some("abc123".to_owned()),
            prompt_hash: format!("sha256:{persona_id}"),
            prompt: format!("{persona_id} persona prompt"),
            models: BTreeMap::from([("codex".to_owned(), format!("{persona_id}-model"))]),
            harness: None,
        });
        let pinned = PersonaDefinition {
            id: "pinned".to_owned(),
            source_root: "/repo/tools".to_owned(),
            source_path: "/repo/tools/personas/pinned".to_owned(),
            source_ref: Some("abc123".to_owned()),
            prompt_hash: "sha256:pinned".to_owned(),
            prompt: "pinned persona prompt".to_owned(),
            models: BTreeMap::from([("claudecode".to_owned(), "pinned-model".to_owned())]),
            harness: Some(HarnessType::ClaudeCode),
        };
        runtime_with(store, backend).with_personas(
            PersonaRegistry::new(
                definitions.into_iter().chain([pinned]),
                None,
                vec!["/repo/tools".to_owned()],
            )
            .unwrap(),
        )
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn persona_pinned_harness_applies_to_default_requests_and_yields_to_explicit_overrides() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key = ThreadKey::parse(format!(
            "test:persona-pinned-harness-{}",
            uuid::Uuid::new_v4()
        ))
        .unwrap();
        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let runtime = runtime_with_personas(&store, backend);

        let outcome = runtime
            .create_or_get_session(
                &thread_key,
                HarnessSelection::Default(HarnessType::Codex),
                Some("pinned"),
                Some(json!({})),
                HarnessConflictPolicy::Reject,
            )
            .await
            .expect("create pinned session");
        assert_eq!(outcome.session.harness_type, HarnessType::ClaudeCode);
        assert_eq!(outcome.session.persona_id.as_deref(), Some("pinned"));
        assert!(!outcome.harness_switched);

        let switched = runtime
            .create_or_get_session(
                &thread_key,
                HarnessSelection::Explicit(HarnessType::Codex),
                Some("pinned"),
                Some(json!({})),
                HarnessConflictPolicy::Restart,
            )
            .await
            .expect("explicit override switches pinned session");
        assert_eq!(switched.session.harness_type, HarnessType::Codex);
        assert_eq!(switched.session.persona_id.as_deref(), Some("pinned"));
        assert!(switched.harness_switched);
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nanocode_overrides_persona_pinned_harness_on_create_and_switch() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let fake_brain = crate::fake_brain::FakeBrain::start().await;
        let brain = BrainClient::new(fake_brain.url(), fake_brain.signer()).unwrap();
        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let runtime = runtime_with_personas(&store, backend).with_brain(Some(Arc::new(brain)));

        let new_thread = ThreadKey::parse(format!(
            "test:persona-pinned-nanocode-new-{}",
            uuid::Uuid::new_v4()
        ))
        .unwrap();
        let created = runtime
            .create_or_get_session(
                &new_thread,
                HarnessSelection::Explicit(HarnessType::Nanocode),
                Some("pinned"),
                Some(json!({})),
                HarnessConflictPolicy::Reject,
            )
            .await
            .expect("create nanocode session despite pinned persona");
        assert_eq!(created.session.harness_type, HarnessType::Nanocode);
        assert_eq!(created.session.persona_id.as_deref(), Some("pinned"));
        assert!(!created.harness_switched);

        let existing_thread = ThreadKey::parse(format!(
            "test:persona-pinned-nanocode-switch-{}",
            uuid::Uuid::new_v4()
        ))
        .unwrap();
        let initial = runtime
            .create_or_get_session(
                &existing_thread,
                HarnessSelection::Default(HarnessType::Codex),
                Some("pinned"),
                Some(json!({})),
                HarnessConflictPolicy::Reject,
            )
            .await
            .expect("create pinned session");
        assert_eq!(initial.session.harness_type, HarnessType::ClaudeCode);

        let switched = runtime
            .create_or_get_session(
                &existing_thread,
                HarnessSelection::Explicit(HarnessType::Nanocode),
                Some("pinned"),
                Some(json!({})),
                HarnessConflictPolicy::Restart,
            )
            .await
            .expect("switch pinned session to nanocode");
        assert_eq!(switched.session.harness_type, HarnessType::Nanocode);
        assert!(switched.harness_switched);
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn existing_session_keeps_harness_on_default_request_and_switches_on_explicit_override() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key = ThreadKey::parse(format!(
            "test:persona-pinned-earlier-{}",
            uuid::Uuid::new_v4()
        ))
        .unwrap();
        // A session created before its persona pinned a harness.
        store
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                Some("pinned"),
                json!({}),
                BTreeMap::new(),
            )
            .await
            .unwrap();
        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let runtime = runtime_with_personas(&store, backend);

        let kept = runtime
            .create_or_get_session(
                &thread_key,
                HarnessSelection::Default(HarnessType::Codex),
                None,
                Some(json!({})),
                HarnessConflictPolicy::Reject,
            )
            .await
            .expect("load earlier session");
        assert_eq!(kept.session.harness_type, HarnessType::Codex);
        assert!(!kept.harness_switched);

        let switched = runtime
            .create_or_get_session(
                &thread_key,
                HarnessSelection::Explicit(HarnessType::Amp),
                None,
                Some(json!({})),
                HarnessConflictPolicy::Restart,
            )
            .await
            .expect("switch earlier session");
        assert_eq!(switched.session.harness_type, HarnessType::Amp);
        assert!(switched.harness_switched);
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn harness_restart_preserves_pinned_persona() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:persona-harness-{}", uuid::Uuid::new_v4())).unwrap();
        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let runtime = runtime_with_personas(&store, backend);

        let created = runtime
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                Some("old"),
                Some(json!({})),
                HarnessConflictPolicy::Reject,
            )
            .await
            .expect("create original session");
        assert_eq!(created.unavailable_requested_persona_id, None);

        let outcome = runtime
            .create_or_get_session(
                &thread_key,
                &HarnessType::ClaudeCode,
                Some("not-deployed"),
                Some(json!({})),
                HarnessConflictPolicy::Restart,
            )
            .await
            .expect("restart session on requested harness");

        assert!(outcome.harness_switched);
        assert_eq!(outcome.unavailable_requested_persona_id, None);
        assert_eq!(outcome.session.harness_type, HarnessType::ClaudeCode);
        assert_eq!(outcome.session.persona_id.as_deref(), Some("old"));
        assert_eq!(
            session_metadata(&store, &thread_key).await["persona"]["persona_id"],
            "old"
        );
        let events = events(&store, &thread_key).await;
        assert!(
            events
                .iter()
                .any(|event| event.event_type == "session.harness_switched")
        );
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queued_execution_runs_persona_pinned_model_for_session_harness() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:persona-model-{}", uuid::Uuid::new_v4())).unwrap();
        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let (io, _stdout, stdin) = mock_io();
        backend.push_io(io).await;
        let runtime = runtime_with_personas(&store, backend);
        runtime
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                Some("eng"),
                None,
                HarnessConflictPolicy::Reject,
            )
            .await
            .expect("create persona session");

        // Ingresses execute through the durable queue; the driver writes the
        // persisted request to the sandbox.
        let execution = runtime
            .enqueue_session_execution(
                &thread_key,
                ExecuteSessionInput {
                    idempotency_key: None,
                    metadata: Some(json!({"model": "explicit"})),
                    input_lines: vec![
                        r#"{"type":"user","model":"explicit","provider":"amazon-bedrock","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}"#
                            .to_owned(),
                    ],
                    idle_timeout_ms: None,
                    max_duration_ms: None,
                },
            )
            .await
            .expect("enqueue execution");

        use tokio::io::AsyncBufReadExt;
        let mut lines = tokio::io::BufReader::new(stdin).lines();
        let line = timeout(Duration::from_secs(5), lines.next_line())
            .await
            .expect("input line written")
            .expect("read input line")
            .expect("input line present");
        let line: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(line["model"], "eng-model");
        assert!(line.get("provider").is_none());
        assert_eq!(execution.metadata["model"], "eng-model");

        // A steer can start a new turn, so it carries the pin too.
        runtime
            .append_messages(
                &thread_key,
                &[SessionMessageInput {
                    client_message_id: Some("steer".to_owned()),
                    role: MessageRole::User,
                    parts: vec![json!({"type": "text", "text": "also this"})],
                    metadata: json!({}),
                }],
            )
            .await
            .expect("append steering message");
        let steer = timeout(Duration::from_secs(5), lines.next_line())
            .await
            .expect("steering line written")
            .expect("read steering line")
            .expect("steering line present");
        let steer: Value = serde_json::from_str(&steer).unwrap();
        assert_eq!(steer["model"], "eng-model");
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn existing_session_ignores_later_persona_selection() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:persona-only-{}", uuid::Uuid::new_v4())).unwrap();
        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let runtime = runtime_with_personas(&store, backend);

        runtime
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                Some("old"),
                Some(json!({})),
                HarnessConflictPolicy::Reject,
            )
            .await
            .expect("create original session");

        let outcome = runtime
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                Some("eng"),
                Some(json!({})),
                HarnessConflictPolicy::Reject,
            )
            .await
            .expect("load session with pinned persona");

        assert!(!outcome.harness_switched);
        assert_eq!(outcome.unavailable_requested_persona_id, None);
        assert_eq!(outcome.session.harness_type, HarnessType::Codex);
        assert_eq!(outcome.session.persona_id.as_deref(), Some("old"));
        assert_eq!(
            session_metadata(&store, &thread_key).await["persona"]["persona_id"],
            "old"
        );
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn create_session_can_select_principal_by_foreign_id() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:principal-{}", uuid::Uuid::new_v4())).unwrap();
        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let runtime = runtime_with(&store, backend);

        let outcome = runtime
            .create_or_get_session_with_principal(
                &thread_key,
                &HarnessType::Codex,
                None,
                Some(json!({})),
                HarnessConflictPolicy::Reject,
                Some(" finance-automation "),
            )
            .await
            .expect("create session with selected principal");

        assert_eq!(
            outcome.session.iron_control_principal.as_deref(),
            Some("finance-automation")
        );

        let error = runtime
            .create_or_get_session_with_principal(
                &thread_key,
                &HarnessType::Codex,
                None,
                Some(json!({})),
                HarnessConflictPolicy::Reject,
                Some("support-automation"),
            )
            .await
            .expect_err("existing session principal must not be rebound");
        assert!(matches!(
            error,
            SessionRuntimeError::Store(SessionStoreError::PrincipalConflict {
                existing,
                requested,
                ..
            }) if existing == "finance-automation" && requested == "support-automation"
        ));
        assert_eq!(
            store
                .get_session(&thread_key)
                .await
                .expect("get session after conflict")
                .iron_control_principal
                .as_deref(),
            Some("finance-automation")
        );
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn enqueue_returns_after_durable_commit_without_waiting_for_sandbox() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:enqueue-{}", uuid::Uuid::new_v4())).unwrap();
        store
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                None,
                json!({}),
                Default::default(),
            )
            .await
            .expect("create session");

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let create_gate = backend.hold_create();
        let (io, mut stdout, _stdin) = mock_io();
        backend.push_io(io).await;
        let runtime = runtime_with(&store, backend.clone());
        let input = ExecuteSessionInput {
            idempotency_key: None,
            metadata: Some(json!({"source": "slackbotv2"})),
            input_lines: vec![
                json!({
                    "type": "user",
                    "message": {"content": [{"type": "text", "text": "queue me"}]}
                })
                .to_string(),
            ],
            idle_timeout_ms: None,
            max_duration_ms: None,
        };

        let execution = timeout(
            Duration::from_secs(1),
            runtime.enqueue_session_execution(&thread_key, input.clone()),
        )
        .await
        .expect("enqueue must not wait for sandbox creation")
        .expect("enqueue execution");
        assert_eq!(execution.status, ExecutionStatus::Queued);
        assert_eq!(
            store
                .execution_request(&execution.execution_id)
                .await
                .expect("load durable request"),
            persisted_execute_request(&input).expect("serialize input")
        );

        timeout(Duration::from_secs(1), backend.create_started.notified())
            .await
            .expect("background driver should start sandbox creation");
        assert!(backend.created_specs().len() == 1);

        create_gate.notify_one();
        stdout
            .write_all(&completed_output_bytes("Processed from durable queue."))
            .await
            .expect("write terminal output");
        wait_for_event(&store, &thread_key, "session.execution_completed").await;
        let latest = store
            .latest_execution_for_thread(&thread_key)
            .await
            .expect("load latest execution")
            .expect("execution exists");
        assert_eq!(latest.execution_id, execution.execution_id);
        assert_eq!(latest.status, ExecutionStatus::Completed);
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn execution_scoped_event_stream_completes_after_terminal_event() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:stream-close-{}", uuid::Uuid::new_v4())).unwrap();
        let execution_id = orphaned_execution(&store, &thread_key, None, false).await;
        store
            .append_event(
                &thread_key,
                Some(&execution_id),
                "session.output.line",
                json!({ "line": "working" }),
            )
            .await
            .expect("append output event");
        store
            .append_event(
                &thread_key,
                Some(&execution_id),
                "session.execution_completed",
                json!({ "execution_id": execution_id }),
            )
            .await
            .expect("append terminal event");

        // Execution-scoped: the stream must end on its own after emitting the
        // terminal event, releasing the response and its listener connection.
        let listener = store.listen_session_events().await.expect("listener");
        let scoped = session_event_stream(
            store.clone(),
            thread_key.clone(),
            0,
            Some(execution_id.clone()),
            listener,
            tracing::Span::none(),
        );
        let emitted = tokio::time::timeout(Duration::from_secs(10), scoped.collect::<Vec<_>>())
            .await
            .expect("execution-scoped stream should complete after the terminal event");
        let kinds: Vec<_> = emitted
            .into_iter()
            .map(|result| result.expect("stream event").event_type)
            .collect();
        assert_eq!(
            kinds,
            vec!["session.output.line", "session.execution_completed"]
        );

        // Control: an unscoped stream over the same events stays open for
        // future events instead of completing.
        let listener = store.listen_session_events().await.expect("listener");
        let unscoped = session_event_stream(
            store.clone(),
            thread_key.clone(),
            0,
            None,
            listener,
            tracing::Span::none(),
        );
        let mut unscoped = std::pin::pin!(unscoped);
        for _ in 0..2 {
            unscoped
                .next()
                .await
                .expect("buffered event")
                .expect("stream event");
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(300), unscoped.next())
                .await
                .is_err(),
            "unscoped stream should stay open after a terminal event"
        );
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn requested_pause_suspends_only_an_idle_session_sandbox() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:requested-pause-{}", uuid::Uuid::new_v4())).unwrap();
        let execution_id = orphaned_execution(&store, &thread_key, Some("sbx-mock"), true).await;
        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let runtime = runtime_with(&store, backend.clone());

        // A turn still running keeps its sandbox.
        assert!(!runtime.pause_idle_session(&thread_key).await.unwrap());
        assert_eq!(backend.status_of("sbx-mock"), None);

        store.complete_execution(&execution_id).await.unwrap();
        assert!(runtime.pause_idle_session(&thread_key).await.unwrap());
        assert_eq!(
            backend.status_of("sbx-mock"),
            Some(SandboxStatus::Suspended)
        );
        let paused = events(&store, &thread_key)
            .await
            .into_iter()
            .find(|event| event.event_type == "session.sandbox_paused")
            .expect("paused event");
        assert_eq!(paused.payload["reason"], json!("requested"));

        // Already suspended: nothing left to pause.
        assert!(!runtime.pause_idle_session(&thread_key).await.unwrap());
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn append_messages_reports_no_active_execution_to_steer() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:steer-none-{}", uuid::Uuid::new_v4())).unwrap();
        store
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                None,
                json!({}),
                Default::default(),
            )
            .await
            .expect("create session");
        let runtime = runtime_with(
            &store,
            Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new())),
        );
        let message = |role| SessionMessageInput {
            client_message_id: None,
            role,
            parts: vec![json!({"type": "text", "text": "after the turn ended"})],
            metadata: json!({}),
        };

        let outcome = runtime
            .append_messages_with_steering(&thread_key, &[message(MessageRole::User)])
            .await
            .expect("append user message");
        assert_eq!(
            outcome.steering,
            Some(SteeringOutcome {
                status: SteeringStatus::NoActiveExecution,
                execution_id: None,
            })
        );

        let outcome = runtime
            .append_messages_with_steering(&thread_key, &[message(MessageRole::Assistant)])
            .await
            .expect("append assistant message");
        assert_eq!(outcome.steering, None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn append_messages_generates_missing_session_title_once() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key = ThreadKey::parse(format!("test:title-{}", uuid::Uuid::new_v4())).unwrap();
        store
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                None,
                json!({}),
                Default::default(),
            )
            .await
            .expect("create session");

        let calls = Arc::new(AtomicUsize::new(0));
        let sources = Arc::new(Mutex::new(Vec::<String>::new()));
        let generator_started = Arc::new(tokio::sync::Notify::new());
        let generator_release = Arc::new(tokio::sync::Notify::new());
        let calls_for_generator = calls.clone();
        let sources_for_generator = sources.clone();
        let started_for_generator = generator_started.clone();
        let release_for_generator = generator_release.clone();
        let runtime = runtime_with(
            &store,
            Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new())),
        )
        .with_session_title_generator(move |source| {
            let calls = calls_for_generator.clone();
            let sources = sources_for_generator.clone();
            let started = started_for_generator.clone();
            let release = release_for_generator.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                sources.lock().await.push(source);
                started.notify_one();
                release.notified().await;
                Ok("Fix worker memory leak".to_owned())
            }
        });

        tokio::time::timeout(
            Duration::from_secs(1),
            runtime.append_messages(
                &thread_key,
                &[SessionMessageInput {
                    client_message_id: Some("first".to_owned()),
                    role: MessageRole::User,
                    parts: vec![
                        json!({
                            "type": "text",
                            "text": "# Requester Context\n\nThe Slack user who prompted this turn is Alice."
                        }),
                        json!({
                            "type": "text",
                            "text": "<@U123> please fix the memory leak in the worker"
                        }),
                    ],
                    metadata: json!({}),
                }],
            ),
        )
        .await
        .expect("append first message should not wait for title generation")
        .expect("append first message");

        generator_started.notified().await;

        let session = store.get_session(&thread_key).await.unwrap();
        assert_eq!(session.title, None);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            sources.lock().await.clone(),
            vec!["please fix the memory leak in the worker".to_owned()]
        );

        runtime
            .append_messages(
                &thread_key,
                &[SessionMessageInput {
                    client_message_id: Some("burst".to_owned()),
                    role: MessageRole::User,
                    parts: vec![json!({"type": "text", "text": "add more logging"})],
                    metadata: json!({}),
                }],
            )
            .await
            .expect("append burst message");

        assert_eq!(calls.load(Ordering::SeqCst), 1);

        generator_release.notify_one();
        wait_for_session_title(&store, &thread_key, "Fix worker memory leak").await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        runtime
            .append_messages(
                &thread_key,
                &[SessionMessageInput {
                    client_message_id: Some("second".to_owned()),
                    role: MessageRole::User,
                    parts: vec![json!({"type": "text", "text": "add more logging"})],
                    metadata: json!({}),
                }],
            )
            .await
            .expect("append second message");

        let session = store.get_session(&thread_key).await.unwrap();
        assert_eq!(session.title.as_deref(), Some("Fix worker memory leak"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        reset_test_store(&store).await;
    }

    fn default_capabilities() -> SessionSandboxCapabilities {
        SessionSandboxCapabilities::default_enabled()
    }

    fn restricted_capabilities() -> SessionSandboxCapabilities {
        SessionSandboxCapabilities {
            repo_cache: SessionRepoCacheAccess::None,
            observability_enabled: false,
        }
    }

    /// A codex session with an execution, served by a runtime with one codex
    /// warm pool (built without the replenisher) per listed repo-cache access
    /// and optional persona. The runtime's registry has an `eng` persona.
    struct WarmPoolCase {
        store: PgSessionStore,
        thread_key: ThreadKey,
        execution_id: String,
        backend: Arc<MockBackend>,
        runtime: SessionRuntime,
    }

    fn warm_pool_case_personas() -> PersonaRegistry {
        PersonaRegistry::new(
            [PersonaDefinition {
                id: "eng".to_owned(),
                source_root: "/repo/tools".to_owned(),
                source_path: "/repo/tools/personas/eng".to_owned(),
                source_ref: Some("abc123".to_owned()),
                prompt_hash: "sha256:eng".to_owned(),
                prompt: "eng persona prompt".to_owned(),
                models: BTreeMap::new(),
                harness: None,
            }],
            None,
            vec!["/repo/tools".to_owned()],
        )
        .unwrap()
    }

    impl WarmPoolCase {
        async fn new(store: &PgSessionStore, repo_cache_pools: &[SessionRepoCacheAccess]) -> Self {
            let pools: Vec<_> = repo_cache_pools
                .iter()
                .map(|repo_cache| (repo_cache.clone(), None))
                .collect();
            Self::with_pools(store, &pools).await
        }

        async fn with_pools(
            store: &PgSessionStore,
            pools: &[(SessionRepoCacheAccess, Option<&str>)],
        ) -> Self {
            let thread_key =
                ThreadKey::parse(format!("test:warm-{}", uuid::Uuid::new_v4())).unwrap();
            store
                .create_or_get_session(
                    &thread_key,
                    &HarnessType::Codex,
                    None,
                    json!({}),
                    Default::default(),
                )
                .await
                .expect("create session");
            let execution_id = store
                .create_execution(&thread_key, None, json!({}))
                .await
                .expect("create execution")
                .execution
                .execution_id;
            let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
            // The thread key keeps each case's workload keys distinct.
            let marker = thread_key.as_str().to_owned();
            let mut runtime = SessionRuntime::new(
                store.clone(),
                SandboxRuntime::backend_with_warm_spec_factory(
                    backend.clone(),
                    |_thread_key, _execution_id, _harness, _persona| {
                        SandboxSpec::new("mock").mount(Mount::new(
                            centaur_sandbox_core::MountKind::Bind {
                                source_path: "/var/lib/centaur/repos".to_owned(),
                            },
                            SANDBOX_REPOS_MOUNT_PATH,
                        ))
                    },
                    move |harness, persona| {
                        apply_persona_spec(
                            SandboxSpec::new("mock")
                                .env("WARM_POOL_TEST_MARKER", marker.as_str())
                                .env("WARM_POOL_TEST_HARNESS", harness.to_string()),
                            persona,
                        )
                    },
                ),
                TestSessionPrincipalRegistrar,
            )
            .with_personas(warm_pool_case_personas());
            runtime.warm_pools = runtime
                .build_warm_pools(
                    pools
                        .iter()
                        .map(|(repo_cache, persona)| WarmPoolTarget {
                            harness: HarnessType::Codex,
                            repo_cache: repo_cache.clone(),
                            persona: persona.map(str::to_owned),
                            size: 1,
                        })
                        .collect(),
                    WarmPoolConfig {
                        replenish_interval: Duration::from_secs(60),
                        bootstrap_iron_control_principal: "prn_test_bootstrap".to_owned(),
                        max_running_sandboxes: None,
                    },
                )
                .expect("build warm pools");
            Self {
                store: store.clone(),
                thread_key,
                execution_id,
                backend,
                runtime,
            }
        }

        fn pool_key(&self, repo_cache: &SessionRepoCacheAccess, persona: Option<&str>) -> String {
            self.runtime
                .warm_pools
                .as_ref()
                .and_then(|pools| pools.workload_key(&HarnessType::Codex, repo_cache, persona))
                .expect("configured warm pool")
                .to_owned()
        }

        /// Insert a ready warm sandbox into the pool for `repo_cache`.
        async fn insert_ready(&self, repo_cache: &SessionRepoCacheAccess) -> String {
            self.insert_ready_for(repo_cache, None).await
        }

        /// Insert a ready warm sandbox into the pool for `repo_cache` and
        /// `persona`.
        async fn insert_ready_for(
            &self,
            repo_cache: &SessionRepoCacheAccess,
            persona: Option<&str>,
        ) -> String {
            let sandbox_id = format!("warm-sbx-{}", uuid::Uuid::new_v4());
            self.store
                .insert_ready_warm_sandbox(&sandbox_id, &self.pool_key(repo_cache, persona))
                .await
                .expect("insert warm sandbox");
            sandbox_id
        }

        async fn warm_status(&self, sandbox_id: &str) -> String {
            sqlx::query_scalar("select status from session_warm_sandboxes where sandbox_id = $1")
                .bind(sandbox_id)
                .fetch_one(self.store.pool())
                .await
                .expect("load warm sandbox status")
        }

        async fn ensure(&self, desired: &SessionSandboxCapabilities) -> String {
            self.ensure_with_persona(desired, None).await
        }

        async fn ensure_with_persona(
            &self,
            desired: &SessionSandboxCapabilities,
            persona_id: Option<&str>,
        ) -> String {
            let session = self.store.get_session(&self.thread_key).await.unwrap();
            self.runtime
                .ensure_session_sandbox(EnsureSessionSandboxRequest {
                    thread_key: &self.thread_key,
                    harness_type: &HarnessType::Codex,
                    persona_id,
                    existing_sandbox_id: session.sandbox_id.as_deref(),
                    existing_sandbox_capabilities: session.sandbox_capabilities.as_ref(),
                    iron_control_principal: None,
                    requester_principal: None,
                    proxy_labels: &BTreeMap::new(),
                    desired_capabilities: desired,
                    execution_id: &self.execution_id,
                })
                .await
                .expect("ensure sandbox")
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn capability_mismatch_replaces_existing_sandbox() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let case = WarmPoolCase::new(&store, &[SessionRepoCacheAccess::All]).await;
        store
            .update_sandbox_assignment(&case.thread_key, "sbx-full", &default_capabilities())
            .await
            .expect("assign default sandbox");

        assert_eq!(case.ensure(&restricted_capabilities()).await, "mock-sbx");

        assert_eq!(case.backend.stopped(), vec!["sbx-full".to_owned()]);
        let session = store.get_session(&case.thread_key).await.unwrap();
        assert_eq!(session.sandbox_id.as_deref(), Some("mock-sbx"));
        assert_eq!(
            session.sandbox_capabilities,
            Some(restricted_capabilities())
        );
        let spec = case
            .backend
            .created_specs()
            .pop()
            .expect("created cold spec");
        assert!(!spec.capabilities.repo_cache.enabled());
        assert!(!spec.capabilities.observability_enabled);
        assert!(
            !spec
                .mounts
                .iter()
                .any(|mount| mount.target_path == SANDBOX_REPOS_MOUNT_PATH)
        );
        assert!(
            events(&store, &case.thread_key)
                .await
                .iter()
                .any(|event| event.event_type == "session.sandbox_capabilities_replaced")
        );
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn warm_pool_requires_matching_repo_cache_access() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let case = WarmPoolCase::new(&store, &[SessionRepoCacheAccess::All]).await;
        let warm_sandbox_id = case.insert_ready(&SessionRepoCacheAccess::All).await;

        assert_eq!(case.ensure(&restricted_capabilities()).await, "mock-sbx");

        assert_eq!(case.warm_status(&warm_sandbox_id).await, "ready");
        let spec = case
            .backend
            .created_specs()
            .pop()
            .expect("created cold spec");
        assert!(!spec.capabilities.repo_cache.enabled());
        assert!(!spec.capabilities.observability_enabled);
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn warm_claim_uses_the_repo_cache_pool_and_grants_observability() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let case = WarmPoolCase::new(
            &store,
            &[SessionRepoCacheAccess::All, SessionRepoCacheAccess::Public],
        )
        .await;
        let all_sandbox = case.insert_ready(&SessionRepoCacheAccess::All).await;
        let public_sandbox = case.insert_ready(&SessionRepoCacheAccess::Public).await;
        let desired = SessionSandboxCapabilities {
            repo_cache: SessionRepoCacheAccess::Public,
            observability_enabled: true,
        };

        assert_eq!(case.ensure(&desired).await, public_sandbox);

        assert!(case.backend.created_specs().is_empty());
        assert_eq!(case.backend.observability_enabled(), vec![public_sandbox]);
        let session = store.get_session(&case.thread_key).await.unwrap();
        assert_eq!(session.sandbox_capabilities, Some(desired));
        assert_eq!(case.warm_status(&all_sandbox).await, "ready");
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_warm_claim_falls_back_to_a_cold_sandbox() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let case = WarmPoolCase::new(&store, &[SessionRepoCacheAccess::All]).await;
        case.backend
            .observability_fails
            .store(true, Ordering::SeqCst);
        let warm_sandbox_id = case.insert_ready(&SessionRepoCacheAccess::All).await;

        assert_eq!(case.ensure(&default_capabilities()).await, "mock-sbx");

        assert_eq!(case.warm_status(&warm_sandbox_id).await, "failed");
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn persona_session_claims_its_persona_pool() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let case = WarmPoolCase::with_pools(
            &store,
            &[
                (SessionRepoCacheAccess::All, None),
                (SessionRepoCacheAccess::All, Some("eng")),
            ],
        )
        .await;
        assert_ne!(
            case.pool_key(&SessionRepoCacheAccess::All, None),
            case.pool_key(&SessionRepoCacheAccess::All, Some("eng")),
            "persona pools boot a distinct spec"
        );
        let plain_sandbox = case.insert_ready(&SessionRepoCacheAccess::All).await;
        let eng_sandbox = case
            .insert_ready_for(&SessionRepoCacheAccess::All, Some("eng"))
            .await;

        assert_eq!(
            case.ensure_with_persona(&default_capabilities(), Some("eng"))
                .await,
            eng_sandbox
        );

        assert!(case.backend.created_specs().is_empty());
        assert_eq!(case.warm_status(&plain_sandbox).await, "ready");
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn persona_and_plain_sessions_do_not_share_pools() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let case =
            WarmPoolCase::with_pools(&store, &[(SessionRepoCacheAccess::All, Some("eng"))]).await;
        let eng_sandbox = case
            .insert_ready_for(&SessionRepoCacheAccess::All, Some("eng"))
            .await;

        assert_eq!(case.ensure(&default_capabilities()).await, "mock-sbx");
        assert_eq!(case.warm_status(&eng_sandbox).await, "ready");

        let plain = WarmPoolCase::new(&store, &[SessionRepoCacheAccess::All]).await;
        let plain_sandbox = plain.insert_ready(&SessionRepoCacheAccess::All).await;
        assert_eq!(
            plain
                .ensure_with_persona(&default_capabilities(), Some("eng"))
                .await,
            "mock-sbx"
        );
        assert_eq!(plain.warm_status(&plain_sandbox).await, "ready");
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn persona_warm_pools_reject_unusable_personas() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let runtime = runtime_with_personas(&store, backend.clone());
        let build = |runtime: &SessionRuntime,
                     harness: HarnessType,
                     repo_cache: SessionRepoCacheAccess,
                     persona: &str| {
            runtime
                .build_warm_pools(
                    vec![WarmPoolTarget {
                        harness,
                        repo_cache,
                        persona: Some(persona.to_owned()),
                        size: 1,
                    }],
                    WarmPoolConfig {
                        replenish_interval: Duration::from_secs(60),
                        bootstrap_iron_control_principal: "prn_test_bootstrap".to_owned(),
                        max_running_sandboxes: None,
                    },
                )
                .map(|pools| pools.is_some())
        };

        assert!(matches!(
            build(
                &runtime,
                HarnessType::Codex,
                SessionRepoCacheAccess::All,
                "eng"
            ),
            Ok(true)
        ));
        assert!(
            build(
                &runtime,
                HarnessType::Codex,
                SessionRepoCacheAccess::All,
                "missing"
            )
            .is_err(),
            "unknown personas are rejected"
        );
        assert!(
            build(
                &runtime,
                HarnessType::Codex,
                SessionRepoCacheAccess::All,
                "pinned"
            )
            .is_err(),
            "a pool on a harness the persona does not run is rejected"
        );
        assert!(matches!(
            build(
                &runtime,
                HarnessType::ClaudeCode,
                SessionRepoCacheAccess::All,
                "pinned"
            ),
            Ok(true)
        ));
        assert!(
            build(
                &runtime,
                HarnessType::Codex,
                SessionRepoCacheAccess::Public,
                "eng"
            )
            .is_err(),
            "personas outside public source roots cannot back public pools"
        );
        let without_registry = runtime_with(&store, backend);
        assert!(
            build(
                &without_registry,
                HarnessType::Codex,
                SessionRepoCacheAccess::All,
                "eng"
            )
            .is_err()
        );
    }

    #[test]
    fn persona_warm_pool_spec_carries_the_persona() {
        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let workload = SandboxWorkloadMode::codex_app_server(
            "centaur-agent:latest",
            Vec::new(),
            HarnessType::Codex,
        );
        let runtime = SandboxRuntime::backend_with_workload(backend, workload);
        let persona = warm_pool_case_personas()
            .context_for_access("eng", false, &SessionRepoCacheAccess::All)
            .unwrap();
        let spec = warm_pool_spec(
            &runtime.warm_spec_factory.expect("warm spec factory"),
            &WarmPoolTarget {
                harness: HarnessType::Codex,
                repo_cache: SessionRepoCacheAccess::All,
                persona: Some("eng".to_owned()),
                size: 1,
            },
            Some(&persona),
        );

        assert_eq!(crate::tests::env_value(&spec, "AGENT_PERSONA"), Some("eng"));
        assert_eq!(
            crate::tests::env_value(&spec, "CENTAUR_PERSONA_PROMPT_HASH"),
            Some("sha256:eng")
        );
        assert_eq!(crate::tests::env_value(&spec, "CENTAUR_THREAD_KEY"), None);
        assert!(
            spec.files
                .iter()
                .any(|file| file.target_path.ends_with("/AGENTS_PERSONA.md"))
        );
    }

    #[test]
    fn warm_pool_specs_boot_without_observability() {
        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let workload = SandboxWorkloadMode::codex_app_server(
            "centaur-agent:latest",
            Vec::new(),
            HarnessType::Codex,
        );
        let runtime = SandboxRuntime::backend_with_workload(backend, workload);
        let spec = warm_pool_spec(
            &runtime.warm_spec_factory.expect("warm spec factory"),
            &WarmPoolTarget {
                harness: HarnessType::ClaudeCode,
                repo_cache: SessionRepoCacheAccess::Public,
                persona: None,
                size: 1,
            },
            None,
        );

        assert_eq!(spec.args, vec!["harness-server", "claude-code"]);
        assert_eq!(spec.capabilities.repo_cache, RepoCacheAccess::Public);
        assert!(!spec.capabilities.observability_enabled);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn existing_running_sandbox_ensures_proxy_before_reuse() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:proxy-reuse-{}", uuid::Uuid::new_v4())).unwrap();
        store
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                None,
                json!({}),
                Default::default(),
            )
            .await
            .expect("create session");
        let execution_id = store
            .create_execution(&thread_key, None, json!({}))
            .await
            .expect("create execution")
            .execution
            .execution_id;

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let runtime = runtime_with(&store, backend.clone());
        let proxy_labels =
            BTreeMap::from([("centaur.slack_user_id".to_owned(), "U0123456789".to_owned())]);
        let sandbox_id = runtime
            .ensure_session_sandbox(EnsureSessionSandboxRequest {
                thread_key: &thread_key,
                harness_type: &HarnessType::Codex,
                persona_id: None,
                existing_sandbox_id: Some("sbx-existing"),
                existing_sandbox_capabilities: None,
                iron_control_principal: Some("principal-existing"),
                requester_principal: None,
                proxy_labels: &proxy_labels,
                desired_capabilities: &SessionSandboxCapabilities::default_enabled(),
                execution_id: &execution_id,
            })
            .await
            .expect("reuse existing sandbox");

        assert_eq!(sandbox_id, "sbx-existing");
        assert_eq!(
            backend.proxy_ensures(),
            vec![(
                "sbx-existing".to_owned(),
                "principal-existing".to_owned(),
                None,
                proxy_labels
            )]
        );
        reset_test_store(&store).await;
    }

    fn runtime_with_registrar(
        store: &PgSessionStore,
        backend: Arc<MockBackend>,
        registrar: SessionRegistrar,
    ) -> SessionRuntime {
        SessionRuntime::new(
            store.clone(),
            SandboxRuntime::backend(backend, SandboxSpec::new("mock")),
            registrar,
        )
    }

    async fn execute_with_metadata(
        runtime: &SessionRuntime,
        thread_key: &ThreadKey,
        metadata: Value,
    ) -> SessionExecution {
        runtime
            .execute_session(
                thread_key,
                ExecuteSessionInput {
                    idempotency_key: None,
                    metadata: Some(metadata),
                    input_lines: vec![
                        r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}"#
                            .to_owned(),
                    ],
                    idle_timeout_ms: None,
                    max_duration_ms: None,
                },
            )
            .await
            .expect("execute session")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn non_slack_execute_binds_no_requester() {
        let Some(store) = test_store().await else {
            return;
        };
        let Some((registrar, console)) = console_registrar().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let unique = uuid::Uuid::new_v4().simple().to_string();
        let slack_user = format!("U{}", unique[..10].to_uppercase());
        let thread_key = ThreadKey::parse(format!("linear:issue-{unique}:s:sess-1")).unwrap();

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let (io, _stdout, _stdin) = mock_io();
        backend.push_io(io).await;
        let runtime = runtime_with_registrar(&store, backend.clone(), registrar);

        runtime
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                None,
                None,
                HarnessConflictPolicy::Reject,
            )
            .await
            .expect("create session");

        let execution = execute_with_metadata(
            &runtime,
            &thread_key,
            json!({"slack_user_id": slack_user, "slack_team_id": "T123"}),
        )
        .await;
        store
            .complete_execution(&execution.execution_id)
            .await
            .expect("complete execution");

        let spec = backend.created_specs().pop().expect("created cold spec");
        assert_eq!(spec.iron_control_requester_principal, None);
        let slack_requesters: i64 =
            sqlx::query_scalar("SELECT count(*) FROM principals WHERE slack_user_id = $1")
                .bind(&slack_user)
                .fetch_one(&console)
                .await
                .unwrap();
        assert_eq!(
            slack_requesters, 0,
            "non-Slack executes must not upsert a Slack requester principal"
        );
        reset_test_store(&store).await;
    }

    /// A Console user who linked the Linear account `subject` through an
    /// enabled per-person Linear app; returns the user's email.
    async fn link_linear_account(console: &sqlx::PgPool, unique: &str, subject: &str) -> String {
        let email = format!("runtime-linked-{unique}@example.com");
        let user: i64 = sqlx::query_scalar(
            "INSERT INTO users (email, name, admin, status, created_at, updated_at) \
             VALUES ($1, 'Linked', false, 'active', now(), now()) RETURNING id",
        )
        .bind(&email)
        .fetch_one(console)
        .await
        .unwrap();
        let app: i64 = sqlx::query_scalar(
            "INSERT INTO oauth_apps (slug, provider, client_id, created_by_id, created_at, \
                                     updated_at) \
             VALUES ($1, 'linear', 'client', $2, now(), now()) RETURNING id",
        )
        .bind(format!("runtime-linked-{unique}"))
        .bind(user)
        .fetch_one(console)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO broker_credentials (oauth_app_id, created_by_id, provider_subject, \
                                             token_endpoint, created_at, updated_at) \
             VALUES ($1, $2, $3, 'https://example.invalid/token', now(), now())",
        )
        .bind(app)
        .bind(user)
        .bind(subject)
        .execute(console)
        .await
        .unwrap();
        email
    }

    async fn unlink_linear_account(console: &sqlx::PgPool, unique: &str) {
        let like = format!("runtime-linked-{unique}%");
        let email_like = format!("{like}@example.com");
        for (statement, pattern) in [
            (
                "DELETE FROM principal_roles WHERE principal_id IN \
                 (SELECT p.id FROM principals p JOIN users u ON u.id = p.console_user_id \
                  WHERE u.email LIKE $1)",
                &email_like,
            ),
            (
                "DELETE FROM principals WHERE console_user_id IN \
                 (SELECT id FROM users WHERE email LIKE $1)",
                &email_like,
            ),
            (
                "DELETE FROM broker_credentials WHERE oauth_app_id IN \
                 (SELECT id FROM oauth_apps WHERE slug LIKE $1)",
                &like,
            ),
            ("DELETE FROM oauth_apps WHERE slug LIKE $1", &like),
            // The `user-mcp` role keeps `created_by_id` pointing at the first
            // user provisioned in the database, so that user stays.
            (
                "DELETE FROM users WHERE email LIKE $1 \
                 AND NOT EXISTS (SELECT 1 FROM roles WHERE roles.created_by_id = users.id)",
                &email_like,
            ),
        ] {
            sqlx::query(statement)
                .bind(pattern)
                .execute(console)
                .await
                .unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn linked_linear_requester_binds_the_console_user_principal() {
        let Some(store) = test_store().await else {
            return;
        };
        let Some((registrar, console)) = console_registrar().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let unique = uuid::Uuid::new_v4().simple().to_string();
        let subject = format!("lin-user-{unique}");
        let email = link_linear_account(&console, &unique, &subject).await;
        let thread_key = ThreadKey::parse(format!("linear:issue-{unique}:c:comment-1")).unwrap();

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let (io, _stdout, stdin) = mock_io();
        backend.push_io(io).await;
        let runtime = runtime_with_registrar(&store, backend.clone(), registrar);
        runtime
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                None,
                None,
                HarnessConflictPolicy::Reject,
            )
            .await
            .expect("create session");

        let execution = execute_with_metadata(
            &runtime,
            &thread_key,
            json!({"linear_user_id": subject, "linear_user_name": "Ada"}),
        )
        .await;
        store
            .complete_execution(&execution.execution_id)
            .await
            .expect("complete execution");

        let expected: i64 = sqlx::query_scalar(
            "SELECT p.id FROM principals p JOIN users u ON u.id = p.console_user_id \
             WHERE u.email = $1",
        )
        .bind(&email)
        .fetch_one(&console)
        .await
        .expect("the linked user's principal was provisioned");
        let spec = backend.created_specs().pop().expect("created cold spec");
        assert_eq!(
            spec.iron_control_requester_principal,
            Some(centaur_console_db::oid("prn", expected))
        );
        assert!(
            events(&store, &thread_key)
                .await
                .iter()
                .all(|event| event.event_type != "session.requester_unresolved"),
            "a resolved requester records no unresolved event"
        );
        // The turn credits the linked user by name: they have no GitHub
        // connection, so no handle is offered.
        let note = first_input_text(stdin).await;
        assert!(note.starts_with("# Requester Context"), "{note}");
        assert!(note.contains("`Prompted by: Linked`"), "{note}");
        assert!(note.contains("GitHub handle verified: no"), "{note}");
        unlink_linear_account(&console, &unique).await;
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn linked_linear_requester_with_github_is_credited_by_handle() {
        let Some(store) = test_store().await else {
            return;
        };
        let Some((registrar, console)) = console_registrar().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let unique = uuid::Uuid::new_v4().simple().to_string();
        let subject = format!("lin-user-{unique}");
        let email = link_linear_account(&console, &unique, &subject).await;
        // The GitHub consent flow stores the login as a `github_login` label.
        let user: i64 = sqlx::query_scalar("SELECT id FROM users WHERE email = $1")
            .bind(&email)
            .fetch_one(&console)
            .await
            .unwrap();
        let github: i64 = sqlx::query_scalar(
            "INSERT INTO oauth_apps (slug, provider, client_id, created_by_id, created_at, \
                                     updated_at) \
             VALUES ($1, 'github', 'client', $2, now(), now()) RETURNING id",
        )
        .bind(format!("runtime-linked-{unique}-github"))
        .bind(user)
        .fetch_one(&console)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO broker_credentials (oauth_app_id, created_by_id, provider_subject, labels, \
                                             token_endpoint, created_at, updated_at) \
             VALUES ($1, $2, 'gh-1', '{\"github_login\": \"ada-gh\"}', \
                     'https://example.invalid/token', now(), now())",
        )
        .bind(github)
        .bind(user)
        .execute(&console)
        .await
        .unwrap();
        let thread_key = ThreadKey::parse(format!("linear:issue-{unique}")).unwrap();

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let (io, _stdout, stdin) = mock_io();
        backend.push_io(io).await;
        let runtime = runtime_with_registrar(&store, backend.clone(), registrar);
        runtime
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                None,
                None,
                HarnessConflictPolicy::Reject,
            )
            .await
            .expect("create session");
        let execution = execute_with_metadata(
            &runtime,
            &thread_key,
            json!({"linear_user_id": subject, "linear_user_name": "Ada"}),
        )
        .await;
        store
            .complete_execution(&execution.execution_id)
            .await
            .expect("complete execution");

        let note = first_input_text(stdin).await;
        assert!(note.contains("`Prompted by: @ada-gh`"), "{note}");
        assert!(note.contains("GitHub handle verified: yes"), "{note}");
        unlink_linear_account(&console, &unique).await;
        reset_test_store(&store).await;
    }

    /// The `# Requester Context` part of the first line the runtime wrote to
    /// the sandbox, or that line's whole content when there is none.
    async fn first_input_text(stdin: DuplexStream) -> String {
        use tokio::io::AsyncBufReadExt;
        let mut lines = tokio::io::BufReader::new(stdin).lines();
        let line = timeout(Duration::from_secs(5), lines.next_line())
            .await
            .expect("input line written")
            .expect("read input line")
            .expect("input line present");
        let line: Value = serde_json::from_str(&line).unwrap();
        let content = &line["message"]["content"];
        content
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|part| part["text"].as_str())
            .find(|text| text.starts_with("# Requester Context"))
            .map(str::to_owned)
            .unwrap_or_else(|| content.to_string())
    }

    #[test]
    fn linked_requester_note_names_the_handle_or_falls_back_to_the_name() {
        let with_handle = linked_requester_note(&LinkedRequesterAttribution {
            name: "Keith Lyons".to_owned(),
            github_login: Some("keith-gh".to_owned()),
        });
        assert!(with_handle.starts_with("# Requester Context\n"));
        assert!(with_handle.contains("- Name: Keith Lyons"));
        assert!(with_handle.contains("standalone line: `Prompted by: @keith-gh`"));
        assert!(with_handle.contains("`keith-gh`"));

        let name_only = linked_requester_note(&LinkedRequesterAttribution {
            name: "Keith Lyons".to_owned(),
            github_login: None,
        });
        assert!(name_only.contains("standalone line: `Prompted by: Keith Lyons`"));
        assert!(name_only.contains("Do not infer a GitHub username"));
        assert!(!name_only.contains('@'));
    }

    #[test]
    fn input_lines_with_user_note_prepends_to_user_turns_only() {
        let lines = input_lines_with_user_note(
            vec![
                r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}"#
                    .to_owned(),
                r#"{"type":"control"}"#.to_owned(),
                "raw".to_owned(),
            ],
            "# Requester Context",
        );
        let user: Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(user["message"]["content"][0]["text"], "# Requester Context");
        assert_eq!(user["message"]["content"][1]["text"], "hi");
        assert_eq!(lines[1], r#"{"type":"control"}"#);
        assert_eq!(lines[2], "raw");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unlinked_linear_requester_runs_without_a_requester_and_records_why() {
        let Some(store) = test_store().await else {
            return;
        };
        let Some((registrar, _console)) = console_registrar().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let unique = uuid::Uuid::new_v4().simple().to_string();
        let subject = format!("lin-ghost-{unique}");
        let thread_key = ThreadKey::parse(format!("linear:issue-{unique}:c:comment-1")).unwrap();

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let (io, _stdout, _stdin) = mock_io();
        backend.push_io(io).await;
        let runtime = runtime_with_registrar(&store, backend.clone(), registrar);
        runtime
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                None,
                None,
                HarnessConflictPolicy::Reject,
            )
            .await
            .expect("create session");

        let execution = execute_with_metadata(
            &runtime,
            &thread_key,
            json!({"linear_user_id": subject, "linear_user_name": "Ada"}),
        )
        .await;
        store
            .complete_execution(&execution.execution_id)
            .await
            .expect("complete execution");

        let spec = backend.created_specs().pop().expect("created cold spec");
        assert_eq!(spec.iron_control_requester_principal, None);
        let unresolved = events(&store, &thread_key)
            .await
            .into_iter()
            .find(|event| event.event_type == "session.requester_unresolved")
            .expect("an unlinked requester is recorded on the thread");
        assert_eq!(
            unresolved.execution_id.as_deref(),
            Some(execution.execution_id.as_str())
        );
        assert_eq!(
            unresolved.payload,
            json!({
                "execution_id": execution.execution_id,
                "reason": "not_linked",
                "provider": "linear",
                "subject": subject,
                "refused": false,
            })
        );
        reset_test_store(&store).await;
    }

    /// A real registrar on the Console test database. Without
    /// `CONSOLE_DB_TEST_DATABASE_URL` the test skips locally and fails in CI.
    async fn console_registrar() -> Option<(SessionRegistrar, sqlx::PgPool)> {
        let Ok(url) = std::env::var("CONSOLE_DB_TEST_DATABASE_URL") else {
            assert!(
                std::env::var_os("CI").is_none(),
                "CONSOLE_DB_TEST_DATABASE_URL must be set in CI"
            );
            eprintln!("skipping: CONSOLE_DB_TEST_DATABASE_URL not set");
            return None;
        };
        let pool = sqlx::PgPool::connect(&url)
            .await
            .expect("connect to the Console test database");
        let client = centaur_iron_control::IronControlClient::new(pool.clone());
        Some((SessionRegistrar::new(client), pool))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn required_linked_requester_refuses_an_unlinked_linear_turn() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let Some((registrar, _console)) = console_registrar().await else {
            return;
        };
        let thread_key = ThreadKey::parse(format!(
            "linear:issue-{}:c:comment-1",
            uuid::Uuid::new_v4().simple()
        ))
        .unwrap();

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let (io, _stdout, _stdin) = mock_io();
        backend.push_io(io).await;
        let runtime = runtime_with_registrar(&store, backend.clone(), registrar)
            .with_linked_requester_policy(LinkedRequesterPolicy::Required);

        runtime
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                None,
                None,
                HarnessConflictPolicy::Reject,
            )
            .await
            .expect("create session");

        let error = runtime
            .execute_session(
                &thread_key,
                ExecuteSessionInput {
                    idempotency_key: None,
                    metadata: Some(json!({"linear_user_id": "lin-user-1"})),
                    input_lines: vec![
                        r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}"#
                            .to_owned(),
                    ],
                    idle_timeout_ms: None,
                    max_duration_ms: None,
                },
            )
            .await
            .expect_err("an unlinked requester is refused");
        assert!(matches!(
            error,
            SessionRuntimeError::IronControl(IronControlError::RequesterNotLinked { .. })
        ));
        assert!(
            backend.created_specs().is_empty(),
            "a refused turn never starts a sandbox"
        );
        let latest = store
            .latest_execution_for_thread(&thread_key)
            .await
            .expect("load latest execution")
            .expect("execution exists");
        assert_eq!(latest.status, ExecutionStatus::Failed);
        let unresolved = events(&store, &thread_key)
            .await
            .into_iter()
            .find(|event| event.event_type == "session.requester_unresolved")
            .expect("the refusal is recorded on the thread");
        assert_eq!(unresolved.payload["refused"], json!(true));
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn required_linked_requester_refuses_before_enqueueing() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let Some((registrar, _console)) = console_registrar().await else {
            return;
        };
        let thread_key = ThreadKey::parse(format!(
            "linear:issue-{}:c:comment-1",
            uuid::Uuid::new_v4().simple()
        ))
        .unwrap();

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let runtime = runtime_with_registrar(&store, backend.clone(), registrar)
            .with_linked_requester_policy(LinkedRequesterPolicy::Required);
        runtime
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                None,
                None,
                HarnessConflictPolicy::Reject,
            )
            .await
            .expect("create session");

        let error = runtime
            .enqueue_session_execution(
                &thread_key,
                ExecuteSessionInput {
                    idempotency_key: None,
                    metadata: Some(json!({"linear_user_id": "lin-user-1"})),
                    input_lines: vec![
                        r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}"#
                            .to_owned(),
                    ],
                    idle_timeout_ms: None,
                    max_duration_ms: None,
                },
            )
            .await
            .expect_err("the HTTP path refuses an unlinked requester up front");
        assert!(matches!(
            error,
            SessionRuntimeError::IronControl(IronControlError::RequesterNotLinked { .. })
        ));
        assert!(
            store
                .latest_execution_for_thread(&thread_key)
                .await
                .expect("load latest execution")
                .is_none(),
            "a refused turn is never queued"
        );
        assert!(backend.created_specs().is_empty());
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn required_linked_requester_returns_an_accepted_retry() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let Some((registrar, _console)) = console_registrar().await else {
            return;
        };
        let thread_key = ThreadKey::parse(format!(
            "linear:issue-{}:c:comment-1",
            uuid::Uuid::new_v4().simple()
        ))
        .unwrap();

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let runtime = runtime_with_registrar(&store, backend.clone(), registrar)
            .with_linked_requester_policy(LinkedRequesterPolicy::Required);
        runtime
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                None,
                None,
                HarnessConflictPolicy::Reject,
            )
            .await
            .expect("create session");
        // Accepted earlier, e.g. before the person unlinked their account.
        let accepted = store
            .create_execution_with_request(
                &thread_key,
                Some("comment-1"),
                json!({"linear_user_id": "lin-user-1"}),
                json!({"input_lines": []}),
            )
            .await
            .expect("record accepted execution")
            .execution;
        store
            .complete_execution(&accepted.execution_id)
            .await
            .expect("complete execution");

        let retried = runtime
            .enqueue_session_execution(
                &thread_key,
                ExecuteSessionInput {
                    idempotency_key: Some("comment-1".to_owned()),
                    metadata: Some(json!({"linear_user_id": "lin-user-1"})),
                    input_lines: vec![
                        r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}"#
                            .to_owned(),
                    ],
                    idle_timeout_ms: None,
                    max_duration_ms: None,
                },
            )
            .await
            .expect("a retry gets its existing execution back");
        assert_eq!(retried.execution_id, accepted.execution_id);
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn linear_turn_past_max_duration_unbinds_the_requester_from_the_proxy() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let Some((registrar, _console)) = console_registrar().await else {
            return;
        };
        let thread_key = ThreadKey::parse(format!(
            "linear:issue-{}:c:comment-1",
            uuid::Uuid::new_v4().simple()
        ))
        .unwrap();

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let (io, _stdout, _stdin) = mock_io();
        backend.push_io(io).await;
        let runtime = runtime_with_registrar(&store, backend.clone(), registrar);

        runtime
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                None,
                None,
                HarnessConflictPolicy::Reject,
            )
            .await
            .expect("create session");
        runtime
            .execute_session(
                &thread_key,
                ExecuteSessionInput {
                    idempotency_key: None,
                    metadata: Some(json!({})),
                    input_lines: vec![
                        r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}"#
                            .to_owned(),
                    ],
                    idle_timeout_ms: None,
                    max_duration_ms: Some(50),
                },
            )
            .await
            .expect("execute session");

        // No terminal output ever arrives: the max-duration timer ends the turn.
        wait_for_event(&store, &thread_key, "session.execution_failed").await;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some((_sandbox_id, _principal_id, requester, _labels)) =
                backend.proxy_ensures().first()
            {
                assert_eq!(
                    requester, &None,
                    "the timed-out turn's requester is unbound"
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "max duration never unbound the requester"
            );
            sleep(Duration::from_millis(20)).await;
        }
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn linear_turn_end_unbinds_the_requester_from_the_proxy() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let Some((registrar, _console)) = console_registrar().await else {
            return;
        };
        let thread_key = ThreadKey::parse(format!(
            "linear:issue-{}:c:comment-1",
            uuid::Uuid::new_v4().simple()
        ))
        .unwrap();

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let (io, mut stdout, _stdin) = mock_io();
        backend.push_io(io).await;
        let runtime = runtime_with_registrar(&store, backend.clone(), registrar);

        runtime
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                None,
                None,
                HarnessConflictPolicy::Reject,
            )
            .await
            .expect("create session");
        execute_with_metadata(&runtime, &thread_key, json!({})).await;
        assert!(backend.proxy_ensures().is_empty());

        stdout
            .write_all(&completed_output_bytes("Done."))
            .await
            .expect("write terminal output");
        wait_for_event(&store, &thread_key, "session.execution_completed").await;
        let session = store.get_session(&thread_key).await.expect("load session");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let ensures = backend.proxy_ensures();
            if let Some((sandbox_id, principal_id, requester, _labels)) = ensures.first() {
                assert_eq!(Some(sandbox_id.as_str()), session.sandbox_id.as_deref());
                assert_eq!(
                    Some(principal_id.as_str()),
                    session.iron_control_principal.as_deref()
                );
                assert_eq!(requester, &None, "the turn's requester is unbound");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "turn end never unbound the requester"
            );
            sleep(Duration::from_millis(20)).await;
        }
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn linear_turn_end_retries_a_failed_requester_unbind() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let Some((registrar, _console)) = console_registrar().await else {
            return;
        };
        let thread_key = ThreadKey::parse(format!(
            "linear:issue-{}:c:comment-1",
            uuid::Uuid::new_v4().simple()
        ))
        .unwrap();

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let (io, mut stdout, _stdin) = mock_io();
        backend.push_io(io).await;
        let runtime = runtime_with_registrar(&store, backend.clone(), registrar);

        runtime
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                None,
                None,
                HarnessConflictPolicy::Reject,
            )
            .await
            .expect("create session");
        execute_with_metadata(&runtime, &thread_key, json!({})).await;
        assert!(backend.proxy_ensures().is_empty());
        backend.fail_next_proxy_ensures(2);

        stdout
            .write_all(&completed_output_bytes("Done."))
            .await
            .expect("write terminal output");
        wait_for_event(&store, &thread_key, "session.execution_completed").await;
        let session = store.get_session(&thread_key).await.expect("load session");
        let deadline = Instant::now() + Duration::from_secs(5);
        while backend.proxy_ensures().len() < 3 {
            assert!(
                Instant::now() < deadline,
                "the failed unbind was never retried"
            );
            sleep(Duration::from_millis(20)).await;
        }
        let ensures = backend.proxy_ensures();
        assert!(
            ensures.iter().all(|(sandbox_id, _, requester, _)| {
                Some(sandbox_id.as_str()) == session.sandbox_id.as_deref() && requester.is_none()
            }),
            "every attempt unbinds the requester"
        );
        reset_test_store(&store).await;
    }

    /// Reports every Linear requester as unlinked, and has a concurrent request
    /// with the same idempotency key accepted during the first lookup.
    struct AcceptedDuringLookupRegistrar {
        store: PgSessionStore,
        idempotency_key: &'static str,
        accepted: AtomicBool,
    }

    #[async_trait::async_trait]
    impl SessionPrincipalRegistrar for AcceptedDuringLookupRegistrar {
        async fn register_session(
            &self,
            _thread_key: &str,
            _metadata: Option<&Value>,
            _create_if_missing: bool,
        ) -> Result<Principal, IronControlError> {
            Ok(test_principal("prn_test"))
        }

        async fn register_requester(
            &self,
            thread_key: &str,
            _metadata: Option<&Value>,
            _create_if_missing: bool,
        ) -> Result<Option<Principal>, IronControlError> {
            if !self.accepted.swap(true, Ordering::SeqCst) {
                let thread_key = ThreadKey::parse(thread_key.to_owned()).unwrap();
                let accepted = self
                    .store
                    .create_execution_with_request(
                        &thread_key,
                        Some(self.idempotency_key),
                        json!({"linear_user_id": "lin-user-1"}),
                        json!({"input_lines": []}),
                    )
                    .await
                    .expect("accept the concurrent request")
                    .execution;
                self.store
                    .complete_execution(&accepted.execution_id)
                    .await
                    .expect("complete execution");
            }
            Err(IronControlError::RequesterNotLinked {
                provider: "linear",
                subject: "lin-user-1".to_owned(),
            })
        }

        async fn get_principal(&self, principal: &str) -> Result<Principal, IronControlError> {
            Ok(test_principal(principal))
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn required_linked_requester_returns_a_retry_accepted_during_the_lookup() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key = ThreadKey::parse(format!(
            "linear:issue-{}:c:comment-1",
            uuid::Uuid::new_v4().simple()
        ))
        .unwrap();

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let runtime = SessionRuntime::new(
            store.clone(),
            SandboxRuntime::backend(backend.clone(), SandboxSpec::new("mock")),
            AcceptedDuringLookupRegistrar {
                store: store.clone(),
                idempotency_key: "comment-1",
                accepted: AtomicBool::new(false),
            },
        )
        .with_linked_requester_policy(LinkedRequesterPolicy::Required);
        runtime
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                None,
                None,
                HarnessConflictPolicy::Reject,
            )
            .await
            .expect("create session");

        let retried = runtime
            .enqueue_session_execution(
                &thread_key,
                ExecuteSessionInput {
                    idempotency_key: Some("comment-1".to_owned()),
                    metadata: Some(json!({"linear_user_id": "lin-user-1"})),
                    input_lines: vec![
                        r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}"#
                            .to_owned(),
                    ],
                    idle_timeout_ms: None,
                    max_duration_ms: None,
                },
            )
            .await
            .expect("a retry accepted during the lookup gets that execution back");
        let accepted = store
            .execution_for_idempotency_key(&thread_key, "comment-1")
            .await
            .expect("load accepted execution")
            .expect("the concurrent request was accepted");
        assert_eq!(retried.execution_id, accepted.execution_id);
        assert!(backend.created_specs().is_empty());
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn linear_turn_end_unbind_waits_for_the_proxy_binding_lock() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let Some((registrar, _console)) = console_registrar().await else {
            return;
        };
        let thread_key = ThreadKey::parse(format!(
            "linear:issue-{}:c:comment-1",
            uuid::Uuid::new_v4().simple()
        ))
        .unwrap();

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let (io, mut stdout, _stdin) = mock_io();
        backend.push_io(io).await;
        let runtime = runtime_with_registrar(&store, backend.clone(), registrar);

        runtime
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                None,
                None,
                HarnessConflictPolicy::Reject,
            )
            .await
            .expect("create session");
        execute_with_metadata(&runtime, &thread_key, json!({})).await;
        assert!(backend.proxy_ensures().is_empty());

        // Another replica is mid-binding for this thread.
        let binding = store
            .lock_proxy_binding(&thread_key)
            .await
            .expect("take the proxy-binding lock");
        stdout
            .write_all(&completed_output_bytes("Done."))
            .await
            .expect("write terminal output");
        wait_for_event(&store, &thread_key, "session.execution_completed").await;
        sleep(Duration::from_millis(300)).await;
        assert!(
            backend.proxy_ensures().is_empty(),
            "the unbind waits while another binding holds the lock"
        );

        drop(binding);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some((_sandbox_id, _principal_id, requester, _labels)) =
                backend.proxy_ensures().first()
            {
                assert_eq!(requester, &None, "the turn's requester is unbound");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the unbind never ran after the lock was released"
            );
            sleep(Duration::from_millis(20)).await;
        }
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reused_sandbox_rebind_waits_for_the_proxy_binding_lock() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let Some((registrar, _console)) = console_registrar().await else {
            return;
        };
        let thread_key = ThreadKey::parse(format!(
            "linear:issue-{}:c:comment-1",
            uuid::Uuid::new_v4().simple()
        ))
        .unwrap();

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let (io, mut stdout, _stdin) = mock_io();
        backend.push_io(io).await;
        let runtime = runtime_with_registrar(&store, backend.clone(), registrar);

        runtime
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                None,
                None,
                HarnessConflictPolicy::Reject,
            )
            .await
            .expect("create session");
        execute_with_metadata(&runtime, &thread_key, json!({})).await;
        stdout
            .write_all(&completed_output_bytes("Done."))
            .await
            .expect("write terminal output");
        wait_for_event(&store, &thread_key, "session.execution_completed").await;
        let deadline = Instant::now() + Duration::from_secs(5);
        while backend.proxy_ensures().is_empty() {
            assert!(
                Instant::now() < deadline,
                "the first turn was never unbound"
            );
            sleep(Duration::from_millis(20)).await;
        }

        // The next turn reuses the sandbox while another replica holds the lock.
        let (io, _stdout, _stdin) = mock_io();
        backend.push_io(io).await;
        let binding = store
            .lock_proxy_binding(&thread_key)
            .await
            .expect("take the proxy-binding lock");
        runtime
            .enqueue_session_execution(
                &thread_key,
                ExecuteSessionInput {
                    idempotency_key: None,
                    metadata: Some(json!({})),
                    input_lines: vec![
                        r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}"#
                            .to_owned(),
                    ],
                    idle_timeout_ms: None,
                    max_duration_ms: None,
                },
            )
            .await
            .expect("enqueue the next turn");
        sleep(Duration::from_millis(300)).await;
        assert_eq!(
            backend.proxy_ensures().len(),
            1,
            "the next turn's rebind waits while another binding holds the lock"
        );

        drop(binding);
        let deadline = Instant::now() + Duration::from_secs(5);
        while backend.proxy_ensures().len() < 2 {
            assert!(
                Instant::now() < deadline,
                "the next turn never rebound after the lock was released"
            );
            sleep(Duration::from_millis(20)).await;
        }
        reset_test_store(&store).await;
    }

    /// Runs one Linear turn to completion and waits for its turn-end unbind,
    /// returning the session's sandbox id.
    async fn complete_linear_turn_and_unbind(
        runtime: &SessionRuntime,
        store: &PgSessionStore,
        backend: &MockBackend,
        thread_key: &ThreadKey,
    ) -> String {
        let (io, mut stdout, _stdin) = mock_io();
        backend.push_io(io).await;
        runtime
            .create_or_get_session(
                thread_key,
                &HarnessType::Codex,
                None,
                None,
                HarnessConflictPolicy::Reject,
            )
            .await
            .expect("create session");
        execute_with_metadata(runtime, thread_key, json!({})).await;
        stdout
            .write_all(&completed_output_bytes("Done."))
            .await
            .expect("write terminal output");
        wait_for_event(store, thread_key, "session.execution_completed").await;
        let deadline = Instant::now() + Duration::from_secs(5);
        while backend.proxy_ensures().is_empty() {
            assert!(Instant::now() < deadline, "the turn was never unbound");
            sleep(Duration::from_millis(20)).await;
        }
        store
            .get_session(thread_key)
            .await
            .expect("load session")
            .sandbox_id
            .expect("session has a sandbox")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resumed_sandbox_waits_for_the_proxy_binding_lock_before_resuming() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let Some((registrar, _console)) = console_registrar().await else {
            return;
        };
        let thread_key = ThreadKey::parse(format!(
            "linear:issue-{}:c:comment-1",
            uuid::Uuid::new_v4().simple()
        ))
        .unwrap();

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let runtime = runtime_with_registrar(&store, backend.clone(), registrar);
        let sandbox_id =
            complete_linear_turn_and_unbind(&runtime, &store, &backend, &thread_key).await;
        backend.set_observed_status(&sandbox_id, SandboxStatus::Suspended);

        // Resume recreates the proxy from the requester annotation, so it must
        // not start while another replica holds the lock.
        let (io, _stdout, _stdin) = mock_io();
        backend.push_io(io).await;
        let binding = store
            .lock_proxy_binding(&thread_key)
            .await
            .expect("take the proxy-binding lock");
        runtime
            .enqueue_session_execution(
                &thread_key,
                ExecuteSessionInput {
                    idempotency_key: None,
                    metadata: Some(json!({})),
                    input_lines: vec![
                        r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}"#
                            .to_owned(),
                    ],
                    idle_timeout_ms: None,
                    max_duration_ms: None,
                },
            )
            .await
            .expect("enqueue the next turn");
        sleep(Duration::from_millis(300)).await;
        assert_eq!(
            backend.status_of(&sandbox_id),
            Some(SandboxStatus::Suspended),
            "resume waits while another binding holds the lock"
        );
        assert_eq!(backend.proxy_ensures().len(), 1);

        drop(binding);
        let deadline = Instant::now() + Duration::from_secs(5);
        while backend.proxy_ensures().len() < 2 {
            assert!(
                Instant::now() < deadline,
                "the resumed turn never rebound after the lock was released"
            );
            sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(backend.status_of(&sandbox_id), Some(SandboxStatus::Running));
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn linear_turn_end_unbind_skips_a_sandbox_that_is_no_longer_running() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let Some((registrar, _console)) = console_registrar().await else {
            return;
        };
        let thread_key = ThreadKey::parse(format!(
            "linear:issue-{}:c:comment-1",
            uuid::Uuid::new_v4().simple()
        ))
        .unwrap();

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let (io, mut stdout, _stdin) = mock_io();
        backend.push_io(io).await;
        let runtime = runtime_with_registrar(&store, backend.clone(), registrar);
        runtime
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                None,
                None,
                HarnessConflictPolicy::Reject,
            )
            .await
            .expect("create session");
        execute_with_metadata(&runtime, &thread_key, json!({})).await;
        let sandbox_id = store
            .get_session(&thread_key)
            .await
            .expect("load session")
            .sandbox_id
            .expect("session has a sandbox");

        // The sandbox is paused before the unbind gets the lock.
        let binding = store
            .lock_proxy_binding(&thread_key)
            .await
            .expect("take the proxy-binding lock");
        stdout
            .write_all(&completed_output_bytes("Done."))
            .await
            .expect("write terminal output");
        wait_for_event(&store, &thread_key, "session.execution_completed").await;
        backend.set_observed_status(&sandbox_id, SandboxStatus::Suspended);
        drop(binding);
        sleep(Duration::from_millis(300)).await;
        assert!(
            backend.proxy_ensures().is_empty(),
            "a paused sandbox's proxy is left for resume to rebind"
        );
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn linear_turn_end_unbinds_a_sandbox_whose_status_is_unknown() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let Some((registrar, _console)) = console_registrar().await else {
            return;
        };
        let thread_key = ThreadKey::parse(format!(
            "linear:issue-{}:c:comment-1",
            uuid::Uuid::new_v4().simple()
        ))
        .unwrap();

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let (io, mut stdout, _stdin) = mock_io();
        backend.push_io(io).await;
        let runtime = runtime_with_registrar(&store, backend.clone(), registrar);
        runtime
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                None,
                None,
                HarnessConflictPolicy::Reject,
            )
            .await
            .expect("create session");
        execute_with_metadata(&runtime, &thread_key, json!({})).await;
        let sandbox_id = store
            .get_session(&thread_key)
            .await
            .expect("load session")
            .sandbox_id
            .expect("session has a sandbox");

        // The backend loses sight of the pod, which may still be running.
        let binding = store
            .lock_proxy_binding(&thread_key)
            .await
            .expect("take the proxy-binding lock");
        stdout
            .write_all(&completed_output_bytes("Done."))
            .await
            .expect("write terminal output");
        wait_for_event(&store, &thread_key, "session.execution_completed").await;
        backend.set_observed_status(&sandbox_id, SandboxStatus::Unknown("unknown".to_owned()));
        drop(binding);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some((_sandbox_id, _principal_id, requester, _labels)) =
                backend.proxy_ensures().first()
            {
                assert_eq!(requester, &None, "the turn's requester is unbound");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "an unknown status skipped the unbind"
            );
            sleep(Duration::from_millis(20)).await;
        }
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn idle_pause_waits_for_the_proxy_binding_lock() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let Some((registrar, _console)) = console_registrar().await else {
            return;
        };
        let thread_key = ThreadKey::parse(format!(
            "linear:issue-{}:c:comment-1",
            uuid::Uuid::new_v4().simple()
        ))
        .unwrap();

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let runtime = runtime_with_registrar(&store, backend.clone(), registrar);
        let sandbox_id =
            complete_linear_turn_and_unbind(&runtime, &store, &backend, &thread_key).await;

        // Pausing tears down the proxy, so it waits for a binding in flight.
        let binding = store
            .lock_proxy_binding(&thread_key)
            .await
            .expect("take the proxy-binding lock");
        let pause = tokio::spawn({
            let runtime = runtime.clone();
            let thread_key = thread_key.clone();
            async move { runtime.pause_idle_session(&thread_key).await }
        });
        sleep(Duration::from_millis(300)).await;
        assert!(!pause.is_finished(), "the pause waits for the lock");
        assert_ne!(
            backend.status_of(&sandbox_id),
            Some(SandboxStatus::Suspended)
        );

        drop(binding);
        let paused = tokio::time::timeout(Duration::from_secs(5), pause)
            .await
            .expect("the pause runs once the lock is released")
            .expect("join pause")
            .expect("pause the sandbox");
        assert!(paused);
        assert_eq!(
            backend.status_of(&sandbox_id),
            Some(SandboxStatus::Suspended)
        );
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn running_limit_rejects_without_mutating_existing_sandboxes() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        backend.set_observed_status("sbx-created", SandboxStatus::Created);
        backend.set_observed_status("sbx-running-1", SandboxStatus::Running);
        backend.set_observed_status("sbx-running-2", SandboxStatus::Running);
        backend.set_observed_status("sbx-paused", SandboxStatus::Suspended);
        let controller = SandboxCapacityController::new(
            store,
            Arc::new(SandboxManager::new(backend.clone())),
            SandboxCapacityConfig { max_running: 2 },
        );
        let trigger_thread = ThreadKey::parse("test:capacity-trigger").unwrap();
        let action_ran = AtomicBool::new(false);

        let error = controller
            .run_with_capacity(&trigger_thread, "exe-trigger", "cold_create", || async {
                action_ran.store(true, Ordering::SeqCst);
                Ok(())
            })
            .await
            .expect_err("reject at observed limit");

        assert!(matches!(
            error,
            SessionRuntimeError::CapacityExceeded {
                max_running: 2,
                running: 2,
                operation: "cold_create",
            }
        ));
        assert!(!action_ran.load(Ordering::SeqCst));
        assert!(backend.stopped().is_empty());
        assert_eq!(
            backend.status_of("sbx-created"),
            Some(SandboxStatus::Created)
        );
        assert_eq!(
            backend.status_of("sbx-running-1"),
            Some(SandboxStatus::Running)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn running_limit_admits_below_limit_excluding_ready_warm_sandboxes() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let warm_id = format!("sbx-warm-{}", uuid::Uuid::new_v4());
        store
            .insert_ready_warm_sandbox(&warm_id, "test-workload")
            .await
            .expect("insert ready warm sandbox");
        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        backend.set_observed_status("sbx-created", SandboxStatus::Created);
        backend.set_observed_status("sbx-running", SandboxStatus::Running);
        backend.set_observed_status("sbx-paused", SandboxStatus::Suspended);
        backend.set_observed_status(&warm_id, SandboxStatus::Running);
        let controller = SandboxCapacityController::new(
            store.clone(),
            Arc::new(SandboxManager::new(backend)),
            SandboxCapacityConfig { max_running: 2 },
        );
        let trigger_thread = ThreadKey::parse("test:capacity-trigger").unwrap();
        let action_ran = AtomicBool::new(false);

        controller
            .run_with_capacity(&trigger_thread, "exe-trigger", "resume", || async {
                action_ran.store(true, Ordering::SeqCst);
                Ok(())
            })
            .await
            .expect("admit below limit");

        assert!(action_ran.load(Ordering::SeqCst));
        store
            .mark_warm_sandbox_failed(&warm_id, "test cleanup")
            .await
            .expect("clean up warm sandbox");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn workflow_cleanup_stops_and_clears_owned_sandbox() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let workflow_run_id = format!("run-{}", uuid::Uuid::new_v4());
        let thread_key =
            ThreadKey::parse(format!("test:wf-cleanup-{}", uuid::Uuid::new_v4())).unwrap();
        store
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                None,
                json!({
                    "source": "absurd_workflow",
                    "workflow_run_id": workflow_run_id,
                    "workflow_owned_thread": true,
                }),
                Default::default(),
            )
            .await
            .expect("create session");
        store
            .update_sandbox_id(&thread_key, Some("sbx-owned"))
            .await
            .expect("set sandbox id");
        store
            .insert_ready_warm_sandbox("sbx-owned", "test-workload")
            .await
            .expect("insert warm sandbox");
        assert_eq!(
            store
                .claim_ready_warm_sandbox("test-workload", thread_key.as_str())
                .await
                .expect("claim warm sandbox"),
            Some("sbx-owned".to_owned())
        );
        assert!(
            store
                .list_referenced_sandbox_ids()
                .await
                .expect("list referenced sandboxes")
                .contains(&"sbx-owned".to_owned())
        );

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let runtime = runtime_with(&store, backend.clone());
        let report = runtime
            .stop_workflow_owned_sandboxes(&workflow_run_id, "test")
            .await
            .expect("cleanup workflow sandboxes");

        assert_eq!(report.stopped, vec!["sbx-owned".to_owned()]);
        assert_eq!(backend.stopped(), vec!["sbx-owned".to_owned()]);
        assert_eq!(
            store.get_session(&thread_key).await.unwrap().sandbox_id,
            None
        );
        assert!(
            !store
                .list_referenced_sandbox_ids()
                .await
                .expect("list referenced sandboxes")
                .contains(&"sbx-owned".to_owned())
        );
        let all = events(&store, &thread_key).await;
        assert!(all.iter().any(|event| {
            event.event_type == "session.workflow_sandbox_stopped"
                && event.payload["workflow_run_id"] == json!(workflow_run_id)
                && event.payload["cleared"] == json!(true)
        }));
        reset_test_store(&store).await;
    }

    /// A session holding `sandbox_id`, claimed from the warm pool.
    async fn session_with_warm_sandbox(
        store: &PgSessionStore,
        name: &str,
        metadata: Value,
        sandbox_id: &str,
    ) -> ThreadKey {
        let thread_key = ThreadKey::parse(format!("test:{name}-{}", uuid::Uuid::new_v4())).unwrap();
        store
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                None,
                metadata,
                Default::default(),
            )
            .await
            .expect("create session");
        store
            .update_sandbox_id(&thread_key, Some(sandbox_id))
            .await
            .expect("set sandbox id");
        store
            .insert_ready_warm_sandbox(sandbox_id, "test-workload")
            .await
            .expect("insert warm sandbox");
        store
            .claim_ready_warm_sandbox("test-workload", thread_key.as_str())
            .await
            .expect("claim warm sandbox");
        thread_key
    }

    async fn is_referenced(store: &PgSessionStore, sandbox_id: &str) -> bool {
        store
            .list_referenced_sandbox_ids()
            .await
            .expect("list referenced sandboxes")
            .contains(&sandbox_id.to_owned())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn release_session_sandbox_refuses_active_turn_then_stops_and_clears() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            session_with_warm_sandbox(&store, "release", json!({}), "sbx-release").await;
        let execution = store
            .create_execution(&thread_key, None, json!({}))
            .await
            .expect("create execution")
            .execution;
        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let runtime = runtime_with(&store, backend.clone());

        let refused = |result: Result<Option<String>, SessionRuntimeError>| {
            matches!(
                result,
                Err(SessionRuntimeError::Store(
                    SessionStoreError::ExecutionActive { .. }
                ))
            )
        };
        assert!(refused(runtime.release_session_sandbox(&thread_key).await));
        store
            .mark_execution_running(&execution.execution_id)
            .await
            .expect("mark execution running");
        assert!(refused(runtime.release_session_sandbox(&thread_key).await));
        assert!(backend.stopped().is_empty());
        assert_eq!(
            store.get_session(&thread_key).await.unwrap().sandbox_id,
            Some("sbx-release".to_owned())
        );

        store
            .complete_execution(&execution.execution_id)
            .await
            .expect("complete execution");
        assert_eq!(
            runtime
                .release_session_sandbox(&thread_key)
                .await
                .expect("release sandbox"),
            Some("sbx-release".to_owned())
        );
        assert_eq!(backend.stopped(), vec!["sbx-release".to_owned()]);
        assert_eq!(
            store.get_session(&thread_key).await.unwrap().sandbox_id,
            None
        );
        assert!(!is_referenced(&store, "sbx-release").await);
        assert!(events(&store, &thread_key).await.iter().any(|event| {
            event.event_type == "session.sandbox_released"
                && event.payload["sandbox_id"] == json!("sbx-release")
        }));
        assert_eq!(
            runtime
                .release_session_sandbox(&thread_key)
                .await
                .expect("release without sandbox"),
            None
        );
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn release_session_sandbox_leaves_failed_stop_for_cleanup() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            session_with_warm_sandbox(&store, "release-fail", json!({}), "sbx-release-fail").await;
        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        backend.fail_stop();
        let runtime = runtime_with(&store, backend.clone());

        assert!(matches!(
            runtime.release_session_sandbox(&thread_key).await,
            Err(SessionRuntimeError::Sandbox(_))
        ));
        // Detached and unreferenced, so the cleanup worker reaps it.
        assert_eq!(
            store.get_session(&thread_key).await.unwrap().sandbox_id,
            None
        );
        assert!(!is_referenced(&store, "sbx-release-fail").await);
        assert!(events(&store, &thread_key).await.iter().any(|event| {
            event.event_type == "session.sandbox_release_failed"
                && event.payload["sandbox_id"] == json!("sbx-release-fail")
        }));
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn detached_warm_sandbox_is_unreferenced_before_it_is_stopped() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key = session_with_warm_sandbox(&store, "detach", json!({}), "sbx-detach").await;

        // A crash after the detach commits must still leave the sandbox to the
        // cleanup worker.
        assert_eq!(
            store
                .detach_idle_session_sandbox(&thread_key)
                .await
                .expect("detach sandbox"),
            Some("sbx-detach".to_owned())
        );
        assert!(!is_referenced(&store, "sbx-detach").await);
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn release_session_sandbox_refuses_workflow_owned_session() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key = session_with_warm_sandbox(
            &store,
            "release-wf",
            json!({
                "source": "absurd_workflow",
                "workflow_run_id": "run-release",
                "workflow_owned_thread": true,
            }),
            "sbx-release-wf",
        )
        .await;
        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let runtime = runtime_with(&store, backend.clone());

        assert!(matches!(
            runtime.release_session_sandbox(&thread_key).await,
            Err(SessionRuntimeError::Store(
                SessionStoreError::WorkflowOwnedSandbox { .. }
            ))
        ));
        assert!(backend.stopped().is_empty());
        assert_eq!(
            store.get_session(&thread_key).await.unwrap().sandbox_id,
            Some("sbx-release-wf".to_owned())
        );
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn workflow_cleanup_preserves_explicit_unowned_thread_key() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let workflow_run_id = format!("run-{}", uuid::Uuid::new_v4());
        let thread_key =
            ThreadKey::parse(format!("test:wf-explicit-{}", uuid::Uuid::new_v4())).unwrap();
        store
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                None,
                json!({
                    "source": "absurd_workflow",
                    "workflow_run_id": workflow_run_id,
                }),
                Default::default(),
            )
            .await
            .expect("create session");
        store
            .update_sandbox_id(&thread_key, Some("sbx-explicit"))
            .await
            .expect("set sandbox id");

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let runtime = runtime_with(&store, backend.clone());
        let report = runtime
            .stop_workflow_owned_sandboxes(&workflow_run_id, "test")
            .await
            .expect("cleanup workflow sandboxes");

        assert!(report.stopped.is_empty());
        assert!(backend.stopped().is_empty());
        assert_eq!(
            store.get_session(&thread_key).await.unwrap().sandbox_id,
            Some("sbx-explicit".to_owned())
        );
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn workflow_cleanup_clears_owned_sandbox_when_backend_reports_missing() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let workflow_run_id = format!("run-{}", uuid::Uuid::new_v4());
        let thread_key =
            ThreadKey::parse(format!("test:wf-missing-{}", uuid::Uuid::new_v4())).unwrap();
        store
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                None,
                json!({
                    "source": "absurd_workflow",
                    "workflow_run_id": workflow_run_id,
                    "workflow_owned_thread": true,
                }),
                Default::default(),
            )
            .await
            .expect("create session");
        store
            .update_sandbox_id(&thread_key, Some("sbx-missing"))
            .await
            .expect("set sandbox id");

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        backend.mark_stop_missing("sbx-missing");
        let runtime = runtime_with(&store, backend);
        let report = runtime
            .stop_workflow_owned_sandboxes(&workflow_run_id, "test")
            .await
            .expect("cleanup workflow sandboxes");

        assert_eq!(report.missing, vec!["sbx-missing".to_owned()]);
        assert_eq!(
            store.get_session(&thread_key).await.unwrap().sandbox_id,
            None
        );
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resume_failure_replaces_sandbox_and_preserves_harness_thread_id() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:resume-failed-{}", uuid::Uuid::new_v4())).unwrap();
        store
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                None,
                json!({}),
                Default::default(),
            )
            .await
            .expect("create session");
        store
            .update_sandbox_id(&thread_key, Some("sbx-old"))
            .await
            .expect("set sandbox id");
        store
            .update_harness_thread_id(&thread_key, Some("harness-thread-1"))
            .await
            .expect("set harness thread id");
        let execution_id = store
            .create_execution(&thread_key, None, json!({}))
            .await
            .expect("create execution")
            .execution
            .execution_id;

        let backend = Arc::new(MockBackend::new(SandboxStatus::Suspended, Vec::new()));
        backend.fail_resume();
        let runtime = runtime_with(&store, backend);
        let sandbox_id = runtime
            .ensure_session_sandbox(EnsureSessionSandboxRequest {
                thread_key: &thread_key,
                harness_type: &HarnessType::Codex,
                persona_id: None,
                existing_sandbox_id: Some("sbx-old"),
                existing_sandbox_capabilities: None,
                iron_control_principal: None,
                requester_principal: None,
                proxy_labels: &BTreeMap::new(),
                desired_capabilities: &SessionSandboxCapabilities::default_enabled(),
                execution_id: &execution_id,
            })
            .await
            .expect("resume failure should fall through to replacement");

        assert_eq!(sandbox_id, "mock-sbx");
        let session = store.get_session(&thread_key).await.unwrap();
        assert_eq!(session.sandbox_id, Some("mock-sbx".to_owned()));
        assert_eq!(
            session.harness_thread_id,
            Some("harness-thread-1".to_owned())
        );
        let all = events(&store, &thread_key).await;
        assert!(
            all.iter()
                .any(|event| event.event_type == "session.sandbox_resume_failed")
        );
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_pipe_ensure_opens_one_io_per_sandbox() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:pipe-race-{}", uuid::Uuid::new_v4())).unwrap();
        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let (first_io, _first_stdout, _first_stdin) = mock_io();
        let (second_io, _second_stdout, _second_stdin) = mock_io();
        backend.push_io(first_io).await;
        backend.push_io(second_io).await;

        let runtime = runtime_with(&store, backend.clone());
        let (first, second) = tokio::join!(
            runtime.ensure_session_pipe(&thread_key, "sbx-pipe-race"),
            runtime.ensure_session_pipe(&thread_key, "sbx-pipe-race"),
        );

        first.expect("first pipe ensure should succeed");
        second.expect("second pipe ensure should reuse the first pipe");
        assert_eq!(backend.opens(), 1);
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stdout_eof_recovers_terminal_output_from_recorded_logs() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:eof-recorded-{}", uuid::Uuid::new_v4())).unwrap();
        let execution_id =
            orphaned_execution(&store, &thread_key, Some("sbx-recorded"), true).await;

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let (io, stdout, _stdin) = mock_io();
        backend.push_io(io).await;

        let runtime = runtime_with(&store, backend.clone());
        claim_test_stdout_owner(&runtime, &execution_id).await;
        runtime
            .ensure_session_pipe(&thread_key, "sbx-recorded")
            .await
            .expect("open initial pipe");
        backend.set_recorded_output(completed_output_lines("Recovered from pod logs."));
        drop(stdout);

        wait_for_event(&store, &thread_key, "session.execution_completed").await;
        let all = events(&store, &thread_key).await;
        assert!(
            all.iter()
                .any(|event| event.event_type == "session.stdout_pump_recovered"),
            "expected recorded-output recovery event"
        );
        assert!(
            !all.iter()
                .any(|event| event.event_type == "session.stdout_pump_reattached"),
            "recorded terminal output should avoid a live reattach"
        );
        assert!(
            !all.iter()
                .any(|event| event.event_type == "session.execution_failed"),
            "stdout eof should not fail an active execution when logs contain a terminal turn"
        );
        let completed = all
            .iter()
            .find(|event| event.event_type == "session.execution_completed")
            .expect("completed event");
        assert_eq!(
            completed.payload["result_text"].as_str(),
            Some("Recovered from pod logs.")
        );
        assert_eq!(backend.opens(), 1);
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stdout_eof_reattaches_and_delivers_late_terminal_output() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:eof-reattach-{}", uuid::Uuid::new_v4())).unwrap();
        let execution_id =
            orphaned_execution(&store, &thread_key, Some("sbx-reattach"), true).await;

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let (first_io, mut first_stdout, _first_stdin) = mock_io();
        let (second_io, mut second_stdout, _second_stdin) = mock_io();
        backend.push_io(first_io).await;
        backend.push_io(second_io).await;

        let runtime = runtime_with(&store, backend.clone());
        claim_test_stdout_owner(&runtime, &execution_id).await;
        runtime
            .ensure_session_pipe(&thread_key, "sbx-reattach")
            .await
            .expect("open initial pipe");
        first_stdout
            .write_all(b"{\"type\":\"thread.started\",\"thread_id\":\"mock-thread\"}\n")
            .await
            .unwrap();
        drop(first_stdout);

        wait_for_event(&store, &thread_key, "session.stdout_pump_reattached").await;
        second_stdout
            .write_all(&completed_output_bytes("Completed after reattach."))
            .await
            .unwrap();

        wait_for_event(&store, &thread_key, "session.execution_completed").await;
        let all = events(&store, &thread_key).await;
        assert!(
            !all.iter()
                .any(|event| event.event_type == "session.execution_failed"),
            "reattached stdout should not produce the old false failure"
        );
        let completed = all
            .iter()
            .find(|event| event.event_type == "session.execution_completed")
            .expect("completed event");
        assert_eq!(
            completed.payload["result_text"].as_str(),
            Some("Completed after reattach.")
        );
        assert_eq!(backend.opens(), 2);
        reset_test_store(&store).await;
    }

    /// A drain issued during a rollout must not kill a sandbox whose session
    /// still has an in-flight turn, unless the caller forces it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drain_skips_busy_sandbox_unless_forced() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:drain-busy-{}", uuid::Uuid::new_v4())).unwrap();
        // A session that owns a sandbox and has a running execution is "busy".
        let _execution_id = orphaned_execution(&store, &thread_key, Some("sbx-busy"), true).await;

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        backend.set_observed_status("sbx-busy", SandboxStatus::Running);
        let runtime = runtime_with(&store, backend.clone());

        // An unforced drain leaves the busy sandbox running and reports it.
        let report = runtime.drain(false).await.expect("drain");
        assert_eq!(report.busy, vec!["sbx-busy".to_owned()]);
        assert!(
            report.stopped.is_empty(),
            "busy sandbox must not be stopped"
        );
        assert!(backend.stopped().is_empty());

        // A forced drain stops it regardless of the active execution.
        let report = runtime.drain(true).await.expect("force drain");
        assert!(report.busy.is_empty());
        assert_eq!(report.stopped, vec!["sbx-busy".to_owned()]);
        assert_eq!(backend.stopped(), vec!["sbx-busy".to_owned()]);
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unforced_drain_only_stops_sandboxes_proven_idle() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let idle_thread =
            ThreadKey::parse(format!("test:drain-idle-{}", uuid::Uuid::new_v4())).unwrap();
        store
            .create_or_get_session(
                &idle_thread,
                &HarnessType::Codex,
                None,
                json!({}),
                Default::default(),
            )
            .await
            .expect("create idle session");
        store
            .update_sandbox_id(&idle_thread, Some("sbx-idle"))
            .await
            .expect("assign idle sandbox");
        store
            .insert_ready_warm_sandbox("sbx-warm", "test-workload")
            .await
            .expect("insert ready warm sandbox");

        let provisioning_thread =
            ThreadKey::parse(format!("test:drain-provisioning-{}", uuid::Uuid::new_v4())).unwrap();
        let _execution_id = orphaned_execution(&store, &provisioning_thread, None, true).await;

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        for sandbox_id in ["sbx-idle", "sbx-warm", "sbx-provisioning"] {
            backend.set_observed_status(sandbox_id, SandboxStatus::Running);
        }
        let runtime = runtime_with(&store, backend.clone());

        let report = runtime.drain(false).await.expect("drain");
        assert_eq!(report.stopped.len(), 2);
        assert!(report.stopped.contains(&"sbx-idle".to_owned()));
        assert!(report.stopped.contains(&"sbx-warm".to_owned()));
        assert_eq!(report.busy, vec!["sbx-provisioning".to_owned()]);
        assert_eq!(backend.stopped().len(), 2);
        assert!(!backend.stopped().contains(&"sbx-provisioning".to_owned()));
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stdout_eof_waits_for_created_sandbox_to_become_running() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:eof-created-{}", uuid::Uuid::new_v4())).unwrap();
        let execution_id = orphaned_execution(&store, &thread_key, Some("sbx-created"), true).await;

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let (first_io, first_stdout, _first_stdin) = mock_io();
        let (second_io, mut second_stdout, _second_stdin) = mock_io();
        backend.push_io(first_io).await;

        let runtime = runtime_with(&store, backend.clone());
        claim_test_stdout_owner(&runtime, &execution_id).await;
        runtime
            .ensure_session_pipe(&thread_key, "sbx-created")
            .await
            .expect("open initial pipe");
        drop(first_stdout);

        // Reproduce the observed sequence: two failed live reattachments, then
        // a Created observation while the same pod instance is temporarily unready.
        wait_for_opens(&backend, 3).await;
        backend.set_status(SandboxStatus::Created);
        backend.created_observed.notified().await;
        backend.push_io(second_io).await;
        backend.set_status(SandboxStatus::Running);
        wait_for_event(&store, &thread_key, "session.stdout_pump_reattached").await;
        second_stdout
            .write_all(&completed_output_bytes("Completed after pod transition."))
            .await
            .unwrap();

        wait_for_event(&store, &thread_key, "session.execution_completed").await;
        let all = events(&store, &thread_key).await;
        assert!(
            !all.iter()
                .any(|event| event.event_type == "session.execution_failed"),
            "a transitional Created status should not fail the execution"
        );
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stdout_eof_fails_created_sandbox_with_terminal_reason() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:eof-created-dead-{}", uuid::Uuid::new_v4())).unwrap();
        let execution_id =
            orphaned_execution(&store, &thread_key, Some("sbx-created-dead"), true).await;

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let (io, stdout, _stdin) = mock_io();
        backend.push_io(io).await;
        let runtime = runtime_with(&store, backend.clone());
        claim_test_stdout_owner(&runtime, &execution_id).await;
        runtime
            .ensure_session_pipe(&thread_key, "sbx-created-dead")
            .await
            .expect("open initial pipe");

        backend.set_reason(Some("OOMKilled"));
        backend.set_status(SandboxStatus::Created);
        drop(stdout);

        wait_for_event(&store, &thread_key, "session.execution_failed").await;
        let all = events(&store, &thread_key).await;
        let failed = all
            .iter()
            .find(|event| event.event_type == "session.execution_failed")
            .expect("failed event");
        assert!(
            failed.payload["error"]
                .as_str()
                .is_some_and(|error| error.contains("OOMKilled")),
            "terminal backend reason should fail immediately and remain visible"
        );
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stdout_eof_does_not_reattach_to_replaced_sandbox_instance() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:eof-replaced-{}", uuid::Uuid::new_v4())).unwrap();
        let execution_id =
            orphaned_execution(&store, &thread_key, Some("sbx-replaced"), true).await;

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let (io, stdout, _stdin) = mock_io();
        backend.push_io(io).await;
        let runtime = runtime_with(&store, backend.clone());
        claim_test_stdout_owner(&runtime, &execution_id).await;
        runtime
            .ensure_session_pipe(&thread_key, "sbx-replaced")
            .await
            .expect("open initial pipe");

        backend.set_status(SandboxStatus::Created);
        drop(stdout);
        backend.created_observed.notified().await;
        backend.set_instance_id("replacement-instance");
        backend.set_status(SandboxStatus::Running);

        wait_for_event(&store, &thread_key, "session.execution_failed").await;
        let all = events(&store, &thread_key).await;
        let failed = all
            .iter()
            .find(|event| event.event_type == "session.execution_failed")
            .expect("failed event");
        assert!(
            failed.payload["error"]
                .as_str()
                .is_some_and(|error| error.contains("sandbox instance changed")),
            "replacement should fail rather than inherit the active execution"
        );
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stdout_eof_leaves_an_execution_still_being_dispatched_alone() {
        stdout_eof_leaves_an_undelivered_execution_alone(true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stdout_eof_leaves_a_queued_execution_alone() {
        stdout_eof_leaves_an_undelivered_execution_alone(false).await;
    }

    /// The next turn has not reached a sandbox (it is queued, or claimed and
    /// still dispatching) when the earlier turn's sandbox is replaced and its
    /// stdout closes. The dead stream must not fail that turn.
    async fn stdout_eof_leaves_an_undelivered_execution_alone(claimed: bool) {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:eof-undelivered-{}", uuid::Uuid::new_v4())).unwrap();
        let execution_id =
            orphaned_execution(&store, &thread_key, Some("sbx-undelivered"), claimed).await;

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let (io, stdout, _stdin) = mock_io();
        backend.push_io(io).await;
        let runtime = runtime_with(&store, backend.clone());
        let dispatching = claimed
            .then(|| DispatchingExecution::new(&runtime.dispatching_executions, &execution_id));
        // The dispatch holds stdout ownership by the time the pump would fail
        // the execution, even when the pump found it still queued.
        claim_test_stdout_owner(&runtime, &execution_id).await;
        runtime
            .ensure_session_pipe(&thread_key, "sbx-undelivered")
            .await
            .expect("open the earlier turn's pipe");
        backend.set_instance_id("replacement-instance");
        drop(stdout);

        wait_for_event(&store, &thread_key, "session.stdout_eof").await;
        let deadline = Instant::now() + Duration::from_secs(5);
        while runtime.sandbox_pipes.contains_key("sbx-undelivered") {
            assert!(Instant::now() < deadline, "the dead pipe should be dropped");
            sleep(Duration::from_millis(25)).await;
        }
        drop(dispatching);
        let execution = store
            .latest_execution_for_thread(&thread_key)
            .await
            .expect("load execution")
            .expect("execution exists");
        assert_ne!(execution.status, ExecutionStatus::Failed);
        assert!(
            !events(&store, &thread_key)
                .await
                .iter()
                .any(|event| event.event_type == "session.execution_failed"),
            "the dead stream must not fail an execution it never carried"
        );
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stdout_resumes_after_ownership_handoff() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:stdout-handoff-{}", uuid::Uuid::new_v4())).unwrap();
        let execution_id =
            orphaned_execution(&store, &thread_key, Some("sbx-stdout-handoff"), true).await;
        assert!(
            store
                .claim_stdout_owner(
                    &execution_id,
                    "previous-control-plane",
                    Duration::from_secs(60),
                )
                .await
                .expect("claim previous owner")
        );

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let (io, mut stdout, _stdin) = mock_io();
        backend.push_io(io).await;
        let runtime = runtime_with(&store, backend);
        runtime
            .ensure_session_pipe(&thread_key, "sbx-stdout-handoff")
            .await
            .expect("open stdout pump");

        // A row received during the lease handoff is fenced, but must not
        // permanently disable this pump for the execution.
        stdout
            .write_all(b"{\"type\":\"thread.started\",\"thread_id\":\"handoff-thread\"}\n")
            .await
            .unwrap();
        sleep(Duration::from_millis(100)).await;
        store
            .release_stdout_owner(&execution_id, "previous-control-plane")
            .await
            .expect("release previous owner");
        assert!(
            store
                .claim_stdout_owner(
                    &execution_id,
                    &runtime.stdout_owner_id,
                    Duration::from_secs(60),
                )
                .await
                .expect("claim current owner")
        );

        stdout
            .write_all(&completed_output_bytes(
                "Completed after ownership handoff.",
            ))
            .await
            .unwrap();
        wait_for_event(&store, &thread_key, "session.execution_completed").await;
        let all = events(&store, &thread_key).await;
        let completed = all
            .iter()
            .find(|event| event.event_type == "session.execution_completed")
            .expect("completed event");
        assert_eq!(
            completed.payload["result_text"].as_str(),
            Some("Completed after ownership handoff.")
        );
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stdout_eof_fails_when_sandbox_no_longer_accepts_io() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:eof-gone-{}", uuid::Uuid::new_v4())).unwrap();
        let execution_id = orphaned_execution(&store, &thread_key, Some("sbx-gone"), true).await;

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let (io, stdout, _stdin) = mock_io();
        backend.push_io(io).await;

        let runtime = runtime_with(&store, backend.clone());
        claim_test_stdout_owner(&runtime, &execution_id).await;
        runtime
            .ensure_session_pipe(&thread_key, "sbx-gone")
            .await
            .expect("open initial pipe");
        backend.set_status(SandboxStatus::Gone);
        drop(stdout);

        wait_for_event(&store, &thread_key, "session.execution_failed").await;
        let all = events(&store, &thread_key).await;
        let failed = all
            .iter()
            .find(|event| event.event_type == "session.execution_failed")
            .expect("failed event");
        let error = failed.payload["error"].as_str().unwrap_or_default();
        assert!(
            error.contains("sandbox stdout closed before terminal output"),
            "unexpected error: {error}"
        );
        assert!(
            error.contains("sandbox no longer accepts io"),
            "expected sandbox status detail: {error}"
        );
        assert!(
            !all.iter()
                .any(|event| event.event_type == "session.stdout_pump_reattached"),
            "gone sandbox should not reattach"
        );
        assert_eq!(backend.opens(), 1);
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn adopts_finished_turn_from_recorded_sandbox_output() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:adopt-logs-{}", uuid::Uuid::new_v4())).unwrap();
        orphaned_execution(&store, &thread_key, Some("sbx-mock"), true).await;

        let backend = Arc::new(MockBackend::new(
            SandboxStatus::Running,
            vec![
                json!({"type": "item.completed", "item": {"id": "msg-1", "type": "agentMessage", "text": "Done: pushed commit abc123.", "phase": "final_answer"}}).to_string(),
                json!({"type": "turn.completed", "turn": {"id": "turn-1", "status": "completed"}}).to_string(),
            ],
        ));
        let runtime = runtime_with(&store, backend.clone());
        runtime.adopt_orphaned_executions().await;

        wait_for_event(&store, &thread_key, "session.execution_completed").await;
        let all = events(&store, &thread_key).await;
        assert!(
            all.iter()
                .any(|event| event.event_type == "session.execution_adopted"),
            "expected an adoption event"
        );
        let completed = all
            .iter()
            .find(|event| event.event_type == "session.execution_completed")
            .expect("completed event");
        assert_eq!(
            completed.payload["result_text"].as_str(),
            Some("Done: pushed commit abc123.")
        );
        // The terminal came from recorded output; no live attach was needed.
        assert_eq!(backend.opens(), 0);
        let session = store.get_session(&thread_key).await.unwrap();
        assert_ne!(session.status.as_ref(), "failed");
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn adopts_live_when_recorded_output_has_no_terminal() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:adopt-live-{}", uuid::Uuid::new_v4())).unwrap();
        orphaned_execution(&store, &thread_key, Some("sbx-mock"), true).await;

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let (io, mut stdout, _stdin) = mock_io();
        backend.push_io(io).await;

        let runtime = runtime_with(&store, backend.clone());
        runtime.adopt_orphaned_executions().await;
        assert_eq!(backend.opens(), 1);

        stdout
            .write_all(
                b"{\"type\":\"turn.completed\",\"turn\":{\"id\":\"turn-1\",\"status\":\"completed\"}}\n",
            )
            .await
            .unwrap();
        wait_for_event(&store, &thread_key, "session.execution_completed").await;
        let all = events(&store, &thread_key).await;
        assert!(
            all.iter().any(|event| {
                event.event_type == "session.execution_adopted"
                    && event.payload["mode"] == json!("live_attach")
            }),
            "expected a live adoption event"
        );
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fails_orphans_whose_sandbox_is_gone() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:adopt-gone-{}", uuid::Uuid::new_v4())).unwrap();
        orphaned_execution(&store, &thread_key, Some("sbx-mock"), true).await;

        let backend = Arc::new(MockBackend::new(SandboxStatus::Gone, Vec::new()));
        let runtime = runtime_with(&store, backend.clone());
        runtime.adopt_orphaned_executions().await;

        wait_for_event(&store, &thread_key, "session.execution_failed").await;
        let all = events(&store, &thread_key).await;
        let failed = all
            .iter()
            .find(|event| event.event_type == "session.execution_failed")
            .expect("failed event");
        let error = failed.payload["error"].as_str().unwrap_or_default();
        assert!(
            error.contains("execution orphaned by control plane restart"),
            "unexpected error: {error}"
        );
        assert!(
            error.contains("sandbox no longer accepts io"),
            "expected status detail: {error}"
        );
        assert_eq!(backend.opens(), 0);
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dispatches_queued_orphans_from_durable_input() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:adopt-queued-{}", uuid::Uuid::new_v4())).unwrap();
        let execution_id = orphaned_execution(&store, &thread_key, None, false).await;

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let create_gate = backend.hold_create();
        let (io, mut stdout, _stdin) = mock_io();
        backend.push_io(io).await;
        let runtime = runtime_with(&store, backend.clone());
        timeout(Duration::from_secs(1), runtime.adopt_orphaned_executions())
            .await
            .expect("adoption scan must not wait for sandbox creation");

        let all = events(&store, &thread_key).await;
        assert!(
            all.iter().any(|event| {
                event.event_type == "session.execution_adopted"
                    && event.payload["mode"] == json!("queued_request")
            }),
            "expected queued request adoption event"
        );
        timeout(Duration::from_secs(1), backend.create_started.notified())
            .await
            .expect("background recovery should start sandbox creation");
        assert_eq!(backend.opens(), 0);

        create_gate.notify_one();
        stdout
            .write_all(&completed_output_bytes("Recovered queued request."))
            .await
            .unwrap();
        wait_for_event(&store, &thread_key, "session.execution_completed").await;
        let latest = store
            .latest_execution_for_thread(&thread_key)
            .await
            .expect("load latest execution")
            .expect("execution exists");
        assert_eq!(latest.execution_id, execution_id);
        assert_eq!(latest.status, ExecutionStatus::Completed);
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn periodic_scan_graces_young_legacy_queued_execution_without_request() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:adopt-legacy-{}", uuid::Uuid::new_v4())).unwrap();
        store
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                None,
                json!({}),
                Default::default(),
            )
            .await
            .expect("create session");
        let execution_id = store
            .create_execution(&thread_key, None, json!({}))
            .await
            .expect("create legacy execution")
            .execution
            .execution_id;

        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let runtime = runtime_with(&store, backend);
        runtime
            .run_orphan_adoption_scan(
                &mut OrphanAdoptionState::default(),
                Some(PRE_SANDBOX_ORPHAN_GRACE),
            )
            .await;

        let active = store
            .active_execution_for_thread(&thread_key)
            .await
            .expect("load active execution")
            .expect("legacy execution remains active");
        assert_eq!(active.execution_id, execution_id);
        assert_eq!(active.status, ExecutionStatus::Queued);
        assert!(
            events(&store, &thread_key)
                .await
                .iter()
                .all(|event| event.event_type != "session.execution_failed"),
            "young legacy execution must remain claimable by the old process"
        );

        let claim = store
            .mark_execution_running(&execution_id)
            .await
            .expect("old process claims execution after grace");
        assert!(claim.claimed);
        store
            .fail_execution(&execution_id, "test cleanup")
            .await
            .expect("terminalize legacy execution");
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn periodic_scan_graces_young_running_executions() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let runtime = runtime_with(&store, backend);
        let mut state = OrphanAdoptionState::default();
        let running_thread =
            ThreadKey::parse(format!("test:adopt-young-running-{}", uuid::Uuid::new_v4())).unwrap();
        let running_execution = orphaned_execution(&store, &running_thread, None, true).await;
        runtime
            .run_orphan_adoption_scan(&mut state, Some(PRE_SANDBOX_ORPHAN_GRACE))
            .await;
        assert!(
            events(&store, &running_thread)
                .await
                .iter()
                .all(|event| event.event_type != "session.execution_failed"),
            "young running execution must survive sandbox assignment"
        );

        backdate_execution(&store, &running_execution, 300.0).await;
        runtime
            .run_orphan_adoption_scan(&mut state, Some(PRE_SANDBOX_ORPHAN_GRACE))
            .await;
        wait_for_event(&store, &running_thread, "session.execution_failed").await;
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn adopts_deferred_execution_after_lease_expires() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:adopt-deferred-{}", uuid::Uuid::new_v4())).unwrap();
        let execution_id = orphaned_execution(&store, &thread_key, Some("sbx-mock"), true).await;
        store
            .claim_stdout_owner(
                &execution_id,
                "other-control-plane",
                Duration::from_secs(60),
            )
            .await
            .expect("claim lease for other owner");

        let backend = Arc::new(MockBackend::new(
            SandboxStatus::Running,
            vec![
                json!({"type": "item.completed", "item": {"id": "msg-1", "type": "agentMessage", "text": "Done: recovered after handoff.", "phase": "final_answer"}}).to_string(),
                json!({"type": "turn.completed", "turn": {"id": "turn-1", "status": "completed"}}).to_string(),
            ],
        ));
        let runtime = runtime_with(&store, backend.clone());

        // While another control plane holds the stdout-owner lease the scan
        // must defer instead of stealing the execution.
        runtime.adopt_orphaned_executions().await;
        wait_for_event(&store, &thread_key, "session.execution_adoption_deferred").await;
        let all = events(&store, &thread_key).await;
        assert!(
            all.iter()
                .all(|event| event.event_type != "session.execution_completed"),
            "deferred execution must not be terminalized"
        );

        // Once the lease expires (owner died without releasing), a later
        // scan adopts the execution and recovers the recorded terminal. The
        // expiry is forced in the database rather than slept through so slow
        // test databases cannot turn the first scan into the adopting one.
        expire_stdout_lease(&store, &execution_id).await;
        runtime.adopt_orphaned_executions().await;
        wait_for_event(&store, &thread_key, "session.execution_adopted").await;
        wait_for_event(&store, &thread_key, "session.execution_completed").await;
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn periodic_scan_ignores_executions_owned_by_this_process() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:adopt-own-{}", uuid::Uuid::new_v4())).unwrap();
        let execution_id = orphaned_execution(&store, &thread_key, Some("sbx-mock"), true).await;
        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let runtime = runtime_with(&store, backend.clone());
        assert!(
            store
                .claim_stdout_owner(
                    &execution_id,
                    &runtime.stdout_owner_id,
                    Duration::from_secs(60)
                )
                .await
                .expect("claim as this control plane")
        );

        // A healthy execution owned by the scanning process must be skipped
        // silently: no deferral event, no sandbox status probe.
        let mut state = OrphanAdoptionState::default();
        runtime
            .run_orphan_adoption_scan(&mut state, Some(PRE_SANDBOX_ORPHAN_GRACE))
            .await;
        runtime
            .run_orphan_adoption_scan(&mut state, Some(PRE_SANDBOX_ORPHAN_GRACE))
            .await;

        let all = events(&store, &thread_key).await;
        assert!(
            all.iter().all(|event| {
                event.event_type != "session.execution_adoption_deferred"
                    && event.event_type != "session.execution_adopted"
                    && event.event_type != "session.execution_failed"
            }),
            "self-owned execution must not be touched by the scan"
        );
        store
            .fail_execution_if_active(&execution_id, "test cleanup")
            .await
            .expect("terminalize execution");
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spawned_adoption_loop_recovers_orphans() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:adopt-loop-{}", uuid::Uuid::new_v4())).unwrap();
        orphaned_execution(&store, &thread_key, Some("sbx-mock"), true).await;

        let backend = Arc::new(MockBackend::new(
            SandboxStatus::Running,
            vec![
                json!({"type": "item.completed", "item": {"id": "msg-1", "type": "agentMessage", "text": "Done: recovered by the loop.", "phase": "final_answer"}}).to_string(),
                json!({"type": "turn.completed", "turn": {"id": "turn-1", "status": "completed"}}).to_string(),
            ],
        ));
        let runtime = runtime_with(&store, backend.clone());
        runtime.spawn_orphan_adoption(Duration::from_millis(50));

        wait_for_event(&store, &thread_key, "session.execution_adopted").await;
        wait_for_event(&store, &thread_key, "session.execution_completed").await;
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn periodic_scans_record_deferral_once() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:adopt-dedup-{}", uuid::Uuid::new_v4())).unwrap();
        let execution_id = orphaned_execution(&store, &thread_key, Some("sbx-mock"), true).await;
        store
            .claim_stdout_owner(
                &execution_id,
                "other-control-plane",
                Duration::from_secs(60),
            )
            .await
            .expect("claim lease for other owner");

        let backend = Arc::new(MockBackend::new(
            SandboxStatus::Running,
            vec![
                json!({"type": "item.completed", "item": {"id": "msg-1", "type": "agentMessage", "text": "Done: recovered after release.", "phase": "final_answer"}}).to_string(),
                json!({"type": "turn.completed", "turn": {"id": "turn-1", "status": "completed"}}).to_string(),
            ],
        ));
        let runtime = runtime_with(&store, backend.clone());

        // Repeated periodic scans over the same held lease must record the
        // deferral event only once.
        let mut state = OrphanAdoptionState::default();
        runtime
            .run_orphan_adoption_scan(&mut state, Some(PRE_SANDBOX_ORPHAN_GRACE))
            .await;
        runtime
            .run_orphan_adoption_scan(&mut state, Some(PRE_SANDBOX_ORPHAN_GRACE))
            .await;
        let all = events(&store, &thread_key).await;
        let deferrals = all
            .iter()
            .filter(|event| event.event_type == "session.execution_adoption_deferred")
            .count();
        assert_eq!(deferrals, 1, "deferral event must be recorded once");

        // Releasing the lease (a clean shutdown handoff) lets the next scan
        // adopt immediately; this also terminalizes the execution before the
        // test releases TEST_LOCK.
        store
            .release_stdout_owner(&execution_id, "other-control-plane")
            .await
            .expect("release lease");
        runtime
            .run_orphan_adoption_scan(&mut state, Some(PRE_SANDBOX_ORPHAN_GRACE))
            .await;
        wait_for_event(&store, &thread_key, "session.execution_completed").await;
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_handoff_releases_owned_leases() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:handoff-{}", uuid::Uuid::new_v4())).unwrap();
        let execution_id = orphaned_execution(&store, &thread_key, Some("sbx-mock"), true).await;
        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let runtime = runtime_with(&store, backend);
        assert!(
            store
                .claim_stdout_owner(
                    &execution_id,
                    &runtime.stdout_owner_id,
                    Duration::from_secs(60)
                )
                .await
                .expect("claim as this control plane")
        );

        runtime.handoff_owned_executions(Duration::ZERO).await;

        wait_for_event(&store, &thread_key, "session.stdout_owner_released").await;
        // The lease is immediately claimable by a peer control plane; without
        // the handoff it would only expire after the lease TTL.
        assert!(
            store
                .claim_stdout_owner(&execution_id, "peer-control-plane", Duration::from_secs(5))
                .await
                .expect("peer claims released lease")
        );
        store
            .fail_execution_if_active(&execution_id, "test cleanup")
            .await
            .expect("terminalize execution");
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_handoff_waits_for_executions_to_finish() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:handoff-wait-{}", uuid::Uuid::new_v4())).unwrap();
        let execution_id = orphaned_execution(&store, &thread_key, Some("sbx-mock"), true).await;
        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let runtime = runtime_with(&store, backend);
        assert!(
            store
                .claim_stdout_owner(
                    &execution_id,
                    &runtime.stdout_owner_id,
                    Duration::from_secs(60)
                )
                .await
                .expect("claim as this control plane")
        );

        // The execution finishes while the drain is waiting; no lease should
        // be released and no handoff event recorded.
        let completer_store = store.clone();
        let completer_id = execution_id.clone();
        let completer = tokio::spawn(async move {
            sleep(Duration::from_millis(300)).await;
            completer_store
                .complete_execution_if_active(&completer_id)
                .await
                .expect("complete execution")
        });
        runtime
            .handoff_owned_executions(Duration::from_secs(5))
            .await;
        let completed = completer.await.expect("completer task");
        assert!(
            completed.is_some(),
            "the completer, not the handoff, must terminalize the execution"
        );

        let all = events(&store, &thread_key).await;
        assert!(
            all.iter()
                .all(|event| event.event_type != "session.stdout_owner_released"),
            "finished execution must not be handed off"
        );
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_fences_new_stdout_claims() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let runtime = runtime_with(&store, backend);

        // Nothing owned: the handoff returns immediately but still flips
        // the shutdown fence.
        runtime.handoff_owned_executions(Duration::ZERO).await;

        let thread_key =
            ThreadKey::parse(format!("test:handoff-fence-{}", uuid::Uuid::new_v4())).unwrap();
        let execution_id = orphaned_execution(&store, &thread_key, Some("sbx-mock"), true).await;
        let error = runtime
            .claim_stdout_owner(&execution_id)
            .await
            .expect_err("claims after shutdown must be rejected");
        assert!(
            matches!(error, SessionRuntimeError::ShuttingDown),
            "unexpected error: {error}"
        );
        runtime
            .handle_stdout_claim_failure(&thread_key, &execution_id, &error)
            .await;
        let execution = store
            .latest_execution_for_thread(&thread_key)
            .await
            .expect("load execution")
            .expect("execution exists");
        assert_eq!(execution.execution_id, execution_id);
        assert_eq!(execution.status, ExecutionStatus::Queued);
        assert!(execution.started_at.is_none());
        store
            .fail_execution_if_active(&execution_id, "test cleanup")
            .await
            .expect("terminalize execution");
        reset_test_store(&store).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dispatch_error_before_a_sandbox_fails_the_execution_at_once() {
        let Some(store) = test_store().await else {
            return;
        };
        let _serial = TEST_LOCK.lock().await;
        let thread_key =
            ThreadKey::parse(format!("test:dispatch-error-{}", uuid::Uuid::new_v4())).unwrap();
        let backend = Arc::new(MockBackend::new(SandboxStatus::Running, Vec::new()));
        let runtime = SessionRuntime::new(
            store.clone(),
            SandboxRuntime::backend(backend.clone(), SandboxSpec::new("mock")),
            UnreachablePolicyRegistrar,
        );
        store
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                None,
                json!({}),
                Default::default(),
            )
            .await
            .expect("create session");
        store
            .set_iron_control_principal(&thread_key, Some("prn_unreachable"))
            .await
            .expect("set principal");

        // The driver claims the execution and then cannot resolve the
        // principal's sandbox policy. The turn must fail with that error now,
        // not stay running until the orphan scan fails it as a restart orphan.
        let execution = runtime
            .enqueue_session_execution(
                &thread_key,
                ExecuteSessionInput {
                    idempotency_key: None,
                    metadata: None,
                    input_lines: vec![
                        r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}"#
                            .to_owned(),
                    ],
                    idle_timeout_ms: None,
                    max_duration_ms: None,
                },
            )
            .await
            .expect("enqueue execution");
        wait_for_event(&store, &thread_key, "session.execution_failed").await;
        let failed = store
            .latest_execution_for_thread(&thread_key)
            .await
            .expect("load execution")
            .expect("execution exists");
        assert_eq!(failed.execution_id, execution.execution_id);
        assert_eq!(failed.status, ExecutionStatus::Failed);
        let error = failed.error.expect("failure recorded");
        assert!(
            error.contains("pool timed out"),
            "unexpected error: {error}"
        );
        assert_eq!(
            backend.opens(),
            0,
            "no sandbox is opened for a failed dispatch"
        );
        reset_test_store(&store).await;
    }
}
