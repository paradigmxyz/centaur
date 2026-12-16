//! The nanocode side of the brain. Each Centaur thread is a nanocode session
//! driven by a durable `TurnInbox` over its own session log; the log holds
//! every turn's lifecycle and events. nanocode brings its own executor, so all
//! of this runs on one dedicated thread and the HTTP server talks to it through
//! executor-agnostic channels.

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use nanocode::{
    ClaudeClient, ClaudeHarness, CodexHarness, ModelSelection, Nanocode, OpenAi, ServiceTier,
    Thinking, Tools,
    antigravity::{self, AntigravityHarness, GoogleBuilder},
    backend::Prompt,
    claude::{ClaudeEnvironment, ClaudeTools},
    durability::{
        FactLog, FactLogs, InitialSettings, KnownSummary, Migrated, OwnedState, OwnerId,
        OwnerToken, SessionRecord, SessionStore, Sql, SqlDialect, SqlStatement, StateStore,
        StateSummary, StoreError, StoreFuture, StoreRecord, StoredState,
    },
    gates::{
        AntigravityExtract, ClaudeExtract, CodexExtract, Extract, GateConfig, GateFacts,
        GateStateStore, Policy as GatePolicy, SharedGates, Tools as GateTools, Window,
        log::{
            AtRisk, Codec, Dictionary, LEVEL_MIN, Level, MemoryGates, Session as GateSession,
            SqlGates, ThinkingRetention,
        },
    },
    session_host::{
        Driven, InboxHost, LogEntry, LoggedEvent, MovedQueued, SessionLog, Submission, Submitted,
        TurnInbox, TurnState,
    },
    tools::ToolExposure,
    turnlog::{EffectClass, EffectGate, Effects},
};
use nanocode_store_sql::{PgOptions, PgPool, PgSql};
use nanocode_store_sqlite::{Sqlite, Synchronous};
use opentelemetry_sdk::trace::SdkTracer;
use serde_json::{Map, Value, json, value::to_raw_value};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{info, warn};

use crate::{
    activity_summary::ActivityInput,
    blocks::{self, Input},
    codemode::{self, CodeMode},
    hands, otel, prompt,
};

const PG_CONNECTIONS: usize = 8;
/// How long the inbox batches events before writing them to the log.
const LOG_WINDOW: Duration = Duration::from_millis(20);
/// How long an idle driver waits before checking for more work.
const DRIVE_POLL: Duration = Duration::from_millis(50);
pub const PAGE_LIMIT: usize = 500;
/// How many times a turn interrupted by a crash is resumed before it fails,
/// so a turn that crashes the brain cannot crash-loop it.
const TURN_RESTARTS: u64 = 3;
const AS_OF_KEY: &str = "centaur.as_of";

type Error = Box<dyn std::error::Error + Send + Sync>;
type HostFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Clone)]
pub struct Config {
    pub database_url: Option<String>,
    pub default_model: String,
    pub thinking: String,
    pub openai_base_url: Option<String>,
    pub anthropic_base_url: Option<String>,
    pub gemini_base_url: Option<String>,
    /// The Code Mode tools every thread gets.
    pub code_mode: Arc<CodeMode>,
    /// Registers the hand tools on every thread when set.
    pub hands: Option<Arc<hands::Hands>>,
    /// When set, forwards committed turn events to the activity summary worker.
    pub activity_events: Option<mpsc::Sender<ActivityInput>>,
    /// When set, exports OpenTelemetry spans for turns, model calls, and tools.
    pub tracer: Option<SdkTracer>,
    /// Whether to include user prompt and assistant answer text on turn spans.
    pub capture_transcripts: bool,
    /// Whether to include bounded tool call arguments on tool spans.
    pub capture_tool_traces: bool,
}

/// A Centaur thread and the nanocode session that holds it.
#[derive(Clone, Debug)]
pub struct ThreadRef {
    pub key: String,
    pub session_id: String,
    /// The custom system prompt pinned by the thread's first turn, empty for
    /// none. `None` until then: such a thread has never had a turn.
    pub system_prompt: Option<String>,
}

#[allow(clippy::large_enum_variant)]
pub enum Command {
    Submit {
        thread: ThreadRef,
        request_id: String,
        input_line: Value,
        steer: bool,
        /// The turn's verified Code Mode token, kept in its own metadata.
        tool_token: Option<codemode::TurnToken>,
        /// Optional verified Code Mode token for a named bot's own principal
        /// on 1:1 Slack DMs, kept next to `tool_token`.
        bot_tool_token: Option<codemode::TurnToken>,
        /// The turn's verified hands token, kept next to the Code Mode token.
        /// It carries the immutable identity a hand is bound to.
        hands_token: Option<codemode::HandsToken>,
        /// Optional caller-supplied execution metadata for telemetry attribution.
        metadata: Option<Value>,
        /// Optional W3C `traceparent` header from the caller.
        traceparent: Option<String>,
        reply: oneshot::Sender<Result<SubmitOutcome, SubmitError>>,
    },
    Interrupt {
        thread: ThreadRef,
        reply: oneshot::Sender<Result<Option<String>, String>>,
    },
    Page {
        thread: ThreadRef,
        after: u64,
        reply: oneshot::Sender<Result<Page, String>>,
    },
    Status {
        thread: ThreadRef,
        reply: oneshot::Sender<Result<ThreadStatus, String>>,
    },
    /// Durably append a host-generated event (activity summary or progress
    /// update) to an open thread if `request_id` is still running.
    AppendEvent {
        session_id: String,
        request_id: String,
        event_type: &'static str,
        payload: Value,
        reply: oneshot::Sender<Result<bool, String>>,
    },
}

/// The turns a thread has not finished, from its durable log.
#[derive(Debug)]
pub struct ThreadStatus {
    pub running: Option<String>,
    pub queued: Vec<String>,
}

#[derive(Debug)]
pub struct SubmitOutcome {
    pub status: &'static str,
    pub created: bool,
    pub steered: bool,
    pub model: String,
    pub reasoning: String,
}

#[derive(Debug)]
pub enum SubmitError {
    BadRequest(String),
    Conflict(String),
    Internal(String),
}

pub struct Page {
    pub session_id: String,
    pub events: Vec<LoggedEvent>,
    pub next_cursor: u64,
    pub has_more: bool,
    /// Changes whenever the session log gains events.
    pub wake: watch::Receiver<u64>,
}

pub fn spawn(
    config: Config,
    commands: mpsc::UnboundedReceiver<Command>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("nanocode".into())
        .spawn(move || {
            let outcome = nanocode_executor::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(Error::from)
                .and_then(|runtime| runtime.block_on(run(config, commands)));
            if let Err(error) = outcome {
                tracing::error!(%error, "nanocode worker stopped");
                std::process::exit(1);
            }
        })
}

async fn run(config: Config, mut commands: mpsc::UnboundedReceiver<Command>) -> Result<(), Error> {
    let effects = if config.hands.is_some() {
        hands::effects()
    } else {
        codemode::effects()
    };
    let storage = open_storage(config.database_url.as_deref(), effects).await?;
    let brain = Arc::new(Brain {
        storage,
        default_model: parse_model(&config.default_model)?,
        thinking: config.thinking.parse()?,
        openai_base_url: config.openai_base_url,
        anthropic_base_url: config.anthropic_base_url,
        gemini_base_url: config.gemini_base_url,
        code_mode: config.code_mode,
        hands: config.hands,
        activity_events: config.activity_events,
        tracer: config.tracer,
        capture_transcripts: config.capture_transcripts,
        capture_tool_traces: config.capture_tool_traces,
        threads: Default::default(),
        opening: Default::default(),
        opened: watch::channel(0).0,
    });
    info!(model = %brain.default_model, thinking = ?brain.thinking, "brain ready");
    while let Some(command) = commands.recv().await {
        let brain = Arc::clone(&brain);
        nanocode_executor::spawn(async move { brain.handle(command).await });
    }
    Ok(())
}

struct Storage {
    sql: Arc<dyn Sql>,
    session_log_migrated: Migrated,
    gates: SharedGates,
    effects: Effects,
    has_legacy_log: bool,
    /// Keeps the ephemeral SQLite directory alive when `BRAIN_DATABASE_URL` is unset.
    _tempdir: Option<tempfile::TempDir>,
}

async fn open_storage(database_url: Option<&str>, effects: Effects) -> Result<Storage, Error> {
    let (sql, session_log_migrated, gates, has_legacy_log, tempdir): (
        Arc<dyn Sql>,
        Migrated,
        SharedGates,
        bool,
        Option<tempfile::TempDir>,
    ) = match database_url {
        Some(url) => {
            let pool = PgPool::new(PgOptions::parse(url)?, PG_CONNECTIONS);
            let pg = Arc::new(PgSql::reading(pool.clone(), pool));
            let gates: SharedGates = Arc::new(SqlGates::log(Arc::clone(&pg)).await?);
            let migrated = SessionLog::migrate(&*pg).await?;
            let has_legacy_log = has_legacy_nanocode_log(&*pg).await?;
            (pg, migrated, gates, has_legacy_log, None)
        }
        None => {
            warn!("BRAIN_DATABASE_URL is unset; sessions do not survive a restart");
            let tempdir = tempfile::tempdir()?;
            let sqlite = Arc::new(Sqlite::open(
                &tempdir.path().join("session_log.sqlite"),
                Synchronous::Normal,
            )?);
            let migrated = SessionLog::migrate(&*sqlite).await?;
            let gates: SharedGates = Arc::new(MemoryGates::new());
            (sqlite, migrated, gates, false, Some(tempdir))
        }
    };
    migrate_brain_tables(sql.as_ref()).await?;
    Ok(Storage {
        sql,
        session_log_migrated,
        gates,
        effects,
        has_legacy_log,
        _tempdir: tempdir,
    })
}

