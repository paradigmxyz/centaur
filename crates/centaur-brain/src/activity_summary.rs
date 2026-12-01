//! Live activity summaries (`session.activity_summary`) and periodic chat
//! progress updates (`session.progress_update`) for `nanocode` turns.
//!
//! Runs on the brain's tokio runtime, consumes published turn log events from
//! `worker.rs`, calls the configured OpenAI Responses endpoint, and asks the
//! worker to durably append generated events back into the thread's `OneLog`.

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

#[derive(clap::Args, Clone, Debug)]
pub struct ActivitySummaryArgs {
    #[arg(
        long = "session-activity-summary-enabled",
        env = "SESSION_ACTIVITY_SUMMARY_ENABLED",
        default_value_t = false
    )]
    pub enabled: bool,

    #[arg(
        long = "session-activity-summary-model",
        env = "SESSION_ACTIVITY_SUMMARY_MODEL",
        default_value = "gpt-5.4-nano"
    )]
    pub model: String,

    /// Deprecated activity-summary-specific endpoint. `OPENAI_BASE_URL` takes
    /// precedence when set.
    #[arg(
        long = "session-activity-summary-openai-base-url",
        env = "SESSION_ACTIVITY_SUMMARY_OPENAI_BASE_URL",
        default_value = DEFAULT_OPENAI_BASE_URL
    )]
    pub openai_base_url: String,

    #[arg(
        long = "session-activity-summary-min-interval-secs",
        env = "SESSION_ACTIVITY_SUMMARY_MIN_INTERVAL_SECS",
        default_value_t = 20
    )]
    pub min_interval_secs: u64,

    #[arg(
        long = "session-activity-summary-timeout-secs",
        env = "SESSION_ACTIVITY_SUMMARY_TIMEOUT_SECS",
        default_value_t = 5
    )]
    pub timeout_secs: u64,

    #[arg(
        long = "session-activity-summary-max-facts",
        env = "SESSION_ACTIVITY_SUMMARY_MAX_FACTS",
        default_value_t = 12
    )]
    pub max_facts: usize,

    #[arg(
        long = "session-activity-summary-max-output-tokens",
        env = "SESSION_ACTIVITY_SUMMARY_MAX_OUTPUT_TOKENS",
        default_value_t = 128
    )]
    pub max_output_tokens: u16,

    /// Reasoning effort sent with the summary call; empty omits the parameter.
    #[arg(
        long = "session-activity-summary-reasoning-effort",
        env = "SESSION_ACTIVITY_SUMMARY_REASONING_EFFORT",
        default_value = "low"
    )]
    pub reasoning_effort: String,

    #[arg(
        long = "session-progress-update-enabled",
        env = "SESSION_PROGRESS_UPDATE_ENABLED",
        default_value_t = false
    )]
    pub progress_update_enabled: bool,

    #[arg(
        long = "session-progress-update-after-secs",
        env = "SESSION_PROGRESS_UPDATE_AFTER_SECS",
        default_value_t = 60
    )]
    pub progress_update_after_secs: u64,

    #[arg(
        long = "session-progress-update-interval-secs",
        env = "SESSION_PROGRESS_UPDATE_INTERVAL_SECS",
        default_value_t = 120
    )]
    pub progress_update_interval_secs: u64,
}

impl ActivitySummaryArgs {
    pub fn config(&self, global_openai_base_url: Option<&str>) -> Option<ActivitySummaryConfig> {
        if !self.enabled {
            return None;
        }
        let base_url = clean_non_empty(global_openai_base_url)
            .or_else(|| clean_non_empty(Some(&self.openai_base_url)))
            .unwrap_or_else(|| DEFAULT_OPENAI_BASE_URL.to_owned());
        let api_key = std::env::var("OPENAI_API_KEY")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "OPENAI_API_KEY".to_owned());
        let model = clean_non_empty(Some(&self.model)).unwrap_or_else(|| "gpt-5.4-nano".to_owned());
        let reasoning_effort = clean_non_empty(Some(&self.reasoning_effort));
        Some(ActivitySummaryConfig {
            base_url: base_url.trim_end_matches('/').to_owned(),
            api_key,
            max_facts: self.max_facts.max(1),
            max_output_tokens: self.max_output_tokens.max(16),
            min_interval: Duration::from_secs(self.min_interval_secs.max(1)),
            model,
            reasoning_effort,
            timeout: Duration::from_secs(self.timeout_secs.max(1)),
            progress: self.progress_update_enabled.then(|| ProgressUpdateConfig {
                after: Duration::from_secs(self.progress_update_after_secs),
                interval: Duration::from_secs(self.progress_update_interval_secs.max(1)),
            }),
        })
    }
}

