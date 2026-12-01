//! Live activity summaries (`session.activity_summary`) and periodic chat
//! progress updates (`session.progress_update`) for `nanocode` turns.
//!
//! Runs on the brain's tokio runtime, consumes compact turn events from
//! `worker.rs` over a bounded channel, calls the configured OpenAI Responses
//! endpoint off the event loop, and asks the worker to durably append
//! generated events back into the thread's `OneLog`.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use centaur_activity_summary::{
    ActivityFact, ActivitySummaryClient, ActivitySummaryConfig, ClientError, ExecutionActivity,
    PROGRESS_UPDATE_CONCURRENCY, PROGRESS_UPDATE_MAX_OUTPUT_TOKENS, PROGRESS_UPDATE_PROMPT,
    PROGRESS_UPDATE_TICK, ProgressUpdateConfig, SESSION_ACTIVITY_SUMMARY_EVENT,
    SESSION_PROGRESS_UPDATE_EVENT, SYSTEM_PROMPT, clean_goal_text, is_low_signal_commentary,
    one_line, sanitize_progress_update, sanitize_summary, summaries_are_similar,
};
use serde_json::{Value, json};
use tokio::{
    sync::{Semaphore, mpsc, oneshot},
    time::{MissedTickBehavior, interval},
};
use tracing::{debug, info, warn};

use crate::{projector::EVENTS_PER_ENTRY, worker::Command};

const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
pub const ACTIVITY_CHANNEL_CAPACITY: usize = 1024;
const SUMMARY_CONCURRENCY: usize = 4;
const MAX_TOOL_NAME_CHARS: usize = 80;
const MAX_REASONING_BUF_BYTES: usize = 1024;
const MAX_GOAL_INPUT_CHARS: usize = 256;

/// Reads activity-summary configuration from the brain's environment, matching
/// the `SESSION_ACTIVITY_SUMMARY_*` and `SESSION_PROGRESS_UPDATE_*` variables
/// used by `api-rs`. Returns `None` when disabled.
pub fn from_env(global_openai_base_url: Option<&str>) -> Option<ActivitySummaryConfig> {
    from_lookup(global_openai_base_url, |name| std::env::var(name).ok())
}