struct Brain {
    storage: Storage,
    default_model: ModelSelection,
    thinking: Thinking,
    openai_base_url: Option<String>,
    anthropic_base_url: Option<String>,
    gemini_base_url: Option<String>,
    code_mode: Arc<CodeMode>,
    hands: Option<Arc<hands::Hands>>,
    activity_events: Option<mpsc::Sender<ActivityInput>>,
    tracer: Option<SdkTracer>,
    capture_transcripts: bool,
    capture_tool_traces: bool,
    threads: Mutex<HashMap<String, Arc<Thread>>>,
    /// Serializes opening, so a thread is opened once.
    opening: tokio::sync::Mutex<()>,
    /// Bumped whenever a thread opens, so an event stream waiting for a
    /// thread's first turn looks again at once.
    opened: watch::Sender<u64>,
}

/// How [`Brain::thread`] may open a thread that is not open yet.
enum Open {
    /// Only a thread whose nanocode session exists: reads never create one.
    Existing,
    /// Create the session if it is new, with this model and thinking level.
    /// Only a submitted turn creates a session, so it starts with the turn's
    /// model and thinking level.
    Create {
        model: Option<ModelSelection>,
        thinking: Option<Thinking>,
        as_of: Option<String>,
    },
}

/// One Centaur thread: a nanocode session and its durable inbox.
struct Thread {
    session_id: String,
    model: ModelSelection,
    thinking: Thinking,
    as_of: Option<String>,
    inbox: TurnInbox<SessionLog<dyn Sql>>,
    wake: watch::Sender<u64>,
    driving: AtomicBool,
    capture_transcripts: bool,
    /// Kept alive for the inbox's lifetime.
    _runtime: Nanocode,
}