fn clean_non_empty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

/// Inputs forwarded from `worker.rs` to the tokio-side summary worker.
#[derive(Debug)]
pub enum ActivityInput {
    TurnGoal {
        thread_key: String,
        session_id: String,
        request_id: String,
        text: String,
    },
    Logged {
        thread_key: String,
        session_id: String,
        seq: u64,
        request_id: Option<String>,
        body: Value,
    },
}

struct TurnActivity {
    session_id: String,
    activity: ExecutionActivity<String>,
    reasoning_item_id: Option<String>,
    reasoning_buf: String,
    answer_started: bool,
}

impl TurnActivity {
    fn new(
        thread_key: String,
        session_id: String,
        max_facts: usize,
        goal: Option<String>,
        started_at: Instant,
    ) -> Self {
        Self {
            session_id,
            activity: ExecutionActivity::new(thread_key, max_facts, goal, started_at),
            reasoning_item_id: None,
            reasoning_buf: String::new(),
            answer_started: false,
        }
    }

    fn flush_reasoning(&mut self) {
        let text = self.reasoning_buf.trim();
        if text.is_empty() {
            self.reasoning_buf.clear();
            return;
        }
        let fact = ActivityFact::high("thinking", one_line(text, 220));
        self.reasoning_buf.clear();
        self.activity.push(fact);
    }

    fn push_reasoning_delta(&mut self, item_id: String, delta: &str) {
        if self.reasoning_item_id.as_deref() != Some(item_id.as_str()) {
            self.flush_reasoning();
            self.reasoning_item_id = Some(item_id);
        }
        self.reasoning_buf.push_str(delta);
    }
}

pub struct BrainActivitySummaryWorker {
    client: ActivitySummaryClient,
    config: ActivitySummaryConfig,
    commands: mpsc::UnboundedSender<Command>,
    turns: HashMap<String, TurnActivity>,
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