fn from_lookup(
    global_openai_base_url: Option<&str>,
    lookup: impl Fn(&str) -> Option<String>,
) -> Option<ActivitySummaryConfig> {
    let get = |name: &str| {
        lookup(name)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    let bool_env = |name: &str| {
        get(name).is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
    };
    let u64_env = |name: &str, default: u64| {
        get(name)
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(default)
    };

    if !bool_env("SESSION_ACTIVITY_SUMMARY_ENABLED") {
        return None;
    }
    let base_url = global_openai_base_url
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| get("SESSION_ACTIVITY_SUMMARY_OPENAI_BASE_URL"))
        .unwrap_or_else(|| DEFAULT_OPENAI_BASE_URL.to_owned());
    let reasoning_effort = match lookup("SESSION_ACTIVITY_SUMMARY_REASONING_EFFORT") {
        Some(value) => {
            let trimmed = value.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        None => Some("low".to_owned()),
    };
    Some(ActivitySummaryConfig {
        base_url: base_url.trim_end_matches('/').to_owned(),
        api_key: get("OPENAI_API_KEY").unwrap_or_else(|| "OPENAI_API_KEY".to_owned()),
        max_facts: (u64_env("SESSION_ACTIVITY_SUMMARY_MAX_FACTS", 12) as usize).max(1),
        max_output_tokens: (u64_env("SESSION_ACTIVITY_SUMMARY_MAX_OUTPUT_TOKENS", 128) as u16)
            .max(16),
        min_interval: Duration::from_secs(
            u64_env("SESSION_ACTIVITY_SUMMARY_MIN_INTERVAL_SECS", 20).max(1),
        ),
        model: get("SESSION_ACTIVITY_SUMMARY_MODEL").unwrap_or_else(|| "gpt-5.4-nano".to_owned()),
        reasoning_effort,
        timeout: Duration::from_secs(u64_env("SESSION_ACTIVITY_SUMMARY_TIMEOUT_SECS", 5).max(1)),
        progress: bool_env("SESSION_PROGRESS_UPDATE_ENABLED").then(|| ProgressUpdateConfig {
            after: Duration::from_secs(u64_env("SESSION_PROGRESS_UPDATE_AFTER_SECS", 60)),
            interval: Duration::from_secs(
                u64_env("SESSION_PROGRESS_UPDATE_INTERVAL_SECS", 120).max(1),
            ),
        }),
    })
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct TurnKey {
    session_id: String,
    request_id: String,
}

/// Compact input forwarded from `worker.rs` to the tokio-side summary worker.
#[derive(Debug)]
pub struct ActivityInput {
    key: TurnKey,
    kind: InputKind,
}

#[derive(Debug)]
enum InputKind {
    Goal(String),
    Running,
    Ended,
    AnswerStarted,
    ReasoningDelta {
        seq: u64,
        item_id: String,
        text: String,
    },
    Fact {
        seq: u64,
        fact: ActivityFact,
    },
}

impl ActivityInput {
    pub fn turn_goal(session_id: String, request_id: String, text: &str) -> Self {
        Self {
            key: TurnKey {
                session_id,
                request_id,
            },
            kind: InputKind::Goal(one_line(text, MAX_GOAL_INPUT_CHARS)),
        }
    }

    /// Extracts a compact activity input from a committed log entry, returning
    /// `None` for entries that carry no activity-summary signal.
    pub fn from_logged(
        session_id: &str,
        seq: u64,
        request_id: Option<&str>,
        body: &Value,
    ) -> Option<Self> {
        let request_id = request_id
            .or_else(|| body["request_id"].as_str())?
            .to_owned();
        let key = TurnKey {
            session_id: session_id.to_owned(),
            request_id,
        };
        let kind = match body["type"].as_str() {
            Some("running") => InputKind::Running,
            Some("result") if body["status"] == "cancelled" && body["steered"] == true => {
                return None;
            }
            Some("result") => InputKind::Ended,
            Some(SESSION_ACTIVITY_SUMMARY_EVENT | SESSION_PROGRESS_UPDATE_EVENT) => return None,
            _ if body["source"] == "agent" => agent_input_kind(seq, &body["event"])?,
            _ => return None,
        };
        Some(Self { key, kind })
    }
}

fn agent_input_kind(seq: u64, event: &Value) -> Option<InputKind> {
    let payload = &event["payload"];
    match event["type"].as_str().unwrap_or_default() {
        "assistant.delta"
            if payload["phase"] != "commentary"
                && payload["text"].as_str().is_some_and(|t| !t.is_empty()) =>
        {
            Some(InputKind::AnswerStarted)
        }
        "reasoning.summary.delta" => {
            let text = payload["text"].as_str().filter(|t| !t.is_empty())?;
            let item_id = payload["item_id"].as_str().map_or_else(
                || format!("reasoning-{}", payload["model_call_index"]),
                |id| one_line(id, 64),
            );
            Some(InputKind::ReasoningDelta {
                seq,
                item_id,
                text: truncate_bytes(text, MAX_REASONING_BUF_BYTES),
            })
        }
        "assistant.message" if payload["phase"] == "commentary" => {
            let text = payload["text"]
                .as_str()
                .filter(|t| !is_low_signal_commentary(t))?;
            Some(InputKind::Fact {
                seq,
                fact: ActivityFact::high("commentary", one_line(text, 220)),
            })
        }
        kind @ ("tool.call" | "tool.result") => {
            let tool = one_line(
                payload["tool"].as_str().unwrap_or("tool"),
                MAX_TOOL_NAME_CHARS,
            );
            let verb = if kind == "tool.call" {
                "using"
            } else {
                "finished using"
            };
            Some(InputKind::Fact {
                seq,
                fact: ActivityFact::high("tool", format!("{verb} {tool}")),
            })
        }
        _ => None,
    }
}

fn truncate_bytes(text: &str, max_bytes: usize) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        if out.len() + ch.len_utf8() > max_bytes {
            break;
        }
        out.push(ch);
    }
    out
}

