//! The nanocode side of the brain. Each Centaur thread is a nanocode session
//! driven by a durable `TurnInbox` over its own session log; the log holds
//! every turn's lifecycle and events. nanocode brings its own executor, so all
//! of this runs on one dedicated thread and the HTTP server talks to it through
//! executor-agnostic channels.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use nanocode::{
    ClaudeClient, ClaudeHarness, CodexHarness, HostFuture, ModelSelection, Nanocode, OpenAi,
    ServiceTier, Thinking, Tools,
    antigravity::{self, AntigravityHarness, GoogleBuilder},
    backend::Prompt,
    claude::{ClaudeEnvironment, ClaudeTools},
    durability::{
        Error as DurabilityError, InitialSettings, SessionRecord, StoreError, StoreFuture,
    },
    scope::{
        self, Checkpoints, Committed, Fence, Leases, Listing, Manifest, Resident, Route,
        ScopeError, Wiring, Written,
    },
    session_host::{
        Driven, InboxHost, LogEntry, LoggedEvent, MovedQueued, Submission, Submitted, TurnInbox,
        TurnState,
    },
    tools::ToolExposure,
    turnlog::{
        FinishedFilter, LogHost, MemoryLog, OneLog, Parts as TurnLogParts, Policy, SqlLog,
        ThreadFold, ThreadLogs, ThreadPath, ThreadPaths, ThreadPolicy,
    },
};
use nanocode_partitions::{Partition, Row as PartitionRow};
use nanocode_store_sql::{PgOptions, PgPool, PgSql};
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
/// The host record that commits the log up to a published event.
const DURABLE_KEY: &str = "centaur.durable";
const AS_OF_KEY: &str = "centaur.as_of";