    pub async fn run(mut self, mut inputs: mpsc::UnboundedReceiver<ActivityInput>) {
        info!(
            model = %self.config.model,
            min_interval_ms = self.config.min_interval.as_millis(),
            progress_after_ms = self.config.progress.map(|progress| progress.after.as_millis()),
            "brain activity summary worker started"
        );
        let (progress_sender, mut progress_outcomes) = mpsc::unbounded_channel();
        let progress_permits = Arc::new(Semaphore::new(PROGRESS_UPDATE_CONCURRENCY));
        let mut progress_tick = interval(self.tick);
        progress_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                input = inputs.recv() => {
                    let Some(input) = input else {
                        return;
                    };
                    self.process_input(input).await;
                }
                Some(outcome) = progress_outcomes.recv() => self.apply_progress_outcome(outcome),
                _ = progress_tick.tick(), if self.config.progress.is_some() => {
                    self.spawn_due_progress_updates(&progress_sender, &progress_permits);
                }
            }
        }
    }

    async fn process_input(&mut self, input: ActivityInput) {
        match input {
            ActivityInput::TurnGoal {
                thread_key,
                session_id,
                request_id,
                text,
            } => {
                let goal = clean_goal_text(&text);
                let max_facts = self.config.max_facts;
                let entry = self.turns.entry(request_id).or_insert_with(|| {
                    TurnActivity::new(thread_key, session_id, max_facts, None, Instant::now())
                });
                entry.activity.set_goal_if_empty(goal);
            }
            ActivityInput::Logged {
                thread_key,
                session_id,
                seq,
                request_id,
                body,
            } => {
                self.process_logged(thread_key, session_id, seq, request_id, body)
                    .await;
            }
        }
    }

    async fn process_logged(
        &mut self,
        thread_key: String,
        session_id: String,
        seq: u64,
        request_id: Option<String>,
        body: Value,
    ) {
        let Some(request_id) = request_id
            .as_deref()
            .or_else(|| body["request_id"].as_str())
            .map(ToOwned::to_owned)
        else {
            return;
        };

        match body["type"].as_str() {
            Some("running") => {
                let max_facts = self.config.max_facts;
                self.turns.entry(request_id).or_insert_with(|| {
                    TurnActivity::new(thread_key, session_id, max_facts, None, Instant::now())
                });
                return;
            }
            Some("result") => {
                if body["status"] == "cancelled" && body["steered"] == true {
                    return;
                }
                self.turns.remove(&request_id);
                return;
            }
            Some(SESSION_ACTIVITY_SUMMARY_EVENT | SESSION_PROGRESS_UPDATE_EVENT) => {
                return;
            }
            _ => {}
        }

        if body["source"] != "agent" {
            return;
        }
        let event = &body["event"];
        let kind = event["type"].as_str().unwrap_or_default();
        let payload = &event["payload"];

        let now = Instant::now();
        let max_facts = self.config.max_facts;
        let turn = self.turns.entry(request_id.clone()).or_insert_with(|| {
            TurnActivity::new(thread_key, session_id.clone(), max_facts, None, now)
        });

        let fact_added = match kind {
            "assistant.delta" => {
                if payload["phase"] != "commentary"
                    && payload["text"]
                        .as_str()
                        .is_some_and(|text| !text.is_empty())
                {
                    turn.answer_started = true;
                }
                false
            }
            "reasoning.summary.delta" => {
                let item_id = payload["item_id"].as_str().map_or_else(
                    || format!("reasoning-{}", payload["model_call_index"]),
                    str::to_owned,
                );
                let delta = payload["text"].as_str().unwrap_or_default();
                let prev_id = turn.reasoning_item_id.clone();
                turn.push_reasoning_delta(item_id.clone(), delta);
                // Flush early if a sentence/paragraph completed or the buffer
                // grew long enough so live summaries don't wait for the whole
                // reasoning block to end.
                let crossed_item = prev_id.is_some() && prev_id.as_deref() != Some(&item_id);
                if turn.reasoning_buf.contains('\n') || turn.reasoning_buf.len() >= 120 {
                    turn.flush_reasoning();
                    true
                } else {
                    crossed_item
                }
            }
            "assistant.message" => {
                turn.flush_reasoning();
                if payload["phase"] == "commentary"
                    && let Some(text) = payload["text"].as_str()
                    && !is_low_signal_commentary(text)
                {
                    turn.activity
                        .push(ActivityFact::high("commentary", one_line(text, 220)));
                    true
                } else {
                    false
                }
            }
            "tool.call" => {
                turn.flush_reasoning();
                let tool = payload["tool"].as_str().unwrap_or("tool");
                turn.activity
                    .push(ActivityFact::high("tool", format!("using {tool}")));
                true
            }
            "tool.result" => {
                turn.flush_reasoning();
                let tool = payload["tool"].as_str().unwrap_or("tool");
                turn.activity
                    .push(ActivityFact::high("tool", format!("finished using {tool}")));
                true
            }
            _ => false,
        };

        if !fact_added {
            return;
        }
        let Some(prompt) = turn.activity.prepare_publish(now, self.config.min_interval) else {
            return;
        };

        let summary = match self
            .client
            .respond(SYSTEM_PROMPT, &prompt, self.config.max_output_tokens)
            .await
        {
            Ok(summary) => summary,
            Err(error) => {
                warn!(%error, request_id, "failed to generate brain activity summary");
                return;
            }
        };
        let Some(summary) = sanitize_summary(&summary) else {
            debug!(request_id, "discarded empty brain activity summary");
            return;
        };
        if self
            .turns
            .get(&request_id)
            .and_then(|state| state.activity.last_summary.as_deref())
            .is_some_and(|last| summaries_are_similar(last, &summary))
        {
            debug!(
                summary,
                request_id, "discarded redundant brain activity summary"
            );
            return;
        }

        let payload = json!({
            "execution_id": request_id,
            "model": self.config.model.as_str(),
            "source_event_id": seq * EVENTS_PER_ENTRY,
            "summary": summary,
        });
        match append_event(
            &self.commands,
            session_id,
            request_id.clone(),
            SESSION_ACTIVITY_SUMMARY_EVENT,
            payload,
        )
        .await
        {
            Ok(true) => {
                if let Some(state) = self.turns.get_mut(&request_id) {
                    state.activity.last_published_signature = Some(state.activity.signature());
                    state.activity.last_summary = Some(summary);
                }
            }
            Ok(false) => {
                self.turns.remove(&request_id);
            }
            Err(error) => {
                warn!(%error, request_id, "failed to append brain activity summary");
            }
        }
    }

    fn spawn_due_progress_updates(
        &mut self,
        outcomes: &mpsc::UnboundedSender<ProgressOutcome>,
        permits: &Arc<Semaphore>,
    ) {
        let Some(progress) = self.config.progress else {
            return;
        };
        let now = Instant::now();
        for (request_id, turn) in &mut self.turns {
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
            let session_id = turn.session_id.clone();
            let request_id = request_id.clone();
            let outcomes = outcomes.clone();
            let permits = Arc::clone(permits);
            tokio::spawn(async move {
                let Ok(_permit) = permits.acquire_owned().await else {
                    return;
                };
                match run_progress_job(
                    client,
                    commands,
                    session_id,
                    request_id.clone(),
                    model,
                    prompt,
                    elapsed,
                )
                .await
                {
                    Ok(Some(outcome)) => {
                        let _ = outcomes.send(outcome);
                    }
                    Ok(None) => {}
                    Err(error) => {
                        warn!(%error, request_id, "failed to publish brain progress update");
                    }
                }
            });
        }
    }

    fn apply_progress_outcome(&mut self, outcome: ProgressOutcome) {
        match outcome {
            ProgressOutcome::Published { request_id, text } => {
                if let Some(turn) = self.turns.get_mut(&request_id) {
                    turn.activity.last_progress = Some(text);
                }
            }
            ProgressOutcome::Inactive { request_id } => {
                self.turns.remove(&request_id);
            }
        }
    }
}

