use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use centaur_activity_summary::{
    ActivitySummaryClient, ClientError, ExecutionActivity, PROGRESS_UPDATE_CONCURRENCY,
    PROGRESS_UPDATE_MAX_OUTPUT_TOKENS, PROGRESS_UPDATE_PROMPT, PROGRESS_UPDATE_TICK,
    SESSION_ACTIVITY_SUMMARY_EVENT, SESSION_PROGRESS_UPDATE_EVENT, SYSTEM_PROMPT,
    activity_fact_from_line, clean_goal_text, sanitize_progress_update, sanitize_summary,
    string_at, summaries_are_similar,
};
pub(crate) use centaur_activity_summary::{ActivitySummaryConfig, ProgressUpdateConfig};
use centaur_session_core::{MessageRole, SessionEvent, ThreadKey, ThreadKeyError};
use centaur_session_runtime::SESSION_OUTPUT_LINE_EVENT;
use centaur_session_sqlx::{PgSessionStore, SessionEventNotification, SessionStoreError};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::{
    sync::{Semaphore, mpsc},
    time::{MissedTickBehavior, interval, sleep},
};
use tracing::{debug, info, warn};

pub(crate) struct ActivitySummaryWorker {
    client: ActivitySummaryClient,
    config: ActivitySummaryConfig,
    states: HashMap<String, ExecutionActivity<ThreadKey>>,
    store: PgSessionStore,
}

impl ActivitySummaryWorker {
    pub(crate) fn new(
        store: PgSessionStore,
        config: ActivitySummaryConfig,
    ) -> Result<Self, ActivitySummaryError> {
        Ok(Self {
            client: ActivitySummaryClient::new(&config)?,
            config,
            states: HashMap::new(),
            store,
        })
    }