struct TurnActivity {
    activity: ExecutionActivity<()>,
    reasoning_item_id: Option<String>,
    reasoning_buf: String,
    answer_started: bool,
}

impl TurnActivity {
    fn new(max_facts: usize, started_at: Instant) -> Self {
        Self {
            activity: ExecutionActivity::new((), max_facts, None, started_at),
            reasoning_item_id: None,
            reasoning_buf: String::new(),
            answer_started: false,
        }
    }

    fn flush_reasoning(&mut self) -> bool {
        let text = self.reasoning_buf.trim();
        if text.is_empty() {
            self.reasoning_buf.clear();
            return false;
        }
        let fact = ActivityFact::high("thinking", one_line(text, 220));
        self.reasoning_buf.clear();
        self.activity.push(fact);
        true
    }

    fn push_reasoning_delta(&mut self, item_id: String, delta: &str) -> bool {
        let mut flushed = false;
        if self.reasoning_item_id.as_deref() != Some(item_id.as_str()) {
            flushed = self.flush_reasoning();
            self.reasoning_item_id = Some(item_id);
        }
        for ch in delta.chars() {
            if self.reasoning_buf.len() + ch.len_utf8() > MAX_REASONING_BUF_BYTES {
                break;
            }
            self.reasoning_buf.push(ch);
        }
        if self.reasoning_buf.contains('\n') || self.reasoning_buf.len() >= 120 {
            flushed |= self.flush_reasoning();
        }
        flushed
    }
}

enum Outcome {
    Inactive(TurnKey),
    Summary {
        key: TurnKey,
        signature: String,
        summary: String,
    },
    Progress {
        key: TurnKey,
        text: String,
    },
}

pub struct BrainActivitySummaryWorker {
    client: ActivitySummaryClient,
    config: ActivitySummaryConfig,
    commands: mpsc::UnboundedSender<Command>,
    turns: HashMap<TurnKey, TurnActivity>,
    tick: Duration,
}

impl BrainActivitySummaryWorker {
    pub fn new(
        config: ActivitySummaryConfig,
        commands: mpsc::UnboundedSender<Command>,
    ) -> Result<Self, ClientError> {
        Ok(Self {
            client: ActivitySummaryClient::new(&config)?,
            config,
            commands,
            turns: HashMap::new(),
            tick: PROGRESS_UPDATE_TICK,
        })
    }

    #[cfg(test)]
    fn with_tick(mut self, tick: Duration) -> Self {
        self.tick = tick;
        self
    }