#[derive(Debug)]
enum ProgressOutcome {
    Inactive { request_id: String },
    Published { request_id: String, text: String },
}

async fn run_progress_job(
    client: ActivitySummaryClient,
    commands: mpsc::UnboundedSender<Command>,
    session_id: String,
    request_id: String,
    model: String,
    prompt: String,
    elapsed: Duration,
) -> Result<Option<ProgressOutcome>, String> {
    let text = client
        .respond(
            PROGRESS_UPDATE_PROMPT,
            &prompt,
            PROGRESS_UPDATE_MAX_OUTPUT_TOKENS,
        )
        .await
        .map_err(|error| error.to_string())?;
    let Some(text) = sanitize_progress_update(&text) else {
        debug!(request_id, "discarded empty brain progress update");
        return Ok(None);
    };
    let payload = json!({
        "created_at_ms": time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000,
        "elapsed_secs": elapsed.as_secs(),
        "execution_id": request_id,
        "model": model,
        "text": text,
    });
    let active = append_event(
        &commands,
        session_id,
        request_id.clone(),
        SESSION_PROGRESS_UPDATE_EVENT,
        payload,
    )
    .await?;
    Ok(Some(if active {
        ProgressOutcome::Published { request_id, text }
    } else {
        ProgressOutcome::Inactive { request_id }
    }))
}