impl Brain {
    async fn handle(self: Arc<Self>, command: Command) {
        match command {
            Command::Submit {
                thread,
                request_id,
                input_line,
                steer,
                tool_token,
                bot_tool_token,
                hands_token,
                metadata,
                traceparent,
                reply,
            } => {
                let outcome = self
                    .submit(
                        &thread,
                        &request_id,
                        &input_line,
                        steer,
                        tool_token,
                        bot_tool_token,
                        hands_token,
                        metadata.as_ref(),
                        traceparent.as_deref(),
                    )
                    .await;
                let _ = reply.send(outcome);
            }
            Command::Interrupt { thread, reply } => {
                let outcome = match self.thread(&thread, Open::Existing).await {
                    Ok(Some(thread)) => thread.interrupt().await,
                    Ok(None) => Ok(None),
                    Err(error) => Err(error.to_string()),
                };
                let _ = reply.send(outcome);
            }
            Command::Status { thread, reply } => {
                let outcome = match self.thread(&thread, Open::Existing).await {
                    Ok(Some(thread)) => thread.status().await,
                    Ok(None) => Ok(ThreadStatus {
                        running: None,
                        queued: Vec::new(),
                    }),
                    Err(error) => Err(error.to_string()),
                };
                let _ = reply.send(outcome);
            }
            Command::Page {
                thread,
                after,
                reply,
            } => {
                // Subscribed first, so a thread opening after the lookup
                // still wakes the stream.
                let opened = self.opened.subscribe();
                let outcome = match self.thread(&thread, Open::Existing).await {
                    Ok(Some(open)) => open.page(after).await,
                    // No turn yet, so no events. The stream looks again when
                    // a thread opens.
                    Ok(None) => Ok(Page {
                        session_id: thread.session_id.clone(),
                        events: Vec::new(),
                        next_cursor: after,
                        has_more: false,
                        wake: opened,
                    }),
                    Err(error) => Err(error.to_string()),
                };
                let _ = reply.send(outcome);
            }
            Command::AppendEvent {
                session_id,
                request_id,
                event_type,
                payload,
                reply,
            } => {
                let outcome = match self.open_thread(&session_id) {
                    Some(thread) => thread.append_event(&request_id, event_type, payload).await,
                    None => Ok(false),
                };
                let _ = reply.send(outcome);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn submit(
        self: &Arc<Self>,
        thread_ref: &ThreadRef,
        request_id: &str,
        input_line: &Value,
        steer: bool,
        tool_token: Option<codemode::TurnToken>,
        bot_tool_token: Option<codemode::TurnToken>,
        hands_token: Option<codemode::HandsToken>,
        caller_metadata: Option<&Value>,
        traceparent: Option<&str>,
    ) -> Result<SubmitOutcome, SubmitError> {
        let line = serde_json::to_string(input_line)
            .map_err(|error| SubmitError::BadRequest(error.to_string()))?;
        let turn = match blocks::parse(&line).map_err(SubmitError::BadRequest)? {
            Input::User(turn) => turn,
            _ => {
                return Err(SubmitError::BadRequest(
                    "input_line must be a user line".into(),
                ));
            }
        };
        let model = turn
            .model
            .as_deref()
            .and_then(|model| parse_model(model).ok());
        let thinking = turn
            .reasoning
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|s| s.parse::<Thinking>().ok());
        let as_of = tool_token.as_ref().and_then(|token| token.as_of.clone());
        let thread = self
            .thread(
                thread_ref,
                Open::Create {
                    model,
                    thinking,
                    as_of,
                },
            )
            .await
            .map_err(|error| SubmitError::Internal(error.to_string()))?
            .ok_or_else(|| {
                SubmitError::Internal("the thread's system prompt is not pinned".into())
            })?;
        let outcome = thread
            .submit(
                request_id,
                turn.prompt,
                &thread_ref.key,
                steer,
                tool_token,
                bot_tool_token,
                hands_token,
                caller_metadata,
                turn.model.as_deref(),
                traceparent,
                &turn.goal_text,
            )
            .await?;
        if outcome.created
            && let Some(tx) = &self.activity_events
        {
            let _ = tx.try_send(ActivityInput::turn_goal(
                thread.session_id.clone(),
                request_id.to_owned(),
                &turn.goal_text,
            ));
        }
        thread.drive();
        Ok(outcome)
    }

    /// The open thread, opening it (and resuming its pending turns) if needed.
    /// `None` when `open` is [`Open::Existing`] and the thread has no session
    /// yet. A thread whose system prompt is not pinned has never had a turn,
    /// so it has none either.
    async fn thread(
        self: &Arc<Self>,
        thread: &ThreadRef,
        open: Open,
    ) -> Result<Option<Arc<Thread>>, Error> {
        let session_id = thread.session_id.clone();
        if let Some(open) = self.open_thread(&session_id) {
            return Ok(Some(open));
        }
        let Some(system_prompt) = thread.system_prompt.as_deref() else {
            return Ok(None);
        };
        let _opening = self.opening.lock().await;
        if let Some(open) = self.open_thread(&session_id) {
            return Ok(Some(open));
        }
        let custom = prompt::custom(Some(system_prompt));
        let Some(thread) = self.open(&session_id, &thread.key, open, custom).await? else {
            return Ok(None);
        };
        let thread = Arc::new(thread);
        self.threads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(session_id, Arc::clone(&thread));
        self.opened.send_modify(|opened| *opened += 1);
        thread.drive();
        Ok(Some(thread))
    }

    fn open_thread(&self, session_id: &str) -> Option<Arc<Thread>> {
        self.threads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .cloned()
    }

    /// Open a thread's session with its pinned custom system prompt, or
    /// `None` for [`Open::Existing`] when the session does not exist.
    async fn open(
        &self,
        session_id: &str,
        thread_key: &str,
        open: Open,
        custom: Option<String>,
    ) -> Result<Option<Thread>, Error> {
        let initial_as_of = match &open {
            Open::Create { as_of, .. } => as_of.clone(),
            Open::Existing => None,
        };
        let existing = self.storage.load_record(session_id).await?;
        if existing.is_none()
            && self
                .storage
                .gates
                .tip(&GateSession::new(session_id))
                .await?
                .is_some()
        {
            return Err(format!(
                "session {session_id} has gate history without a persisted summary"
            )
            .into());
        }
        let (session_model, session_thinking) = match (open, &existing) {
            (_, Some(record)) => {
                let thinking = record
                    .initial
                    .as_ref()
                    .map_or(self.thinking, |initial| initial.thinking);
                (record.model.clone(), thinking)
            }
            (
                Open::Create {
                    model, thinking, ..
                },
                None,
            ) => (
                model.unwrap_or_else(|| self.default_model.clone()),
                thinking.unwrap_or(self.thinking),
            ),
            (Open::Existing, None) => return Ok(None),
        };
        let session_log = Arc::new(SessionLog::new(
            Arc::clone(&self.storage.sql),
            session_id,
            &self.storage.session_log_migrated,
        ));
        let (facts, store) = self
            .storage
            .open_session_store(&session_model, Some(Arc::clone(&session_log)))?;
        let mut durable = last_seq(&session_log).await?;
        if durable == 0
            && self.storage.has_legacy_log
            && has_legacy_session(self.storage.sql.as_ref(), session_id).await?
        {
            durable = seed_cutover_seq(&session_log).await?;
        }
        let existing_as_of = existing
            .as_ref()
            .and_then(|record| record.metadata.get(AS_OF_KEY))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let persisted = match existing_as_of.clone() {
            Some(as_of) => Some(as_of),
            None => persisted_as_of(&session_log).await,
        };
        let as_of = persisted.or(initial_as_of);
        let bot_credentials = blocks::is_named_bot_slack_dm(thread_key);
        let hands_on = self.hands.is_some() && as_of.is_none();
        // Direct function tools. By default nanocode offers only its own code
        // mode (`exec`, calling the tools from JavaScript) and refuses direct
        // calls.
        let mut tools = Tools::builder()
            .without_defaults()
            .effect_gate(Arc::clone(&facts) as Arc<dyn EffectGate>)
            .exposure(ToolExposure::DirectOnly);
        let tracer = self.tracer.clone().map(|tracer| {
            Arc::new(otel::ThreadTracer::new(
                tracer,
                thread_key,
                session_id,
                session_model.as_str(),
                session_model.backend.as_str(),
                session_thinking.as_str(),
                self.capture_transcripts,
                self.capture_tool_traces,
            ))
        });
        let log: Arc<dyn codemode::Turns> = session_log.clone();
        let hands = hands_on
            .then_some(self.hands.as_ref())
            .flatten()
            .map(|hands| hands.thread(thread_key, Arc::clone(&log)));
        for tool in self.code_mode.tools(
            thread_key,
            &log,
            hands.clone(),
            tracer.clone(),
            bot_credentials,
        ) {
            tools = tools.tool(tool);
        }
        if let Some(hands) = &hands {
            tools = tools.tool(hands.tool());
        }
        let tools = tools.build()?;
        let instructions: Arc<str> = prompt::compose(
            custom.as_deref(),
            hands_on,
            as_of.as_deref(),
            bot_credentials,
        )
        .into();
        let mut builder = Nanocode::builder()
            .openai(openai(
                self.openai_base_url.as_deref(),
                Arc::clone(&instructions),
            )?)
            .claude(claude(
                self.anthropic_base_url.as_deref(),
                Arc::clone(&instructions),
                as_of.as_deref(),
            ))
            .google(google(self.gemini_base_url.as_deref()))
            .tools(tools)
            .without_cua()
            .runner_management(false)
            .thinking(session_thinking)
            .durability(store.clone())
            .gate_turns(facts);
        if session_model.backend.as_str() == antigravity::FAMILY {
            builder = builder.model_instructions(session_model.clone(), instructions);
        }
        let runtime = builder.build_async().await?;
        // Everything already in the log is durable; later events become
        // visible only once the host has committed them.
        let (wake, _) = watch::channel(durable);
        let host = Arc::new(Host {
            log: Arc::clone(&session_log),
            wake: wake.clone(),
            last_forwarded_seq: AtomicU64::new(durable),
            session_id: session_id.to_owned(),
            activity_events: self.activity_events.clone(),
            tracer: tracer.clone(),
        });
        let mut record = SessionRecord::root(session_id, session_model.clone(), None);
        record.initial = Some(InitialSettings {
            thinking: session_thinking,
            service_tier: ServiceTier::default(),
        });
        if let Some(as_of) = &as_of {
            record.metadata.insert(AS_OF_KEY.to_owned(), json!(as_of));
        }
        if existing.is_none() {
            self.storage.save_record(&record, false).await?;
        } else if existing_as_of.is_none() && as_of.is_some() {
            self.storage.save_record(&record, true).await?;
        }
        let (inbox, pump) = TurnInbox::open(
            (*runtime).clone(),
            &store,
            record,
            session_log,
            host,
            LOG_WINDOW,
        )
        .await?;
        if let Some(seq) =
            fail_exhausted_restarts(self.storage.sql.as_ref(), inbox.log(), session_id).await?
        {
            wake.send_if_modified(|latest| {
                let newer = seq > *latest;
                *latest = (*latest).max(seq);
                newer
            });
        }
        nanocode_executor::spawn(pump);
        info!(
            session_id,
            custom_system_prompt = custom.is_some(),
            "opened session"
        );
        Ok(Some(Thread {
            session_id: session_id.to_owned(),
            model: session_model,
            thinking: session_thinking,
            as_of,
            inbox,
            wake,
            driving: AtomicBool::new(false),
            capture_transcripts: self.tracer.is_some() && self.capture_transcripts,
            _runtime: runtime,
        }))
    }
}

impl Thread {
    #[allow(clippy::too_many_arguments)]
    async fn submit(
        &self,
        request_id: &str,
        prompt: Prompt,
        thread_key: &str,
        steer: bool,
        tool_token: Option<codemode::TurnToken>,
        bot_tool_token: Option<codemode::TurnToken>,
        hands_token: Option<codemode::HandsToken>,
        caller_metadata: Option<&Value>,
        requested_model: Option<&str>,
        traceparent: Option<&str>,
        goal_text: &str,
    ) -> Result<SubmitOutcome, SubmitError> {
        if let Some(pinned) = &self.as_of
            && tool_token.as_ref().and_then(|t| t.as_of.as_deref()) != Some(pinned.as_str())
        {
            return Err(SubmitError::BadRequest(format!(
                "turn as_of does not match the session's pinned cutoff ({pinned})"
            )));
        }
        let internal = |error: &dyn std::fmt::Display| SubmitError::Internal(error.to_string());
        let running = self.running().await.map_err(|error| internal(&error))?;
        // The turn's Code Mode token lives in its own record, and only there:
        // nanocode stores, resumes, and retires it with this turn. A retry of
        // the same request keeps the first submission's metadata.
        let mut metadata = json!({"thread_key": thread_key});
        if let Some(token) = tool_token {
            metadata["tool_token"] = json!(token);
        }
        if let Some(token) = bot_tool_token {
            metadata["bot_tool_token"] = json!(token);
        }
        if let Some(token) = hands_token {
            metadata["hands_token"] = json!(token);
        }
        if let Some(turn_metadata) = caller_metadata.and_then(otel::filter_turn_metadata) {
            metadata["turn_metadata"] = Value::Object(turn_metadata);
        }
        if let Some(model) = requested_model.map(str::trim).filter(|s| !s.is_empty()) {
            metadata["model"] = json!(model);
        }
        if let Some(tp) =
            traceparent.filter(|tp| centaur_telemetry::parse_traceparent(tp).is_some())
        {
            metadata["traceparent"] = json!(tp.trim());
        }
        if self.capture_transcripts && !goal_text.trim().is_empty() {
            metadata["trace_input"] = json!(otel::bounded_span_value(goal_text.trim()));
        }
        let submission = Submission {
            request_id: request_id.to_owned(),
            prompt,
            hand: None,
            metadata: to_raw_value(&metadata).map_err(|error| internal(&error))?,
        };
        let submitted = self
            .inbox
            .log()
            .submit(&submission)
            .await
            .map_err(|error| internal(&error))?;
        let record = match submitted {
            Submitted::Accepted { record, event } => {
                self.wake(event.seq);
                record
            }
            Submitted::Existing(record) => {
                return Ok(SubmitOutcome {
                    status: record.state.as_str(),
                    created: false,
                    steered: false,
                    model: self.model.as_str().to_owned(),
                    reasoning: self.thinking.as_str().to_owned(),
                });
            }
            Submitted::Conflict(_) => {
                return Err(SubmitError::Conflict(format!(
                    "request {request_id} was already submitted with different input"
                )));
            }
            Submitted::TooLarge { bytes, limit } => {
                return Err(SubmitError::BadRequest(format!(
                    "the turn is {bytes} bytes; the limit is {limit}"
                )));
            }
        };
        let mut steered = false;
        if steer && let Some(running) = running {
            steered = matches!(
                self.inbox
                    .move_queued(request_id, Some(&running))
                    .await
                    .map_err(|error| internal(&error))?,
                MovedQueued::Moved
            );
        }
        Ok(SubmitOutcome {
            status: record.state.as_str(),
            created: true,
            steered,
            model: self.model.as_str().to_owned(),
            reasoning: self.thinking.as_str().to_owned(),
        })
    }

    async fn running(&self) -> Result<Option<String>, String> {
        let pending = self
            .inbox
            .log()
            .pending()
            .await
            .map_err(|error| error.to_string())?;
        Ok(pending
            .into_iter()
            .find(|record| record.state == TurnState::Running)
            .map(|record| record.request_id))
    }

    async fn status(&self) -> Result<ThreadStatus, String> {
        let pending = self
            .inbox
            .log()
            .pending()
            .await
            .map_err(|error| error.to_string())?;
        let mut status = ThreadStatus {
            running: None,
            queued: Vec::new(),
        };
        for record in pending {
            match record.state {
                TurnState::Running => status.running = Some(record.request_id),
                TurnState::Queued => status.queued.push(record.request_id),
                _ => {}
            }
        }
        Ok(status)
    }

    async fn interrupt(&self) -> Result<Option<String>, String> {
        let Some(running) = self.running().await? else {
            return Ok(None);
        };
        self.inbox
            .cancel(&running, &Map::new())
            .await
            .map_err(|error| error.to_string())?;
        Ok(Some(running))
    }

    async fn append_event(
        &self,
        request_id: &str,
        event_type: &'static str,
        payload: Value,
    ) -> Result<bool, String> {
        if self.running().await?.as_deref() != Some(request_id) {
            return Ok(false);
        }
        let body = json!({
            "type": event_type,
            "request_id": request_id,
            "payload": payload,
        });
        let entry = LogEntry {
            request_id: Some(request_id.to_owned()),
            event: to_raw_value(&body).map_err(|error| error.to_string())?,
        };
        let appended = self
            .inbox
            .log()
            .append(&[entry])
            .await
            .map_err(|error| error.to_string())?;
        if let Some(seq) = appended.iter().map(|event| event.seq).max() {
            self.wake(seq);
        }
        Ok(true)
    }

    async fn page(&self, after: u64) -> Result<Page, String> {
        let page = self
            .inbox
            .log()
            .page(after, PAGE_LIMIT)
            .await
            .map_err(|error| error.to_string())?;
        // Serve only committed events: a client must never see an event that
        // a crash could take back.
        let durable = *self.wake.borrow();
        let complete = page.events.iter().all(|event| event.seq <= durable);
        let events = page
            .events
            .into_iter()
            .filter(|event| event.seq <= durable)
            .map(|event| event.expanded(&self.session_id))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?;
        Ok(Page {
            session_id: self.session_id.clone(),
            next_cursor: events.last().map_or(after, |event| event.seq),
            has_more: complete && page.has_more,
            events,
            wake: self.wake.subscribe(),
        })
    }

    fn wake(&self, seq: u64) {
        self.wake.send_if_modified(|latest| {
            let newer = seq > *latest;
            *latest = (*latest).max(seq);
            newer
        });
    }

    /// Run queued turns until the inbox is idle. One driver per thread.
    fn drive(self: &Arc<Self>) {
        if self.driving.swap(true, Ordering::AcqRel) {
            return;
        }
        let thread = Arc::clone(self);
        nanocode_executor::spawn(async move {
            loop {
                match thread.inbox.drive(None).await {
                    Ok(Driven::Idle) => {
                        let pending = thread.inbox.log().pending().await;
                        if pending.is_ok_and(|pending| pending.is_empty()) {
                            break;
                        }
                        nanocode_executor::sleep(DRIVE_POLL).await;
                    }
                    Ok(Driven::Busy) => nanocode_executor::sleep(DRIVE_POLL).await,
                    Ok(_) => {}
                    Err(error) => {
                        warn!(session_id = %thread.session_id, %error, "drive failed");
                        nanocode_executor::sleep(DRIVE_POLL).await;
                    }
                }
            }
            thread.driving.store(false, Ordering::Release);
            // A turn submitted between the last check and the flag reset.
            if thread
                .inbox
                .log()
                .pending()
                .await
                .is_ok_and(|pending| !pending.is_empty())
            {
                thread.drive();
            }
        });
    }
}

/// Flushes the session log and wakes event streams up to the highest committed
/// sequence number, then forwards telemetry and activity-summary inputs.
struct Host {
    log: Arc<SessionLog<dyn Sql>>,
    /// The highest committed seq.
    wake: watch::Sender<u64>,
    /// The highest seq already forwarded to `activity_events`, tracked
    /// independently of `wake` so host-appended summary events advancing `wake`
    /// never cause published turn events to be skipped.
    last_forwarded_seq: AtomicU64,
    session_id: String,
    activity_events: Option<mpsc::Sender<ActivityInput>>,
    tracer: Option<Arc<otel::ThreadTracer>>,
}

impl InboxHost for Host {
    fn publish(&self, events: Vec<LoggedEvent>) -> HostFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let Some(seq) = events.iter().map(|event| event.seq).max() else {
                return Ok(());
            };
            if seq > *self.wake.borrow() {
                self.log.flush().await.map_err(|error| error.to_string())?;
                self.wake.send_if_modified(|latest| {
                    let newer = seq > *latest;
                    *latest = (*latest).max(seq);
                    newer
                });
            }
            let prev_forwarded = self.last_forwarded_seq.fetch_max(seq, Ordering::AcqRel);
            for event in events {
                // Live-only telemetry events (`model.call.completed`,
                // `model.attempt.*`) arrive with `seq == 0`; durable events
                // (including `model.call.failed`) arrive with `seq > 0`.
                let is_live_telemetry = event.seq == 0;
                let is_new_durable = event.seq > prev_forwarded;
                if !is_live_telemetry && !is_new_durable {
                    continue;
                }
                let needs_activity = is_new_durable && self.activity_events.is_some();
                let raw = event.event.get();
                let maybe_model_telemetry = has_model_telemetry(raw);
                let needs_otel = self
                    .tracer
                    .as_ref()
                    .is_some_and(|tracer| tracer.needs_event(raw));
                if !needs_activity && !maybe_model_telemetry && !needs_otel {
                    continue;
                }
                let expanded = match event.expanded(&self.session_id) {
                    Ok(expanded) => expanded,
                    Err(error) => {
                        warn!(%error, session_id = %self.session_id, "failed to expand event");
                        continue;
                    }
                };
                let body: Value = serde_json::from_str(expanded.event.get()).unwrap_or_default();
                let request_id = expanded
                    .request_id
                    .as_deref()
                    .or_else(|| body["request_id"].as_str());
                let model_telemetry = maybe_model_telemetry
                    .then(|| parse_model_telemetry(&body))
                    .flatten();
                if let Some(telemetry) = &model_telemetry {
                    log_model_telemetry(&self.session_id, request_id, telemetry);
                }
                if needs_otel && let Some(tracer) = &self.tracer {
                    if body["type"] == "running" {
                        if let Some(request_id) = request_id {
                            let trace_meta = turn_trace_metadata(
                                &self.log,
                                request_id,
                                tracer.capture_transcripts(),
                            )
                            .await;
                            tracer.start_turn(
                                request_id,
                                expanded.created_at,
                                trace_meta.traceparent.as_deref(),
                                trace_meta.input.as_deref(),
                                trace_meta.model.as_deref(),
                                trace_meta.turn_metadata.as_ref(),
                            );
                        }
                    } else {
                        tracer.observe_event(
                            request_id,
                            expanded.created_at,
                            &body,
                            model_telemetry.as_ref(),
                        );
                    }
                }
                if needs_activity
                    && let Some(tx) = &self.activity_events
                    && let Some(input) = ActivityInput::from_logged(
                        &self.session_id,
                        expanded.seq,
                        expanded.request_id.as_deref(),
                        &body,
                    )
                {
                    let _ = tx.try_send(input);
                }
            }
            Ok(())
        })
    }
}