    pub(crate) async fn run(mut self) {
        info!(
            model = %self.config.model,
            min_interval_ms = self.config.min_interval.as_millis(),
            progress_after_ms = self.config.progress.map(|progress| progress.after.as_millis()),
            "session activity summary worker started"
        );
        // The listener runs in its own task so the progress tick below never
        // cancels a notification read midway.
        let (sender, mut notifications) = mpsc::channel(1024);
        tokio::spawn(forward_session_events(self.store.clone(), sender));
        let (progress_sender, mut progress_outcomes) = mpsc::unbounded_channel();
        let progress_permits = Arc::new(Semaphore::new(PROGRESS_UPDATE_CONCURRENCY));
        let mut progress_tick = interval(PROGRESS_UPDATE_TICK);
        progress_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                notification = notifications.recv() => {
                    let Some(notification) = notification else {
                        warn!("session activity event forwarder stopped; activity summary worker exiting");
                        return;
                    };
                    if let Err(error) = self.process_notification(notification).await {
                        warn!(%error, "failed to process session activity event");
                    }
                }
                Some(outcome) = progress_outcomes.recv() => self.apply_progress_outcome(outcome),
                _ = progress_tick.tick(), if self.config.progress.is_some() => {
                    self.spawn_due_progress_updates(&progress_sender, &progress_permits);
                }
            }
        }
    }

    /// Starts a background update for each execution that is due, so model
    /// latency never delays event processing or the live status summaries.
    fn spawn_due_progress_updates(
        &mut self,
        outcomes: &mpsc::UnboundedSender<ProgressOutcome>,
        permits: &Arc<Semaphore>,
    ) {
        let Some(progress) = self.config.progress else {
            return;
        };
        let now = Instant::now();
        for (execution_id, state) in &mut self.states {
            let Some((prompt, elapsed)) = state.prepare_progress(now, progress) else {
                continue;
            };
            let job = ProgressJob {
                client: self.client.clone(),
                elapsed,
                execution_id: execution_id.clone(),
                model: self.config.model.clone(),
                prompt,
                store: self.store.clone(),
                thread_key: state.thread_key().clone(),
                // Half the interval tolerates model latency between this
                // worker's attempts while still collapsing a concurrent
                // replica's update.
                window: progress.interval / 2,
            };
            let outcomes = outcomes.clone();
            let permits = Arc::clone(permits);
            tokio::spawn(async move {
                let Ok(_permit) = permits.acquire_owned().await else {
                    return;
                };
                let execution_id = job.execution_id.clone();
                match job.run().await {
                    Ok(Some(outcome)) => {
                        let _ = outcomes.send(outcome);
                    }
                    Ok(None) => {}
                    Err(error) => {
                        warn!(%error, execution_id, "failed to publish session progress update");
                    }
                }
            });
        }
    }

    fn apply_progress_outcome(&mut self, outcome: ProgressOutcome) {
        match outcome {
            ProgressOutcome::Published { execution_id, text } => {
                if let Some(state) = self.states.get_mut(&execution_id) {
                    state.last_progress = Some(text);
                }
            }
            // Also drops state whose terminal notification was missed while
            // the listener reconnected.
            ProgressOutcome::Inactive { execution_id } => {
                self.states.remove(&execution_id);
            }
        }
    }

    async fn process_notification(
        &mut self,
        notification: SessionEventNotification,
    ) -> Result<(), ActivitySummaryError> {
        let thread_key = ThreadKey::parse(notification.thread_key)?;
        let events = self
            .store
            .list_events_after(
                &thread_key,
                notification.event_id.saturating_sub(1),
                None,
                8,
            )
            .await?;
        let Some(event) = events
            .into_iter()
            .find(|event| event.event_id == notification.event_id)
        else {
            return Ok(());
        };
        self.process_event(event).await
    }

    async fn process_event(&mut self, event: SessionEvent) -> Result<(), ActivitySummaryError> {
        if event.event_type == SESSION_ACTIVITY_SUMMARY_EVENT {
            return Ok(());
        }
        let Some(execution_id) = event.execution_id.as_deref() else {
            return Ok(());
        };
        if is_terminal_session_event(&event.event_type) {
            self.states.remove(execution_id);
            return Ok(());
        }
        if event.event_type != SESSION_OUTPUT_LINE_EVENT {
            return Ok(());
        }

        let Some(line) = event.payload.as_str() else {
            return Ok(());
        };
        let Some(fact) = activity_fact_from_line(line) else {
            return Ok(());
        };
        let goal = if self.states.contains_key(execution_id) {
            None
        } else {
            self.activity_goal_context(&event.thread_key).await?
        };
        let now = Instant::now();
        let publish = {
            let state = self
                .states
                .entry(execution_id.to_owned())
                .or_insert_with(|| {
                    ExecutionActivity::new(
                        event.thread_key.clone(),
                        self.config.max_facts,
                        goal,
                        now,
                    )
                });
            state.push(fact);
            state.prepare_publish(now, self.config.min_interval)
        };

        let Some(prompt) = publish else {
            return Ok(());
        };

        let summary = match self
            .client
            .respond(SYSTEM_PROMPT, &prompt, self.config.max_output_tokens)
            .await
        {
            Ok(summary) => summary,
            Err(error) => {
                warn!(%error, "failed to generate session activity summary");
                return Ok(());
            }
        };
        let Some(summary) = sanitize_summary(&summary) else {
            debug!("discarded empty session activity summary");
            return Ok(());
        };
        if self
            .states
            .get(execution_id)
            .and_then(|state| state.last_summary.as_deref())
            .is_some_and(|last| summaries_are_similar(last, &summary))
        {
            debug!(summary, "discarded redundant session activity summary");
            return Ok(());
        }

        self.store
            .append_event(
                &event.thread_key,
                Some(execution_id),
                SESSION_ACTIVITY_SUMMARY_EVENT,
                json!({
                    "execution_id": execution_id,
                    "model": self.config.model.as_str(),
                    "source_event_id": event.event_id,
                    "summary": summary,
                }),
            )
            .await?;

        if let Some(state) = self.states.get_mut(execution_id) {
            state.last_published_signature = Some(state.signature());
            state.last_summary = Some(summary);
        }
        Ok(())
    }

    async fn activity_goal_context(
        &self,
        thread_key: &ThreadKey,
    ) -> Result<Option<String>, ActivitySummaryError> {
        if let Some(title) = self.store.get_session_title(thread_key).await?
            && let Some(title) = clean_goal_text(&title)
        {
            return Ok(Some(title));
        }

        let messages = self.store.list_messages(thread_key).await?;
        let goal = messages
            .iter()
            .find(|message| message.role == MessageRole::User)
            .and_then(|message| message_parts_text(&message.parts));
        Ok(goal.and_then(|goal| clean_goal_text(&goal)))
    }
}