type Error = Box<dyn std::error::Error + Send + Sync>;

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
    let brain = Arc::new(Brain {
        thread_logs: thread_logs(log_host(config.database_url.as_deref()).await?),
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

async fn log_host(database_url: Option<&str>) -> Result<Arc<dyn LogHost>, Error> {
    Ok(match database_url {
        Some(url) => {
            let pool = PgPool::new(PgOptions::parse(url)?, PG_CONNECTIONS);
            let sql = Arc::new(PgSql::reading(pool.clone(), pool));
            let migrated = SqlLog::migrate(&*sql).await?;
            Arc::new(SqlLog::new(sql, &migrated))
        }
        None => {
            warn!("BRAIN_DATABASE_URL is unset; sessions do not survive a restart");
            Arc::new(MemoryLog::new())
        }
    })
}

struct Brain {
    thread_logs: Arc<ThreadLogs>,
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
        bot_credentials: bool,
    },
}

/// One Centaur thread: a nanocode session and its durable inbox.
struct Thread {
    session_id: String,
    model: ModelSelection,
    thinking: Thinking,
    as_of: Option<String>,
    inbox: TurnInbox<OneLog>,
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
        let bot_credentials = bot_tool_token.is_some();
        let thread = self
            .thread(
                thread_ref,
                Open::Create {
                    model,
                    thinking,
                    as_of,
                    bot_credentials,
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
        let (initial_as_of, initial_bot_credentials) = match &open {
            Open::Create {
                as_of,
                bot_credentials,
                ..
            } => (as_of.clone(), *bot_credentials),
            Open::Existing => (None, false),
        };
        let hands_on = self.hands.is_some() && initial_as_of.is_none();
        let policy = Policy {
            restarts: TURN_RESTARTS,
            effects: if hands_on {
                hands::effects()
            } else {
                codemode::effects()
            },
            ..Policy::default()
        };
        let parts = open_turnlog(&self.thread_logs, session_id, &policy).await?;
        let existing = parts.store.summary(session_id).await?;
        let (session_model, session_thinking) = match (open, existing) {
            (_, Some(summary)) => {
                let thinking = summary
                    .record
                    .initial
                    .map_or(self.thinking, |initial| initial.thinking);
                (summary.record.model, thinking)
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
        let persisted = persisted_as_of(&parts.log).await;
        let as_of = persisted.clone().or(initial_as_of);
        if persisted.is_none()
            && let Some(as_of) = &as_of
        {
            parts.log.effect(AS_OF_KEY, to_raw_value(as_of)?).await?;
        }
        let bot_credentials = initial_bot_credentials;
        let hands_on = self.hands.is_some() && as_of.is_none();
        // Direct function tools. By default nanocode offers only its own code
        // mode (`exec`, calling the tools from JavaScript) and refuses direct
        // calls; with direct tools, the subagent tools are direct functions
        // too.
        let mut tools = Tools::builder()
            .without_defaults()
            .effect_gate(Arc::clone(&parts.gate))
            .cell_journals(parts.journals.clone())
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
        let log: Arc<dyn codemode::Turns> = parts.log.clone();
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
            .durability(parts.store.clone());
        if session_model.backend.as_str() == antigravity::FAMILY {
            builder = builder.model_instructions(session_model.clone(), instructions);
        }
        let runtime = builder.build_async().await?;
        // Everything already in the log is durable; later events become
        // visible only once the host has committed them.
        let durable = last_seq(&parts.log).await?;
        let (wake, _) = watch::channel(durable);
        let host = Arc::new(Host {
            log: Arc::clone(&parts.log),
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
        let (inbox, pump) = TurnInbox::open(
            (*runtime).clone(),
            &parts.store,
            record,
            parts.log,
            host,
            LOG_WINDOW,
        )
        .await?;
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
            let marker = to_raw_value(&seq).map_err(|error| error.to_string())?;
            self.inbox
                .log()
                .effect(DURABLE_KEY, marker)
                .await
                .map_err(|error| error.to_string())?;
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

/// Commits what the inbox logs, then wakes event streams up to it. The log
/// buffers events between its own commit points and replays a turn from the
/// last one after a crash; committing on publish keeps every event a client
/// sees durable, so a client never sees one that a crash takes back.
struct Host {
    log: Arc<OneLog>,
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
                let marker = to_raw_value(&seq).map_err(|error| error.to_string())?;
                self.log
                    .effect(DURABLE_KEY, marker)
                    .await
                    .map_err(|error| error.to_string())?;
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
    log: &OneLog,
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
async fn last_seq(log: &OneLog) -> Result<u64, Error> {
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

/// Read `as_of` from the session's durable host field, falling back to any
/// pending turn's persisted metadata for sessions created before `AS_OF_KEY`.
async fn persisted_as_of(log: &OneLog) -> Option<String> {
    if let Some(as_of) = log
        .read(|fold| {
            fold.host(AS_OF_KEY)
                .and_then(|raw| serde_json::from_str::<String>(raw.get()).ok())
        })
        .await
    {
        return Some(as_of);
    }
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
    let mut harness = AntigravityHarness::new()
        .direct_tools_for(|_| true)
        .direct_subagents(true);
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

/// Single-node [`ThreadLogs`] over `log` using the legacy `OneLog` path,
/// preserving compatibility with the existing `nanocode_log` table.
pub(crate) fn thread_logs(log: Arc<dyn LogHost>) -> Arc<ThreadLogs> {
    Arc::new(
        ThreadLogs::new(Wiring {
            fold: Arc::new(ThreadFold::new(ThreadPolicy {
                part_rows: 64,
                finished_max: None,
                row_bytes_max: None,
                recent_rows: 64,
                events_ahead: 64,
                finished_filter: FinishedFilter {
                    bytes: 1024,
                    hashes: 4,
                },
            })),
            log,
            leases: Arc::new(LocalLeases),
            checkpoints: Arc::new(NoCheckpoints),
            route: Arc::new(NoRoute),
            policy: scope::Policy {
                checkpoint_rows: 64,
                checkpoint_ms: 60_000,
                resident_bytes_max: 64 * 1024 * 1024,
                forward_ms: 5_000,
                admit_ms: 5_000,
            },
            clock: Arc::new(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis() as u64)
            }),
            claimed: None,
        })
        .with_paths(Arc::new(LegacyPaths)),
    )
}

pub(crate) async fn open_turnlog(
    logs: &Arc<ThreadLogs>,
    session_id: &str,
    policy: &Policy,
) -> Result<TurnLogParts, DurabilityError> {
    let over = OneLog::over(Arc::clone(logs), session_id, policy).await?;
    let log = over
        .legacy()
        .ok_or_else(|| StoreError::Backend("expected legacy OneLog".into()))?;
    let store = nanocode::session_store(log.store())?.with_logged_prompts();
    let journals = log.journals().await?;
    Ok(TurnLogParts {
        gate: log.gate(),
        journals,
        log,
        store,
    })
}

struct LegacyPaths;

impl ThreadPaths for LegacyPaths {
    fn path(&self, _thread: &str) -> ThreadPath {
        ThreadPath::Legacy
    }
}

struct LocalLeases;

impl Leases for LocalLeases {
    fn node(&self) -> &str {
        "local"
    }

    fn partition(&self, _scope: &str) -> Partition {
        Partition(0)
    }

    fn held(&self, _part: Partition) -> Option<u64> {
        Some(1)
    }

    fn row(&self, _part: Partition) -> StoreFuture<'_, Result<PartitionRow<String>, StoreError>> {
        Box::pin(std::future::ready(Ok(PartitionRow::Held {
            holder: "local".to_owned(),
            epoch: 1,
            expires_at: u64::MAX,
            cursor: 0,
        })))
    }

    fn claim(&self, _part: Partition) -> StoreFuture<'_, Result<u64, StoreError>> {
        Box::pin(std::future::ready(Ok(1)))
    }

    fn release(&self, _part: Partition) -> StoreFuture<'_, Result<(), StoreError>> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn renew(&self) -> StoreFuture<'_, Result<Vec<Partition>, StoreError>> {
        Box::pin(std::future::ready(Ok(vec![Partition(0)])))
    }
}

struct NoCheckpoints;

impl Checkpoints for NoCheckpoints {
    fn latest<'a>(
        &'a self,
        _scope: &'a str,
    ) -> StoreFuture<'a, Result<Option<Manifest>, StoreError>> {
        Box::pin(std::future::ready(Ok(None)))
    }

    fn parts<'a>(
        &'a self,
        _digests: &'a [String],
    ) -> StoreFuture<'a, Result<Vec<(String, String)>, StoreError>> {
        Box::pin(std::future::ready(Ok(Vec::new())))
    }

    fn write<'a>(
        &'a self,
        _fence: &'a Fence,
        _manifest: &'a Manifest,
        _listing: &'a Listing,
        _parts: &'a [(String, String)],
    ) -> StoreFuture<'a, Result<Written, StoreError>> {
        Box::pin(std::future::ready(Ok(Written::Landed)))
    }
}

struct NoRoute;

impl<F: Resident> Route<F> for NoRoute {
    fn forward<'a>(
        &'a self,
        holder: &'a str,
        _scope: &'a str,
        _command: F::Command,
    ) -> StoreFuture<'a, Result<Committed<F::Reply>, ScopeError>> {
        let holder = holder.to_owned();
        Box::pin(std::future::ready(Err(ScopeError::Routed { holder })))
    }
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
}