#[derive(Default)]
struct TurnTraceMetadata {
    traceparent: Option<String>,
    input: Option<String>,
    model: Option<String>,
    turn_metadata: Option<serde_json::Map<String, Value>>,
}

async fn turn_trace_metadata(
    log: &SessionLog<dyn Sql>,
    request_id: &str,
    capture_transcripts: bool,
) -> TurnTraceMetadata {
    let Ok(Some(record)) = log.turn(request_id).await else {
        return TurnTraceMetadata::default();
    };
    let Ok(metadata) = serde_json::from_str::<Value>(record.metadata.get()) else {
        return TurnTraceMetadata::default();
    };
    TurnTraceMetadata {
        traceparent: metadata["traceparent"].as_str().map(str::to_owned),
        input: capture_transcripts
            .then(|| metadata["trace_input"].as_str().map(str::to_owned))
            .flatten(),
        model: metadata["model"].as_str().map(str::to_owned),
        turn_metadata: metadata["turn_metadata"].as_object().cloned(),
    }
}

fn has_model_telemetry(raw: &str) -> bool {
    raw.contains("\"model.call.") || raw.contains("\"model.attempt.")
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ModelTelemetry<'a> {
    CallCompleted {
        call_index: Option<u64>,
        model: Option<&'a str>,
        status: Option<&'a str>,
        attempt: Option<u64>,
        retries: Option<u64>,
        duration_ns: Option<u64>,
        ttft_ms: Option<u64>,
        ttfo_ms: Option<u64>,
        tool_calls: Option<u64>,
        input_tokens: Option<u64>,
        cached_tokens: Option<u64>,
        cache_write_tokens: Option<u64>,
        output_tokens: Option<u64>,
        reasoning_tokens: Option<u64>,
    },
    CallFailed {
        call_index: Option<u64>,
        model: Option<&'a str>,
        duration_ns: Option<u64>,
        error: Option<&'a str>,
    },
    AttemptRetrying {
        call_index: Option<u64>,
        attempt: Option<u64>,
        next_attempt: Option<u64>,
        max_attempts: Option<u64>,
        delay_ms: Option<u64>,
        error_class: Option<&'a str>,
        server_requested_delay: Option<bool>,
        error: Option<&'a str>,
    },
    AttemptFailed {
        call_index: Option<u64>,
        attempt: Option<u64>,
        max_attempts: Option<u64>,
        duration_ms: Option<u64>,
        error_class: Option<&'a str>,
        retryable: Option<bool>,
        error: Option<&'a str>,
    },
}