struct ProgressJob {
    client: ActivitySummaryClient,
    elapsed: Duration,
    execution_id: String,
    model: String,
    prompt: String,
    store: PgSessionStore,
    thread_key: ThreadKey,
    window: Duration,
}

#[derive(Debug)]
enum ProgressOutcome {
    Inactive { execution_id: String },
    Published { execution_id: String, text: String },
}

impl ProgressJob {
    async fn run(self) -> Result<Option<ProgressOutcome>, ActivitySummaryError> {
        let active = self
            .store
            .active_execution_for_thread(&self.thread_key)
            .await?;
        if active.is_none_or(|execution| execution.execution_id != self.execution_id) {
            return Ok(Some(ProgressOutcome::Inactive {
                execution_id: self.execution_id,
            }));
        }
        let text = self
            .client
            .respond(
                PROGRESS_UPDATE_PROMPT,
                &self.prompt,
                PROGRESS_UPDATE_MAX_OUTPUT_TOKENS,
            )
            .await?;
        let Some(text) = sanitize_progress_update(&text) else {
            debug!(
                execution_id = self.execution_id,
                "discarded empty session progress update"
            );
            return Ok(None);
        };
        // The store re-checks under the thread event lock that the execution
        // is still active, so an update never lands after its terminal event.
        let appended = self
            .store
            .append_active_execution_event_unless_recent(
                &self.thread_key,
                &self.execution_id,
                SESSION_PROGRESS_UPDATE_EVENT,
                json!({
                    // Lets renderers drop stale updates when they replay history.
                    "created_at_ms": time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000,
                    "elapsed_secs": self.elapsed.as_secs(),
                    "execution_id": self.execution_id,
                    "model": self.model,
                    "text": text,
                }),
                self.window,
            )
            .await?;
        Ok(appended.map(|_| ProgressOutcome::Published {
            execution_id: self.execution_id,
            text,
        }))
    }
}

async fn forward_session_events(
    store: PgSessionStore,
    sender: mpsc::Sender<SessionEventNotification>,
) {
    loop {
        let mut listener = match store.listen_session_events().await {
            Ok(listener) => listener,
            Err(error) => {
                warn!(%error, "failed to listen for session activity events");
                sleep(Duration::from_secs(5)).await;
                continue;
            }
        };

        loop {
            match listener.recv().await {
                Ok(notification) => {
                    if sender.send(notification).await.is_err() {
                        return;
                    }
                }
                Err(error) => {
                    warn!(%error, "session activity event listener failed; reconnecting");
                    sleep(Duration::from_secs(1)).await;
                    break;
                }
            }
        }
    }
}

fn message_parts_text(parts: &[Value]) -> Option<String> {
    let text = parts
        .iter()
        .filter_map(message_part_text)
        .collect::<Vec<_>>()
        .join(" ");
    (!text.trim().is_empty()).then_some(text)
}

fn message_part_text(part: &Value) -> Option<String> {
    if let Some(text) = part.as_str() {
        return Some(text.trim().to_owned()).filter(|text| !text.is_empty());
    }
    string_at(part, &["text"])
        .or_else(|| string_at(part, &["content"]))
        .or_else(|| string_at(part, &["title"]))
}

fn is_terminal_session_event(event_type: &str) -> bool {
    matches!(
        event_type,
        "session.execution_completed"
            | "session.execution_failed"
            | "session.execution_cancelled"
            | "session.stream_error"
            | "session.stdout_pump_failed"
    )
}

#[derive(Debug, Error)]
pub(crate) enum ActivitySummaryError {
    #[error(transparent)]
    Client(#[from] ClientError),
    #[error("activity summary session store error: {0}")]
    Store(#[from] SessionStoreError),
    #[error("activity summary thread key error: {0}")]
    ThreadKey(#[from] ThreadKeyError),
}