    pub async fn run(mut self, mut inputs: mpsc::Receiver<ActivityInput>) {
        info!(
            model = %self.config.model,
            min_interval_ms = self.config.min_interval.as_millis(),
            progress_after_ms = self.config.progress.map(|p| p.after.as_millis()),
            "brain activity summary worker started"
        );
        let (outcomes_tx, mut outcomes_rx) = mpsc::unbounded_channel();
        let summary_permits = Arc::new(Semaphore::new(SUMMARY_CONCURRENCY));
        let progress_permits = Arc::new(Semaphore::new(PROGRESS_UPDATE_CONCURRENCY));
        let mut progress_tick = interval(self.tick);
        progress_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                input = inputs.recv() => {
                    let Some(input) = input else { return };
                    self.process_input(input, &outcomes_tx, &summary_permits);
                }
                Some(outcome) = outcomes_rx.recv() => self.apply_outcome(outcome),
                _ = progress_tick.tick(), if self.config.progress.is_some() => {
                    self.spawn_due_progress_updates(&outcomes_tx, &progress_permits);
                }
            }
        }
    }

    fn process_input(
        &mut self,
        input: ActivityInput,
        outcomes: &mpsc::UnboundedSender<Outcome>,
        permits: &Arc<Semaphore>,
    ) {
        let now = Instant::now();
        let max_facts = self.config.max_facts;
        if matches!(input.kind, InputKind::Ended) {
            self.turns.remove(&input.key);
            return;
        }
        let turn = self
            .turns
            .entry(input.key.clone())
            .or_insert_with(|| TurnActivity::new(max_facts, now));
        let seq = match input.kind {
            InputKind::Goal(text) => {
                turn.activity.set_goal_if_empty(clean_goal_text(&text));
                return;
            }
            InputKind::Running | InputKind::Ended => return,
            InputKind::AnswerStarted => {
                turn.answer_started = true;
                return;
            }
            InputKind::ReasoningDelta { seq, item_id, text } => {
                if !turn.push_reasoning_delta(item_id, &text) {
                    return;
                }
                seq
            }
            InputKind::Fact { seq, fact } => {
                turn.flush_reasoning();
                turn.activity.push(fact);
                seq
            }
        };

        let Some(prompt) = turn.activity.prepare_publish(now, self.config.min_interval) else {
            return;
        };
        let signature = turn.activity.signature();
        let last_summary = turn.activity.last_summary.clone();
        let client = self.client.clone();
        let commands = self.commands.clone();
        let model = self.config.model.clone();
        let max_output_tokens = self.config.max_output_tokens;
        let key = input.key;
        let outcomes = outcomes.clone();
        let permits = Arc::clone(permits);
        tokio::spawn(async move {
            let Ok(_permit) = permits.acquire_owned().await else {
                return;
            };
            let outcome = async {
                let raw = client
                    .respond(SYSTEM_PROMPT, &prompt, max_output_tokens)
                    .await
                    .map_err(|e| e.to_string())?;
                let Some(summary) = sanitize_summary(&raw) else {
                    debug!(request_id = %key.request_id, "discarded empty brain activity summary");
                    return Ok(None);
                };
                if last_summary
                    .as_deref()
                    .is_some_and(|last| summaries_are_similar(last, &summary))
                {
                    debug!(summary, request_id = %key.request_id, "discarded redundant brain activity summary");
                    return Ok(None);
                }
                let payload = json!({
                    "execution_id": key.request_id,
                    "model": model,
                    "source_event_id": seq * EVENTS_PER_ENTRY,
                    "summary": summary,
                });
                let active = append_event(&commands, &key, SESSION_ACTIVITY_SUMMARY_EVENT, payload)
                    .await?;
                Ok::<_, String>(Some(if active {
                    Outcome::Summary {
                        key,
                        signature,
                        summary,
                    }
                } else {
                    Outcome::Inactive(key)
                }))
            }
            .await;
            match outcome {
                Ok(Some(outcome)) => {
                    let _ = outcomes.send(outcome);
                }
                Ok(None) => {}
                Err(error) => warn!(%error, "failed to publish brain activity summary"),
            }
        });
    }

    fn spawn_due_progress_updates(
        &mut self,
        outcomes: &mpsc::UnboundedSender<Outcome>,
        permits: &Arc<Semaphore>,
    ) {
        let Some(progress) = self.config.progress else {
            return;
        };
        let now = Instant::now();
        for (key, turn) in &mut self.turns {
            if turn.answer_started {
                continue;
            }
            if turn.reasoning_buf.trim().len() >= 20 {
                turn.flush_reasoning();
            }
            let Some((prompt, elapsed)) = turn.activity.prepare_progress(now, progress) else {
                continue;
            };
            let client = self.client.clone();
            let commands = self.commands.clone();
            let model = self.config.model.clone();
            let key = key.clone();
            let outcomes = outcomes.clone();
            let permits = Arc::clone(permits);
            tokio::spawn(async move {
                let Ok(_permit) = permits.acquire_owned().await else {
                    return;
                };
                let outcome = async {
                    let raw = client
                        .respond(
                            PROGRESS_UPDATE_PROMPT,
                            &prompt,
                            PROGRESS_UPDATE_MAX_OUTPUT_TOKENS,
                        )
                        .await
                        .map_err(|e| e.to_string())?;
                    let Some(text) = sanitize_progress_update(&raw) else {
                        debug!(request_id = %key.request_id, "discarded empty brain progress update");
                        return Ok(None);
                    };
                    let payload = json!({
                        "created_at_ms": time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000,
                        "elapsed_secs": elapsed.as_secs(),
                        "execution_id": key.request_id,
                        "model": model,
                        "text": text,
                    });
                    let active =
                        append_event(&commands, &key, SESSION_PROGRESS_UPDATE_EVENT, payload)
                            .await?;
                    Ok::<_, String>(Some(if active {
                        Outcome::Progress { key, text }
                    } else {
                        Outcome::Inactive(key)
                    }))
                }
                .await;
                match outcome {
                    Ok(Some(outcome)) => {
                        let _ = outcomes.send(outcome);
                    }
                    Ok(None) => {}
                    Err(error) => warn!(%error, "failed to publish brain progress update"),
                }
            });
        }
    }

    fn apply_outcome(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Inactive(key) => {
                self.turns.remove(&key);
            }
            Outcome::Summary {
                key,
                signature,
                summary,
            } => {
                if let Some(turn) = self.turns.get_mut(&key) {
                    turn.activity.last_published_signature = Some(signature);
                    turn.activity.last_summary = Some(summary);
                }
            }
            Outcome::Progress { key, text } => {
                if let Some(turn) = self.turns.get_mut(&key) {
                    turn.activity.last_progress = Some(text);
                }
            }
        }
    }
}