pub(crate) fn parse_model_telemetry(body: &Value) -> Option<ModelTelemetry<'_>> {
    let event = if body["source"] == "agent" {
        &body["event"]
    } else if body["source"] == "subagent" && body["update"]["type"] == "event" {
        &body["update"]["event"]
    } else {
        return None;
    };
    let payload = &event["payload"];
    let ns_to_ms = |key: &str| payload[key].as_u64().map(|ns| ns / 1_000_000);
    let call_index = payload["call_index"]
        .as_u64()
        .or_else(|| payload["model_call_index"].as_u64());
    match event["type"].as_str()? {
        "model.call.completed" => {
            let attempt = payload["attempt"].as_u64();
            let usage = &payload["usage"];
            Some(ModelTelemetry::CallCompleted {
                call_index,
                model: payload["model"].as_str(),
                status: payload["status"].as_str(),
                attempt,
                retries: attempt.map(|a| a.saturating_sub(1)),
                duration_ns: payload["duration_ns"].as_u64(),
                ttft_ms: ns_to_ms("time_to_first_event_ns"),
                ttfo_ms: ns_to_ms("time_to_first_output_ns"),
                tool_calls: payload["tool_calls"].as_u64(),
                input_tokens: usage["input_tokens"].as_u64(),
                cached_tokens: usage
                    .pointer("/input_tokens_details/cached_tokens")
                    .and_then(Value::as_u64),
                cache_write_tokens: usage
                    .pointer("/input_tokens_details/cache_write_tokens")
                    .and_then(Value::as_u64),
                output_tokens: usage["output_tokens"].as_u64(),
                reasoning_tokens: usage
                    .pointer("/output_tokens_details/reasoning_tokens")
                    .and_then(Value::as_u64),
            })
        }
        "model.call.failed" => Some(ModelTelemetry::CallFailed {
            call_index,
            model: payload["model"].as_str(),
            duration_ns: payload["duration_ns"].as_u64(),
            error: payload["error"].as_str(),
        }),
        "model.attempt.retrying" => Some(ModelTelemetry::AttemptRetrying {
            call_index,
            attempt: payload["attempt"].as_u64(),
            next_attempt: payload["next_attempt"].as_u64(),
            max_attempts: payload["max_attempts"].as_u64(),
            delay_ms: ns_to_ms("delay_ns"),
            error_class: payload["error_class"].as_str(),
            server_requested_delay: payload["server_requested_delay"].as_bool(),
            error: payload["error"].as_str(),
        }),
        "model.attempt.failed" => Some(ModelTelemetry::AttemptFailed {
            call_index,
            attempt: payload["attempt"].as_u64(),
            max_attempts: payload["max_attempts"].as_u64(),
            duration_ms: ns_to_ms("duration_ns"),
            error_class: payload["error_class"].as_str(),
            retryable: payload["retryable"].as_bool(),
            error: payload["error"].as_str(),
        }),
        _ => None,
    }
}

fn log_model_telemetry(session_id: &str, request_id: Option<&str>, telemetry: &ModelTelemetry<'_>) {
    match *telemetry {
        ModelTelemetry::CallCompleted {
            call_index,
            model,
            status,
            attempt,
            retries,
            duration_ns,
            ttft_ms,
            ttfo_ms,
            tool_calls,
            input_tokens,
            cached_tokens,
            cache_write_tokens,
            output_tokens,
            reasoning_tokens,
        } => {
            let duration_ms = duration_ns.map(|ns| ns / 1_000_000);
            info!(
                session_id,
                request_id,
                call_index,
                model,
                status,
                attempt,
                retries,
                duration_ms,
                ttft_ms,
                ttfo_ms,
                tool_calls,
                input_tokens,
                cached_tokens,
                cache_write_tokens,
                output_tokens,
                reasoning_tokens,
                "nanocode model call completed"
            );
        }
        ModelTelemetry::CallFailed {
            call_index,
            model,
            duration_ns,
            error,
        } => {
            let duration_ms = duration_ns.map(|ns| ns / 1_000_000);
            warn!(
                session_id,
                request_id, call_index, model, duration_ms, error, "nanocode model call failed"
            );
        }
        ModelTelemetry::AttemptRetrying {
            call_index,
            attempt,
            next_attempt,
            max_attempts,
            delay_ms,
            error_class,
            server_requested_delay,
            error,
        } => {
            warn!(
                session_id,
                request_id,
                call_index,
                attempt,
                next_attempt,
                max_attempts,
                delay_ms,
                error_class,
                server_requested_delay,
                error,
                "nanocode model attempt retrying"
            );
        }
        ModelTelemetry::AttemptFailed {
            call_index,
            attempt,
            max_attempts,
            duration_ms,
            error_class,
            retryable,
            error,
        } => {
            warn!(
                session_id,
                request_id,
                call_index,
                attempt,
                max_attempts,
                duration_ms,
                error_class,
                retryable,
                error,
                "nanocode model attempt failed"
            );
        }
    }
}

/// The last seq in a session log.
async fn last_seq(log: &SessionLog<dyn Sql>) -> Result<u64, Error> {
    let mut cursor = 0;
    loop {
        let page = log.page(cursor, PAGE_LIMIT).await?;
        cursor = page.next_cursor;
        if !page.has_more {
            return Ok(cursor);
        }
    }
}

/// HTTPS SSE: the WebSocket transport does not follow a regional
/// `OPENAI_BASE_URL`. The thread's instructions follow nanocode's base system
/// prompt as its additional (developer) instructions.
fn openai(base_url: Option<&str>, instructions: Arc<str>) -> Result<CodexHarness, Error> {
    let key = std::env::var("OPENAI_API_KEY").unwrap_or_else(|_| "OPENAI_API_KEY".to_owned());
    let mut builder = OpenAi::builder(key)
        .transport(nanocode::oai::transport::ResponsesTransport::Https)
        .websocket_warmup(false);
    if let Some(base_url) = base_url {
        builder = builder.api_base_url(base_url.trim_end_matches('/'));
    }
    Ok(CodexHarness::new(builder.build()?)
        .direct_subagents(true)
        .configure(move |builder| Ok(builder.additional_instructions(Arc::clone(&instructions)))))
}

/// Read `as_of` from any pending turn's persisted metadata as a fallback when
/// `SessionRecord.metadata` does not yet carry `AS_OF_KEY`.
async fn persisted_as_of(log: &SessionLog<dyn Sql>) -> Option<String> {
    #[derive(Default, serde::Deserialize)]
    struct Metadata {
        #[serde(default)]
        tool_token: Option<codemode::TurnToken>,
    }
    let pending = log.pending().await.ok()?;
    pending.into_iter().find_map(|record| {
        serde_json::from_str::<Metadata>(record.metadata.get())
            .ok()
            .and_then(|meta| meta.tool_token)
            .and_then(|token| token.as_of)
    })
}

/// The thread's instructions are the session's project instructions, which
/// follow the base system prompt. That replaces the environment nanocode
/// would derive from the process's working directory, which the brain's
/// agents cannot reach anyway.
///
/// When `as_of` is set, nanocode's built-in `WebSearch` and `WebFetch` tools
/// are stripped so the session cannot bypass time-bounded connectors, and the
/// environment date is pinned to the cutoff day.
fn claude(base_url: Option<&str>, instructions: Arc<str>, as_of: Option<&str>) -> ClaudeHarness {
    let key = std::env::var("ANTHROPIC_API_KEY").unwrap_or_else(|_| "ANTHROPIC_API_KEY".to_owned());
    let base = base_url.map_or("https://api.anthropic.com/v1", |url| {
        url.trim_end_matches('/')
    });
    let as_of_date = as_of.map(|value| value.get(..10).unwrap_or(value).to_owned());
    // Without direct tools nanocode runs Claude in Code Mode only, which
    // drops the brain's direct-only tools and sends the model none.
    ClaudeHarness::new(ClaudeClient::with_api_key(format!("{base}/messages"), key))
        .direct_tools_for(|_| true)
        .direct_subagents(true)
        .configure(move |mut builder| {
            let mut env = ClaudeEnvironment::new().project_instructions(instructions.to_string());
            if let Some(date) = &as_of_date {
                env = env.date(date.clone());
                builder = builder.tools_adapter(|catalog| {
                    let catalog = Arc::new(catalog);
                    let mut filtered = ClaudeTools::new();
                    for definition in catalog.definitions() {
                        if matches!(definition.name.as_str(), "WebSearch" | "WebFetch") {
                            continue;
                        }
                        let name = definition.name.clone();
                        let catalog = Arc::clone(&catalog);
                        filtered =
                            filtered.tool_with_context(definition, move |input, invocation| {
                                let catalog = Arc::clone(&catalog);
                                let name = name.clone();
                                async move { catalog.execute(&name, input, invocation).await }
                            });
                    }
                    Ok(filtered)
                });
            }
            Ok(builder.environment(env))
        })
}

/// Google / Antigravity harness for Gemini models (`gemini-4-neon`, etc.).
/// Without a `GEMINI_BASE_URL` override, nanocode discovers Google credentials
/// from the environment (`AGY_LLM_GATEWAY_URL`, `GOOGLE_GENAI_USE_VERTEXAI`,
/// `GEMINI_API_KEY` / `GOOGLE_API_KEY`, or Vertex AI ADC).
fn google(base_url: Option<&str>) -> AntigravityHarness {
    // Do not enable `direct_subagents(true)`: nanocode's `spawn_agent` schema
    // has a required-field `$ref` cycle (`$defs.array.properties.items.anyOf.1`)
    // that the Gemini API rejects with HTTP 400.
    let mut harness = AntigravityHarness::new().direct_tools_for(|_| true);
    if let Some(base_url) = base_url {
        let key = std::env::var("GEMINI_API_KEY")
            .or_else(|_| std::env::var("GOOGLE_API_KEY"))
            .unwrap_or_else(|_| "GEMINI_API_KEY".to_owned());
        harness = harness.endpoint(antigravity::Endpoint {
            base_url: base_url.trim_end_matches('/').to_owned(),
            auth: antigravity::Auth::ApiKey(key),
            user_agent: String::new(),
            route: antigravity::Route::GeminiApi,
            notice: None,
        });
    }
    harness
}