async fn append_event(
    commands: &mpsc::UnboundedSender<Command>,
    session_id: String,
    request_id: String,
    event_type: &'static str,
    payload: Value,
) -> Result<bool, String> {
    let (reply, answer) = oneshot::channel();
    commands
        .send(Command::AppendEvent {
            session_id,
            request_id,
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
    use clap::Parser;
    use tokio::net::TcpListener;

    use super::*;

    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        activity: ActivitySummaryArgs,
    }

    #[test]
    fn config_respects_flags_and_global_openai_base_url() {
        let disabled = TestCli::parse_from(["test"]);
        assert!(disabled.activity.config(None).is_none());

        let enabled = TestCli::parse_from([
            "test",
            "--session-activity-summary-enabled",
            "--session-activity-summary-openai-base-url",
            "https://legacy.example/v1",
            "--session-activity-summary-reasoning-effort",
            "",
            "--session-progress-update-enabled",
            "--session-progress-update-after-secs",
            "45",
            "--session-progress-update-interval-secs",
            "90",
        ]);
        let config = enabled
            .activity
            .config(Some("https://global.example/v1/"))
            .unwrap();
        assert_eq!(config.base_url, "https://global.example/v1");
        assert_eq!(config.reasoning_effort, None);
        assert_eq!(
            config.progress,
            Some(ProgressUpdateConfig {
                after: Duration::from_secs(45),
                interval: Duration::from_secs(90),
            })
        );

        let fallback = enabled.activity.config(None).unwrap();
        assert_eq!(fallback.base_url, "https://legacy.example/v1");
    }

    async fn mock_openai_server() -> String {
        let app = Router::new().route(
            "/v1/responses",
            post(|Json(body): Json<Value>| async move {
                let instructions = body["instructions"].as_str().unwrap_or_default();
                let text = if instructions.contains("progress update") {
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

    #[tokio::test]
    async fn emits_activity_summary_and_progress_update_for_running_turn() {
        let base_url = mock_openai_server().await;
        let config = ActivitySummaryConfig {
            base_url,
            api_key: "test-key".to_owned(),
            max_facts: 8,
            max_output_tokens: 128,
            min_interval: Duration::from_secs(1),
            model: "gpt-5.4-nano".to_owned(),
            reasoning_effort: Some("low".to_owned()),
            timeout: Duration::from_secs(5),
            progress: Some(ProgressUpdateConfig {
                after: Duration::from_millis(20),
                interval: Duration::from_secs(60),
            }),
        };
        let (commands_tx, mut commands_rx) = mpsc::unbounded_channel();
        let (inputs_tx, inputs_rx) = mpsc::unbounded_channel();
        let worker = BrainActivitySummaryWorker::new(config, commands_tx)
            .unwrap()
            .with_tick(Duration::from_millis(25));
        let handle = tokio::spawn(worker.run(inputs_rx));

        inputs_tx
            .send(ActivityInput::TurnGoal {
                thread_key: "slack:T:C:1".to_owned(),
                session_id: "sess-1".to_owned(),
                request_id: "exe_1".to_owned(),
                text: "Trace USDG vault yield".to_owned(),
            })
            .unwrap();
        inputs_tx
            .send(ActivityInput::Logged {
                thread_key: "slack:T:C:1".to_owned(),
                session_id: "sess-1".to_owned(),
                seq: 1,
                request_id: Some("exe_1".to_owned()),
                body: json!({"type": "running", "request_id": "exe_1"}),
            })
            .unwrap();
        inputs_tx
            .send(ActivityInput::Logged {
                thread_key: "slack:T:C:1".to_owned(),
                session_id: "sess-1".to_owned(),
                seq: 2,
                request_id: Some("exe_1".to_owned()),
                body: json!({
                    "source": "agent",
                    "event": {
                        "type": "assistant.message",
                        "payload": {
                            "item_id": "msg-1",
                            "phase": "commentary",
                            "text": "I'm tracing the USDG vault contract and its Morpho route."
                        }
                    }
                }),
            })
            .unwrap();

        let mut seen = Vec::new();
        for _ in 0..2 {
            let cmd = tokio::time::timeout(Duration::from_secs(5), commands_rx.recv())
                .await
                .expect("expected summary/progress command")
                .expect("command channel open");
            match cmd {
                Command::AppendEvent {
                    session_id,
                    request_id,
                    event_type,
                    payload,
                    reply,
                } => {
                    assert_eq!(session_id, "sess-1");
                    assert_eq!(request_id, "exe_1");
                    seen.push((event_type, payload));
                    let _ = reply.send(Ok(true));
                }
                _ => panic!("unexpected command"),
            }
        }

        let summary = seen
            .iter()
            .find(|(kind, _)| *kind == SESSION_ACTIVITY_SUMMARY_EVENT)
            .expect("activity summary");
        assert_eq!(summary.1["summary"], "I'm tracing vault yield");
        assert_eq!(summary.1["source_event_id"], 2 * EVENTS_PER_ENTRY);

        let progress = seen
            .iter()
            .find(|(kind, _)| *kind == SESSION_PROGRESS_UPDATE_EVENT)
            .expect("progress update");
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
        let base_url = mock_openai_server().await;
        let config = ActivitySummaryConfig {
            base_url,
            api_key: "test-key".to_owned(),
            max_facts: 8,
            max_output_tokens: 128,
            min_interval: Duration::from_secs(60),
            model: "gpt-5.4-nano".to_owned(),
            reasoning_effort: None,
            timeout: Duration::from_secs(5),
            progress: Some(ProgressUpdateConfig {
                after: Duration::from_millis(10),
                interval: Duration::from_secs(60),
            }),
        };
        let (commands_tx, mut commands_rx) = mpsc::unbounded_channel();
        let (inputs_tx, inputs_rx) = mpsc::unbounded_channel();
        let worker = BrainActivitySummaryWorker::new(config, commands_tx)
            .unwrap()
            .with_tick(Duration::from_millis(20));
        let handle = tokio::spawn(worker.run(inputs_rx));

        inputs_tx
            .send(ActivityInput::Logged {
                thread_key: "slack:T:C:1".to_owned(),
                session_id: "sess-1".to_owned(),
                seq: 1,
                request_id: Some("exe_2".to_owned()),
                body: json!({"type": "running", "request_id": "exe_2"}),
            })
            .unwrap();
        inputs_tx
            .send(ActivityInput::Logged {
                thread_key: "slack:T:C:1".to_owned(),
                session_id: "sess-1".to_owned(),
                seq: 2,
                request_id: Some("exe_2".to_owned()),
                body: json!({
                    "source": "agent",
                    "event": {
                        "type": "reasoning.summary.delta",
                        "payload": {
                            "item_id": "r-1",
                            "text": "Found the root cause in the vault adapter.\n"
                        }
                    }
                }),
            })
            .unwrap();
        // Consume the immediate activity summary, then stream final answer.
        if let Some(Command::AppendEvent { reply, .. }) =
            tokio::time::timeout(Duration::from_secs(2), commands_rx.recv())
                .await
                .unwrap()
        {
            let _ = reply.send(Ok(true));
        }

        inputs_tx
            .send(ActivityInput::Logged {
                thread_key: "slack:T:C:1".to_owned(),
                session_id: "sess-1".to_owned(),
                seq: 3,
                request_id: Some("exe_2".to_owned()),
                body: json!({
                    "source": "agent",
                    "event": {
                        "type": "assistant.delta",
                        "payload": {
                            "item_id": "m-1",
                            "phase": "final_answer",
                            "text": "Here is the answer"
                        }
                    }
                }),
            })
            .unwrap();

        let next = tokio::time::timeout(Duration::from_millis(120), commands_rx.recv()).await;
        assert!(
            next.is_err(),
            "expected no progress update after answer started"
        );

        drop(inputs_tx);
        handle.await.unwrap();
    }
}