async fn append_event(
    commands: &mpsc::UnboundedSender<Command>,
    key: &TurnKey,
    event_type: &'static str,
    payload: Value,
) -> Result<bool, String> {
    let (reply, answer) = oneshot::channel();
    commands
        .send(Command::AppendEvent {
            session_id: key.session_id.clone(),
            request_id: key.request_id.clone(),
            event_type,
            payload,
            reply,
        })
        .map_err(|_| "the nanocode worker is unavailable".to_owned())?;
    answer
        .await
        .map_err(|_| "the nanocode worker dropped the append reply".to_owned())?
}

#[cfg(test)]
mod tests {
    use axum::{Json, Router, routing::post};
    use tokio::net::TcpListener;

    use super::*;

    fn test_config(
        base_url: String,
        progress: Option<ProgressUpdateConfig>,
    ) -> ActivitySummaryConfig {
        ActivitySummaryConfig {
            base_url,
            api_key: "test-key".to_owned(),
            max_facts: 8,
            max_output_tokens: 128,
            min_interval: Duration::from_secs(1),
            model: "gpt-5.4-nano".to_owned(),
            reasoning_effort: Some("low".to_owned()),
            timeout: Duration::from_secs(5),
            progress,
        }
    }

    fn agent_logged(
        session: &str,
        req: &str,
        seq: u64,
        kind: &str,
        payload: Value,
    ) -> ActivityInput {
        ActivityInput::from_logged(
            session,
            seq,
            Some(req),
            &json!({ "source": "agent", "event": { "type": kind, "payload": payload } }),
        )
        .unwrap()
    }