/// Parse a model name into a nanocode [`ModelSelection`].
///
/// Routes `neon` (alias for `gemini-4-neon`), `hydrogen` (alias for
/// `gemini-4-hydrogen`), `gemini*`, `antigravity/<model>`, and `google/<model>`
/// to nanocode's Antigravity backend; delegates all other names to nanocode's
/// built-in OpenAI/Claude parser.
pub(crate) fn parse_model(value: &str) -> Result<ModelSelection, &'static str> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err("model identities must not be empty");
    }
    if let Some((prefix, rest)) = trimmed.split_once('/')
        && (prefix.eq_ignore_ascii_case(antigravity::FAMILY)
            || prefix.eq_ignore_ascii_case("google"))
    {
        let model = rest.trim();
        if model.is_empty() {
            return Err("model identities must not be empty");
        }
        return Ok(AntigravityHarness::selection(model));
    }
    if trimmed.eq_ignore_ascii_case("neon") {
        return Ok(AntigravityHarness::selection(antigravity::DEFAULT_MODEL));
    }
    if trimmed.eq_ignore_ascii_case("hydrogen") {
        return Ok(AntigravityHarness::selection("gemini-4-hydrogen"));
    }
    if trimmed.to_ascii_lowercase().starts_with("gemini") {
        return Ok(AntigravityHarness::selection(trimmed));
    }
    trimmed.parse()
}

struct BrainEffects(Effects);

impl GateTools for BrainEffects {
    fn effect(&self, tool: &str) -> EffectClass {
        self.0.of(tool)
    }
}

fn extract_for_model(model: &ModelSelection) -> Arc<dyn Extract> {
    match model.backend.as_str() {
        "codex" => Arc::new(CodexExtract::new(false, Vec::new())),
        family if family == antigravity::FAMILY => Arc::new(AntigravityExtract::new(Vec::new())),
        _ => Arc::new(ClaudeExtract::new(Vec::new())),
    }
}

pub(crate) fn gate_facts(
    store: SharedGates,
    effects: Effects,
    extract: Arc<dyn Extract>,
) -> Arc<GateFacts> {
    let level = Level::new(LEVEL_MIN).expect("minimum zstd level is valid");
    Arc::new(GateFacts::new(GateConfig {
        store,
        policy: GatePolicy {
            codec: Codec::Zstd {
                level,
                dictionary: Dictionary::GATELOG_V1,
            },
            at_risk: AtRisk::STANDARD,
            seen: Window::Turns(1),
            thinking: ThinkingRetention::Session,
        },
        extract,
        tools: Arc::new(BrainEffects(effects)),
        workspace: None,
    }))
}

impl Storage {
    fn open_session_store(
        &self,
        model: &ModelSelection,
        log: Option<Arc<SessionLog<dyn Sql>>>,
    ) -> Result<(Arc<GateFacts>, SessionStore), Error> {
        let facts = gate_facts(
            Arc::clone(&self.gates),
            self.effects.clone(),
            extract_for_model(model),
        );
        let store = nanocode::session_store(SqlIndexedGateStore {
            inner: GateStateStore::new(Arc::clone(&facts)),
            sql: Arc::clone(&self.sql),
            log,
            persisted: HashSet::new(),
        })?;
        Ok((facts, store))
    }

    async fn load_record(&self, session_id: &str) -> Result<Option<SessionRecord>, Error> {
        let Some(summary) = read_summary(self.sql.as_ref(), session_id).await? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_str(&summary.value)?))
    }

    async fn save_record(&self, record: &SessionRecord, overwrite: bool) -> Result<(), Error> {
        let summary = StateSummary {
            value: serde_json::to_string(record)?,
            ..StateSummary::default()
        };
        write_summary(self.sql.as_ref(), &record.session_id, &summary, overwrite).await?;
        Ok(())
    }
}

/// Wraps [`GateStateStore`] to persist session summaries in SQL.
///
/// `SqlGates::log` (nanocode's Postgres layout) reports `keeps_records() == false`,
/// so `GateStateStore`'s built-in index keeps summaries only in memory. Persisting
/// `remember_summaries` / `read_summary` in `centaur_session_summaries` lets
/// `SessionStore` reload `SessionRecord` after a restart.
struct SqlIndexedGateStore {
    inner: GateStateStore,
    sql: Arc<dyn Sql>,
    log: Option<Arc<SessionLog<dyn Sql>>>,
    /// Session IDs already known to exist in `centaur_session_summaries`, so
    /// per-commit `remember_summaries` calls do not repeat SQL writes.
    persisted: HashSet<String>,
}

/// Wraps [`GateFacts`] as [`FactLogs`] to fall back to [`SessionLog`] for
/// `answers_after` when nanocode's `GateFacts::answers_after` returns empty
/// (upstream `final_text` inspects only `Block::Text`, while `CodexExtract`
/// stores assistant messages as `Block::Native`).
struct SessionFactLogs {
    inner: Arc<dyn FactLogs>,
    log: Arc<SessionLog<dyn Sql>>,
}

impl FactLogs for SessionFactLogs {
    fn scoped(&self, state: &str, turns: bool) -> Arc<dyn FactLog> {
        self.inner.scoped(state, turns)
    }

    fn described(
        &self,
        state: String,
        summary: StateSummary,
    ) -> StoreFuture<'_, Result<(), StoreError>> {
        self.inner.described(state, summary)
    }

    fn history(&self, state: String) -> StoreFuture<'_, Result<Option<Value>, StoreError>> {
        self.inner.history(state)
    }

    fn steer_read(
        &self,
        state: String,
        message_id: String,
    ) -> StoreFuture<'_, Result<Option<Option<bool>>, StoreError>> {
        self.inner.steer_read(state, message_id)
    }

    fn answers_after(
        &self,
        state: String,
        request_id: String,
    ) -> StoreFuture<'_, Result<Option<Vec<(String, String)>>, StoreError>> {
        Box::pin(async move {
            let inner = self
                .inner
                .answers_after(state.clone(), request_id.clone())
                .await?;
            if inner.as_ref().is_some_and(|v| !v.is_empty()) || state != self.log.scope() {
                return Ok(inner);
            }
            let mut cursor = 0;
            let mut passes: Vec<(String, Option<String>)> = Vec::new();
            loop {
                let page = self.log.page(cursor, PAGE_LIMIT).await?;
                for event in page.events {
                    let Ok(body) = serde_json::from_str::<Value>(event.event.get()) else {
                        continue;
                    };
                    if body["source"] != "agent" {
                        continue;
                    }
                    let ev = &body["event"];
                    match ev["type"].as_str() {
                        Some("input.accepted") => {
                            if let Some(turn_req) = ev["payload"]["request_id"].as_str()
                                && passes.last().is_none_or(|(id, _)| id != turn_req)
                            {
                                passes.push((turn_req.to_owned(), None));
                            }
                        }
                        Some("assistant.message") => {
                            if let (Some((_, answer)), Some(text)) =
                                (passes.last_mut(), ev["payload"]["text"].as_str())
                                && !text.is_empty()
                            {
                                *answer = Some(text.to_owned());
                            }
                        }
                        _ => {}
                    }
                }
                cursor = page.next_cursor;
                if !page.has_more {
                    break;
                }
            }
            let Some(at) = passes.iter().position(|(id, _)| *id == request_id) else {
                return Ok(Some(Vec::new()));
            };
            Ok(Some(
                passes[at + 1..]
                    .iter()
                    .filter_map(|(id, ans)| Some((id.clone(), ans.clone()?)))
                    .collect(),
            ))
        })
    }
}

impl StateStore for SqlIndexedGateStore {
    fn facts(&self) -> Option<Arc<dyn FactLogs>> {
        let inner = self.inner.facts()?;
        match &self.log {
            Some(log) => Some(Arc::new(SessionFactLogs {
                inner,
                log: Arc::clone(log),
            })),
            None => Some(inner),
        }
    }

    fn facts_only(&self) -> bool {
        self.inner.facts_only()
    }

    fn supports_summaries(&self) -> bool {
        true
    }

    fn remember_summaries<'a>(
        &'a mut self,
        summaries: Vec<KnownSummary>,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            // Persist once per session before updating in-memory state so a SQL
            // error cannot desync memory from storage. Ignore `None` ("unlisted")
            // updates: deleting the row would drop the only durable copy of the
            // record.
            for known in &summaries {
                if let Some(summary) = &known.summary
                    && !self.persisted.contains(&known.state_id)
                {
                    write_summary(self.sql.as_ref(), &known.state_id, summary, false).await?;
                    self.persisted.insert(known.state_id.clone());
                }
            }
            self.inner.remember_summaries(summaries).await
        })
    }

    fn read_summary<'a>(
        &'a mut self,
        state_id: &'a str,
    ) -> StoreFuture<'a, Result<Option<StateSummary>, StoreError>> {
        Box::pin(async move {
            if let Some(summary) = self.inner.read_summary(state_id).await? {
                return Ok(Some(summary));
            }
            let Some(summary) = read_summary(self.sql.as_ref(), state_id).await? else {
                return Ok(None);
            };
            self.persisted.insert(state_id.to_owned());
            self.inner
                .remember_summaries(vec![KnownSummary {
                    state_id: state_id.to_owned(),
                    revision: 0,
                    summary: Some(summary.clone()),
                }])
                .await?;
            Ok(Some(summary))
        })
    }

    fn read_record<'a>(
        &'a mut self,
        state_id: &'a str,
        key: &'a str,
    ) -> StoreFuture<'a, Result<Option<String>, StoreError>> {
        self.inner.read_record(state_id, key)
    }

    fn peek<'a>(
        &'a mut self,
        state_id: &'a str,
    ) -> StoreFuture<'a, Result<StoredState, StoreError>> {
        self.inner.peek(state_id)
    }

    fn acquire<'a>(
        &'a mut self,
        state_id: &'a str,
        owner_id: OwnerId,
    ) -> StoreFuture<'a, Result<OwnedState, StoreError>> {
        self.inner.acquire(state_id, owner_id)
    }

    fn replace<'a>(
        &'a mut self,
        state_id: &'a str,
        owner: &'a OwnerToken,
        expected_revision: u64,
        payload: &'a str,
        records: &'a [StoreRecord],
    ) -> StoreFuture<'a, Result<u64, StoreError>> {
        self.inner
            .replace(state_id, owner, expected_revision, payload, records)
    }
}

async fn sql_scalar(
    sql: &dyn Sql,
    op: &'static str,
    query: &'static str,
    params: Vec<&str>,
) -> Result<Option<String>, StoreError> {
    let stmt = SqlStatement { sql: query, params };
    let results = sql.transaction(op, &[stmt]).await?;
    Ok(results
        .into_iter()
        .next()
        .and_then(|rows| rows.into_iter().next())
        .and_then(|row| row.into_iter().next())
        .flatten())
}

async fn migrate_brain_tables(sql: &dyn Sql) -> Result<(), StoreError> {
    let stmts = [
        SqlStatement {
            sql: "CREATE TABLE IF NOT EXISTS centaur_session_summaries (session_id TEXT PRIMARY KEY, body TEXT NOT NULL)",
            params: Vec::new(),
        },
        SqlStatement {
            sql: "CREATE TABLE IF NOT EXISTS centaur_turn_restarts (session_id TEXT NOT NULL, request_id TEXT NOT NULL, restarts BIGINT NOT NULL, PRIMARY KEY (session_id, request_id))",
            params: Vec::new(),
        },
    ];
    sql.transaction("migrate_centaur_brain_tables", &stmts)
        .await
        .map(|_| ())
}

async fn write_summary(
    sql: &dyn Sql,
    session_id: &str,
    summary: &StateSummary,
    overwrite: bool,
) -> Result<(), StoreError> {
    let query = match (sql.dialect() == SqlDialect::Postgres, overwrite) {
        (true, true) => {
            "INSERT INTO centaur_session_summaries (session_id, body) VALUES ($1::text, $2::text) ON CONFLICT (session_id) DO UPDATE SET body = EXCLUDED.body"
        }
        (false, true) => {
            "INSERT INTO centaur_session_summaries (session_id, body) VALUES (?1, ?2) ON CONFLICT (session_id) DO UPDATE SET body = excluded.body"
        }
        (true, false) => {
            "INSERT INTO centaur_session_summaries (session_id, body) VALUES ($1::text, $2::text) ON CONFLICT (session_id) DO NOTHING"
        }
        (false, false) => {
            "INSERT INTO centaur_session_summaries (session_id, body) VALUES (?1, ?2) ON CONFLICT (session_id) DO NOTHING"
        }
    };
    let body =
        serde_json::to_string(summary).map_err(|error| StoreError::Backend(error.to_string()))?;
    sql_scalar(
        sql,
        "write_centaur_session_summary",
        query,
        vec![session_id, body.as_str()],
    )
    .await?;
    Ok(())
}

async fn read_summary(sql: &dyn Sql, session_id: &str) -> Result<Option<StateSummary>, StoreError> {
    let query = if sql.dialect() == SqlDialect::Postgres {
        "SELECT body FROM centaur_session_summaries WHERE session_id = $1::text"
    } else {
        "SELECT body FROM centaur_session_summaries WHERE session_id = ?1"
    };
    let Some(body) =
        sql_scalar(sql, "read_centaur_session_summary", query, vec![session_id]).await?
    else {
        return Ok(None);
    };
    serde_json::from_str(&body)
        .map(Some)
        .map_err(|error| StoreError::Backend(format!("invalid session summary: {error}")))
}

async fn bump_turn_restarts(
    sql: &dyn Sql,
    session_id: &str,
    request_id: &str,
) -> Result<u64, Error> {
    let query = if sql.dialect() == SqlDialect::Postgres {
        "INSERT INTO centaur_turn_restarts (session_id, request_id, restarts) VALUES ($1::text, $2::text, 1) ON CONFLICT (session_id, request_id) DO UPDATE SET restarts = centaur_turn_restarts.restarts + 1 RETURNING CAST(restarts AS TEXT)"
    } else {
        "INSERT INTO centaur_turn_restarts (session_id, request_id, restarts) VALUES (?1, ?2, 1) ON CONFLICT (session_id, request_id) DO UPDATE SET restarts = centaur_turn_restarts.restarts + 1 RETURNING CAST(restarts AS TEXT)"
    };
    let text = sql_scalar(
        sql,
        "bump_centaur_turn_restarts",
        query,
        vec![session_id, request_id],
    )
    .await?
    .ok_or("bump_turn_restarts returned no row")?;
    Ok(text.parse::<u64>()?)
}

/// Fail any turn that was already `Running` when this session opened and has
/// exceeded [`TURN_RESTARTS`] crash resumptions, preventing a poisoned turn
/// from crash-looping the brain across pod restarts. Returns the highest seq
/// appended if any turn was failed.
async fn fail_exhausted_restarts(
    sql: &dyn Sql,
    log: &SessionLog<dyn Sql>,
    session_id: &str,
) -> Result<Option<u64>, Error> {
    let mut max_seq = None;
    for turn in log.pending().await? {
        if turn.state != TurnState::Running {
            continue;
        }
        let restarts = bump_turn_restarts(sql, session_id, &turn.request_id).await?;
        if restarts > TURN_RESTARTS {
            warn!(
                session_id,
                request_id = %turn.request_id,
                restarts,
                "failing turn after exceeding crash restart limit"
            );
            let mut fields = Map::new();
            fields.insert(
                "error".to_owned(),
                json!(format!(
                    "turn interrupted by {restarts} restarts; giving up after {TURN_RESTARTS}"
                )),
            );
            if let Some((_, event)) = log
                .finish(&turn.request_id, TurnState::Failed, &fields)
                .await?
            {
                max_seq = Some(max_seq.map_or(event.seq, |cur: u64| cur.max(event.seq)));
            }
        }
    }
    Ok(max_seq)
}

async fn has_legacy_nanocode_log(sql: &dyn Sql) -> Result<bool, Error> {
    let val = sql_scalar(
        sql,
        "check_legacy_nanocode_log",
        "SELECT CASE WHEN to_regclass('nanocode_log') IS NOT NULL THEN '1' ELSE '0' END",
        Vec::new(),
    )
    .await?;
    Ok(val.is_some_and(|v| v == "1"))
}

/// `SessionLog` seq seeded for a pre-cutover session that has rows in
/// `nanocode_log`. Legacy `OneLog` allocated event seqs in 16,384-seq blocks
/// independent of `nanocode_log.seq` row numbers, so seeding at `1 << 32`
/// guarantees new `event.id`s (`seq * 64 ≈ 2.75e11`, well within JS
/// `MAX_SAFE_INTEGER`) are strictly above any `lastEventId` cached by
/// `slackbotv2`.
const CUTOVER_SEQ_FLOOR: u64 = 1 << 32;

async fn seed_cutover_seq(log: &SessionLog<dyn Sql>) -> Result<u64, Error> {
    let marker = LoggedEvent {
        seq: CUTOVER_SEQ_FLOOR,
        request_id: None,
        created_at: 0,
        event: to_raw_value(&json!({"type": "centaur.cutover"}))?,
    };
    Ok(log.import_events(0, &[marker]).await?)
}