    async fn mock_openai_server() -> String {
        let app = Router::new().route(
            "/v1/responses",
            post(|Json(body): Json<Value>| async move {
                let text = if body["instructions"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("progress update")
                {
                    "I found the vault contract; now tracing its yield."
                } else {
                    "I'm tracing vault yield"
                };
                Json(json!({ "output_text": text }))
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}/v1")
    }

    #[test]
    fn from_lookup_respects_env_and_global_openai_base_url() {
        assert!(from_lookup(None, |_| None).is_none());

        let env = HashMap::from([
            ("SESSION_ACTIVITY_SUMMARY_ENABLED", "true"),
            (
                "SESSION_ACTIVITY_SUMMARY_OPENAI_BASE_URL",
                "https://legacy.example/v1",
            ),
            ("SESSION_ACTIVITY_SUMMARY_REASONING_EFFORT", ""),
            ("SESSION_PROGRESS_UPDATE_ENABLED", "true"),
            ("SESSION_PROGRESS_UPDATE_AFTER_SECS", "45"),
            ("SESSION_PROGRESS_UPDATE_INTERVAL_SECS", "90"),
        ]);
        let lookup = |k: &str| env.get(k).map(|v| (*v).to_owned());

        let cfg = from_lookup(Some("https://global.example/v1/"), lookup).unwrap();
        assert_eq!(cfg.base_url, "https://global.example/v1");
        assert_eq!(cfg.reasoning_effort, None);
        assert_eq!(
            cfg.progress,
            Some(ProgressUpdateConfig {
                after: Duration::from_secs(45),
                interval: Duration::from_secs(90),
            })
        );
        assert_eq!(
            from_lookup(None, lookup).unwrap().base_url,
            "https://legacy.example/v1"
        );
    }

    #[test]
    fn caps_tool_names_and_reasoning_buffer() {
        let input = agent_logged(
            "sess-1",
            "exe_1",
            1,
            "tool.call",
            json!({ "tool": "x".repeat(300) }),
        );
        assert!(matches!(input.kind, InputKind::Fact { .. }));

        let mut turn = TurnActivity::new(4, Instant::now());
        for _ in 0..20 {
            turn.push_reasoning_delta("r-1".to_owned(), &"a".repeat(200));
        }
        assert!(turn.reasoning_buf.len() <= MAX_REASONING_BUF_BYTES);
    }

    #[tokio::test]
    async fn emits_activity_summary_and_progress_update_for_running_turn() {
        let config = test_config(
            mock_openai_server().await,
            Some(ProgressUpdateConfig {
                after: Duration::from_millis(20),
                interval: Duration::from_secs(60),
            }),
        );
        let (commands_tx, mut commands_rx) = mpsc::unbounded_channel();
        let (inputs_tx, inputs_rx) = mpsc::channel(ACTIVITY_CHANNEL_CAPACITY);
        let handle = tokio::spawn(
            BrainActivitySummaryWorker::new(config, commands_tx)
                .unwrap()
                .with_tick(Duration::from_millis(25))
                .run(inputs_rx),
        );

        inputs_tx
            .send(ActivityInput::turn_goal(
                "sess-1".into(),
                "exe_1".into(),
                "Trace USDG vault yield",
            ))
            .await
            .unwrap();
        inputs_tx
            .send(agent_logged(
                "sess-1",
                "exe_1",
                2,
                "assistant.message",
                json!({
                    "item_id": "msg-1",
                    "phase": "commentary",
                    "text": "I'm tracing the USDG vault contract and its Morpho route."
                }),
            ))
            .await
            .unwrap();

        let mut seen = Vec::new();
        for _ in 0..2 {
            let Command::AppendEvent {
                session_id,
                request_id,
                event_type,
                payload,
                reply,
            } = tokio::time::timeout(Duration::from_secs(5), commands_rx.recv())
                .await
                .unwrap()
                .unwrap()
            else {
                panic!("unexpected command");
            };
            assert_eq!(
                (session_id.as_str(), request_id.as_str()),
                ("sess-1", "exe_1")
            );
            seen.push((event_type, payload));
            let _ = reply.send(Ok(true));
        }

        let summary = seen
            .iter()
            .find(|(k, _)| *k == SESSION_ACTIVITY_SUMMARY_EVENT)
            .unwrap();
        assert_eq!(summary.1["summary"], "I'm tracing vault yield");
        assert_eq!(summary.1["source_event_id"], 2 * EVENTS_PER_ENTRY);

        let progress = seen
            .iter()
            .find(|(k, _)| *k == SESSION_PROGRESS_UPDATE_EVENT)
            .unwrap();
        assert_eq!(
            progress.1["text"],
            "I found the vault contract; now tracing its yield."
        );
        assert!(progress.1["created_at_ms"].as_i64().is_some());

        drop(inputs_tx);
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn suppresses_progress_updates_once_final_answer_starts_streaming() {
        let config = test_config(
            mock_openai_server().await,
            Some(ProgressUpdateConfig {
                after: Duration::from_millis(10),
                interval: Duration::from_secs(60),
            }),
        );
        let (commands_tx, mut commands_rx) = mpsc::unbounded_channel();
        let (inputs_tx, inputs_rx) = mpsc::channel(ACTIVITY_CHANNEL_CAPACITY);
        let handle = tokio::spawn(
            BrainActivitySummaryWorker::new(config, commands_tx)
                .unwrap()
                .with_tick(Duration::from_millis(20))
                .run(inputs_rx),
        );

        inputs_tx
            .send(agent_logged(
                "sess-1",
                "exe_2",
                2,
                "reasoning.summary.delta",
                json!({ "item_id": "r-1", "text": "Found the root cause in the vault adapter.\n" }),
            ))
            .await
            .unwrap();
        if let Some(Command::AppendEvent { reply, .. }) =
            tokio::time::timeout(Duration::from_secs(2), commands_rx.recv())
                .await
                .unwrap()
        {
            let _ = reply.send(Ok(true));
        }

        inputs_tx
            .send(agent_logged(
                "sess-1",
                "exe_2",
                3,
                "assistant.delta",
                json!({ "item_id": "m-1", "phase": "final_answer", "text": "Here is the answer" }),
            ))
            .await
            .unwrap();

        assert!(
            tokio::time::timeout(Duration::from_millis(120), commands_rx.recv())
                .await
                .is_err(),
            "expected no progress update after answer started"
        );

        drop(inputs_tx);
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn isolates_turns_across_sessions_with_same_request_id() {
        let captured = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let captured_srv = Arc::clone(&captured);
        let app = Router::new().route(
            "/v1/responses",
            post(move |Json(body): Json<Value>| {
                let captured = Arc::clone(&captured_srv);
                async move {
                    captured
                        .lock()
                        .unwrap()
                        .push(body["input"].as_str().unwrap_or_default().to_owned());
                    Json(json!({ "output_text": "I'm checking session work" }))
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (commands_tx, mut commands_rx) = mpsc::unbounded_channel();
        let (inputs_tx, inputs_rx) = mpsc::channel(ACTIVITY_CHANNEL_CAPACITY);
        let handle = tokio::spawn(
            BrainActivitySummaryWorker::new(test_config(base_url, None), commands_tx)
                .unwrap()
                .run(inputs_rx),
        );

        inputs_tx
            .send(ActivityInput::turn_goal(
                "sess-a".into(),
                "shared_req".into(),
                "Alpha secret project",
            ))
            .await
            .unwrap();
        inputs_tx
            .send(ActivityInput::turn_goal(
                "sess-b".into(),
                "shared_req".into(),
                "Beta public project",
            ))
            .await
            .unwrap();
        inputs_tx
            .send(agent_logged(
                "sess-b",
                "shared_req",
                2,
                "assistant.message",
                json!({ "item_id": "msg-b", "phase": "commentary", "text": "Checking Beta metrics now." }),
            ))
            .await
            .unwrap();

        if let Command::AppendEvent {
            session_id,
            request_id,
            reply,
            ..
        } = tokio::time::timeout(Duration::from_secs(2), commands_rx.recv())
            .await
            .unwrap()
            .unwrap()
        {
            assert_eq!(
                (session_id.as_str(), request_id.as_str()),
                ("sess-b", "shared_req")
            );
            let _ = reply.send(Ok(true));
        }

        {
            let prompts = captured.lock().unwrap();
            assert_eq!(prompts.len(), 1);
            assert!(prompts[0].contains("Beta public project"));
            assert!(!prompts[0].contains("Alpha secret project"));
        }

        drop(inputs_tx);
        handle.await.unwrap();
    }
}