async fn has_legacy_session(sql: &dyn Sql, session_id: &str) -> Result<bool, Error> {
    let val = sql_scalar(
        sql,
        "has_legacy_nanocode_session",
        "SELECT '1' FROM nanocode_log WHERE scope = $1::text LIMIT 1",
        vec![session_id],
    )
    .await?;
    Ok(val.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_model_routes_neon_and_gemini_to_antigravity() {
        let neon = parse_model("neon").unwrap();
        assert_eq!(neon.backend.as_str(), antigravity::FAMILY);
        assert_eq!(neon.as_str(), "gemini-4-neon");

        let explicit = parse_model("gemini-4-neon").unwrap();
        assert_eq!(explicit.backend.as_str(), antigravity::FAMILY);
        assert_eq!(explicit.as_str(), "gemini-4-neon");

        let prefixed = parse_model("antigravity/gemini-4-neon").unwrap();
        assert_eq!(prefixed.backend.as_str(), antigravity::FAMILY);
        assert_eq!(prefixed.as_str(), "gemini-4-neon");

        let google_prefixed = parse_model("google/gemini-4-neon").unwrap();
        assert_eq!(google_prefixed.backend.as_str(), antigravity::FAMILY);
        assert_eq!(google_prefixed.as_str(), "gemini-4-neon");

        let hydrogen = parse_model("hydrogen").unwrap();
        assert_eq!(hydrogen.backend.as_str(), antigravity::FAMILY);
        assert_eq!(hydrogen.as_str(), "gemini-4-hydrogen");

        let explicit_hydrogen = parse_model("gemini-4-hydrogen").unwrap();
        assert_eq!(explicit_hydrogen.backend.as_str(), antigravity::FAMILY);
        assert_eq!(explicit_hydrogen.as_str(), "gemini-4-hydrogen");

        let prefixed_hydrogen = parse_model("antigravity/gemini-4-hydrogen").unwrap();
        assert_eq!(prefixed_hydrogen.backend.as_str(), antigravity::FAMILY);
        assert_eq!(prefixed_hydrogen.as_str(), "gemini-4-hydrogen");

        let google_hydrogen = parse_model("google/gemini-4-hydrogen").unwrap();
        assert_eq!(google_hydrogen.backend.as_str(), antigravity::FAMILY);
        assert_eq!(google_hydrogen.as_str(), "gemini-4-hydrogen");

        let luna = parse_model("luna").unwrap();
        assert_eq!(luna.backend.as_str(), "codex");

        let claude = parse_model("claude-sonnet-4-6").unwrap();
        assert_eq!(claude.backend.as_str(), "claude");

        assert!(parse_model("").is_err());
        assert!(parse_model("antigravity/").is_err());
    }

    #[test]
    fn parse_model_telemetry_extracts_completed_failed_and_retries() {
        let completed = json!({
            "source": "agent",
            "event": {
                "type": "model.call.completed",
                "payload": {
                    "call_index": 2,
                    "model": "gpt-5.4",
                    "status": "completed",
                    "attempt": 3,
                    "duration_ns": 12_345_000_000_u64,
                    "time_to_first_event_ns": 1_500_000_000_u64,
                    "time_to_first_output_ns": 4_200_000_000_u64,
                    "tool_calls": 1,
                    "usage": {
                        "input_tokens": 50_000,
                        "input_tokens_details": {
                            "cached_tokens": 42_000,
                            "cache_write_tokens": 1_000
                        },
                        "output_tokens": 900,
                        "output_tokens_details": {
                            "reasoning_tokens": 600
                        }
                    }
                }
            }
        });
        assert!(has_model_telemetry(&completed.to_string()));
        assert_eq!(
            parse_model_telemetry(&completed),
            Some(ModelTelemetry::CallCompleted {
                call_index: Some(2),
                model: Some("gpt-5.4"),
                status: Some("completed"),
                attempt: Some(3),
                retries: Some(2),
                duration_ns: Some(12_345_000_000),
                ttft_ms: Some(1_500),
                ttfo_ms: Some(4_200),
                tool_calls: Some(1),
                input_tokens: Some(50_000),
                cached_tokens: Some(42_000),
                cache_write_tokens: Some(1_000),
                output_tokens: Some(900),
                reasoning_tokens: Some(600),
            })
        );

        let retrying = json!({
            "source": "agent",
            "event": {
                "type": "model.attempt.retrying",
                "payload": {
                    "model_call_index": 2,
                    "attempt": 1,
                    "next_attempt": 2,
                    "max_attempts": 5,
                    "delay_ns": 2_500_000_000_u64,
                    "error_class": "rate_limit",
                    "server_requested_delay": true,
                    "error": "429 Too Many Requests"
                }
            }
        });
        assert!(has_model_telemetry(&retrying.to_string()));
        assert_eq!(
            parse_model_telemetry(&retrying),
            Some(ModelTelemetry::AttemptRetrying {
                call_index: Some(2),
                attempt: Some(1),
                next_attempt: Some(2),
                max_attempts: Some(5),
                delay_ms: Some(2_500),
                error_class: Some("rate_limit"),
                server_requested_delay: Some(true),
                error: Some("429 Too Many Requests"),
            })
        );

        let failed = json!({
            "source": "agent",
            "event": {
                "type": "model.call.failed",
                "payload": {
                    "call_index": 3,
                    "model": "claude-sonnet-4-6",
                    "duration_ns": 5_000_000_000_u64,
                    "error": "upstream 503"
                }
            }
        });
        assert!(has_model_telemetry(&failed.to_string()));
        assert_eq!(
            parse_model_telemetry(&failed),
            Some(ModelTelemetry::CallFailed {
                call_index: Some(3),
                model: Some("claude-sonnet-4-6"),
                duration_ns: Some(5_000_000_000),
                error: Some("upstream 503"),
            })
        );

        let delta = json!({
            "source": "agent",
            "event": {
                "type": "assistant.delta",
                "payload": { "text": "hello" }
            }
        });
        assert!(!has_model_telemetry(&delta.to_string()));
        assert_eq!(parse_model_telemetry(&delta), None);
    }

    fn run_on_executor<F: Future<Output = ()>>(fut: F) {
        nanocode_executor::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(fut);
    }

    async fn test_storage(path: &std::path::Path) -> Storage {
        let sql: Arc<dyn Sql> = Arc::new(Sqlite::open(path, Synchronous::Normal).unwrap());
        let session_log_migrated = SessionLog::migrate(sql.as_ref()).await.unwrap();
        migrate_brain_tables(sql.as_ref()).await.unwrap();
        Storage {
            sql,
            session_log_migrated,
            gates: Arc::new(MemoryGates::new()),
            effects: codemode::effects(),
            has_legacy_log: false,
            _tempdir: None,
        }
    }

    #[test]
    fn cutover_marker_advances_session_log_seq_without_emitting_events() {
        run_on_executor(async {
            let dir = tempfile::tempdir().unwrap();
            let storage = test_storage(&dir.path().join("cutover.sqlite")).await;
            let log = SessionLog::new(
                Arc::clone(&storage.sql),
                "sess-cutover",
                &storage.session_log_migrated,
            );

            assert_eq!(seed_cutover_seq(&log).await.unwrap(), CUTOVER_SEQ_FLOOR);
            assert_eq!(last_seq(&log).await.unwrap(), CUTOVER_SEQ_FLOOR);

            let appended = log
                .append(&[LogEntry {
                    request_id: Some("req-1".to_owned()),
                    event: to_raw_value(&json!({"type": "running", "request_id": "req-1"}))
                        .unwrap(),
                }])
                .await
                .unwrap();
            assert!(appended[0].seq > CUTOVER_SEQ_FLOOR);

            let mut projector = crate::projector::Projector::new("sess-cutover", "slack:C1:1.0");
            let projected: Vec<_> = log
                .page(0, 10)
                .await
                .unwrap()
                .events
                .into_iter()
                .flat_map(|event| {
                    let body: Value = serde_json::from_str(event.event.get()).unwrap();
                    projector.project(&crate::projector::Entry {
                        seq: event.seq,
                        request_id: event.request_id.as_deref(),
                        created_at_ms: event.created_at,
                        body: &body,
                    })
                })
                .collect();
            assert!(!projected.is_empty());
            assert!(
                projected
                    .iter()
                    .all(|e| e.id >= appended[0].seq * crate::projector::EVENTS_PER_ENTRY)
            );
        });
    }

    #[test]
    fn sql_indexed_gate_store_recovers_session_summary_after_restart() {
        run_on_executor(async {
            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("restart.sqlite");
            let session_id = uuid::Uuid::now_v7().to_string();
            let model = parse_model("claude-sonnet-4-6").unwrap();

            {
                let storage = test_storage(&db_path).await;
                let mut record = SessionRecord::root(&session_id, model.clone(), None);
                record.initial = Some(InitialSettings {
                    thinking: Thinking::High,
                    service_tier: ServiceTier::default(),
                });
                storage.save_record(&record, false).await.unwrap();
                let (_, store) = storage.open_session_store(&model, None).unwrap();
                store.session(record).await.unwrap();
            }

            {
                let storage = test_storage(&db_path).await;
                let (facts, _) = storage.open_session_store(&model, None).unwrap();
                let mut indexed = SqlIndexedGateStore {
                    inner: GateStateStore::new(facts),
                    sql: Arc::clone(&storage.sql),
                    log: None,
                    persisted: HashSet::new(),
                };
                indexed
                    .remember_summaries(vec![KnownSummary {
                        state_id: session_id.clone(),
                        revision: 0,
                        summary: None,
                    }])
                    .await
                    .unwrap();

                let recovered = storage
                    .load_record(&session_id)
                    .await
                    .unwrap()
                    .expect("session record must survive restart and unlisted updates");
                assert_eq!(recovered.model, model);
                assert_eq!(recovered.initial.map(|i| i.thinking), Some(Thinking::High));
            }
        });
    }

    #[test]
    fn exhausted_crash_restarts_fail_running_turn() {
        run_on_executor(async {
            let dir = tempfile::tempdir().unwrap();
            let storage = test_storage(&dir.path().join("restarts.sqlite")).await;
            let session_id = "sess-crash-loop";
            let log = SessionLog::new(
                Arc::clone(&storage.sql),
                session_id,
                &storage.session_log_migrated,
            );

            log.submit(&Submission {
                request_id: "req-poison".to_owned(),
                prompt: Prompt::new("crash me"),
                hand: None,
                metadata: to_raw_value(&json!({})).unwrap(),
            })
            .await
            .unwrap();
            log.start("req-poison").await.unwrap();

            for _ in 0..TURN_RESTARTS {
                fail_exhausted_restarts(storage.sql.as_ref(), &log, session_id)
                    .await
                    .unwrap();
                assert_eq!(
                    log.turn("req-poison").await.unwrap().unwrap().state,
                    TurnState::Running
                );
            }
            fail_exhausted_restarts(storage.sql.as_ref(), &log, session_id)
                .await
                .unwrap();
            assert_eq!(
                log.turn("req-poison").await.unwrap().unwrap().state,
                TurnState::Failed
            );
        });
    }
}
