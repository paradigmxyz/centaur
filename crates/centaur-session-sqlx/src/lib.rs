//! SQLx-backed session repository.

use std::{
    collections::BTreeMap,
    str::FromStr,
    sync::Arc,
    time::{Duration, SystemTime},
};

use centaur_session_core::{
    ExecutionStatus, HarnessType, MessageRole, SandboxCapabilities, SandboxRepoCacheAccess,
    Session, SessionEvent, SessionExecution, SessionMessage, SessionMessageInput, SessionStatus,
    ThreadKey, empty_object,
};
use serde::Deserialize;
use serde_json::Value;
use sqlx::{
    FromRow, PgPool,
    postgres::{PgListener, PgPoolOptions},
    types::Json,
};
use thiserror::Error;
use time::{Duration as TimeDuration, OffsetDateTime};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

mod migrations;

pub use migrations::{TextSearchBackend, migrate, migration_list};

pub const SESSION_EVENTS_CHANNEL: &str = "centaur_session_events";
const DEFAULT_MAX_CONNECTIONS: u32 = 500;
/// Proxy-binding locks one replica may hold or wait for at once. Each takes a
/// pool connection for as long as it is held or awaited, so the cap keeps a
/// burst of slow bindings from crowding ordinary queries out of the pool.
const PROXY_BINDING_LOCK_CONCURRENCY: usize = 64;

#[derive(Clone, Debug)]
pub struct CreateExecutionResult {
    pub execution: SessionExecution,
    pub created: bool,
}

#[derive(Clone, Debug)]
pub struct ClaimExecutionResult {
    pub execution: SessionExecution,
    /// True only when this call transitioned the execution from `queued` to
    /// `running`. False means another request already claimed it (or it is
    /// terminal), so the caller must not drive the execution.
    pub claimed: bool,
}

/// An active execution whose stdout-owner lease was released by
/// [`PgSessionStore::release_stdout_owned_executions`].
#[derive(Clone, Debug)]
pub struct ReleasedExecution {
    pub execution_id: String,
    pub thread_key: ThreadKey,
}

/// An active execution together with its stdout-owner lease state, as
/// returned by [`PgSessionStore::list_active_executions_with_ownership`].
/// The lease snapshot is advisory — only the conditional
/// `claim_expired_stdout_owner` update decides ownership — but it lets an
/// adoption scan skip executions with a live owner without touching the
/// session row or the sandbox backend.
#[derive(Clone, Debug)]
pub struct ActiveExecutionOwnership {
    pub execution: SessionExecution,
    pub stdout_owner_id: Option<String>,
    /// True when a stdout-owner lease exists and has not expired yet.
    pub stdout_owner_lease_active: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IdleSandboxCandidate {
    pub thread_key: ThreadKey,
    pub sandbox_id: String,
    pub execution_id: String,
    pub idle_timeout: Duration,
}

/// Durable state the max-lifetime reaper consults before stopping a sandbox.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SandboxReapState {
    /// When a warm-pool sandbox was claimed for a session, if it is still
    /// claimed. Failed claims do not extend the sandbox's lifetime.
    pub claimed_at: Option<SystemTime>,
    /// When the oldest queued or running execution of a session using the
    /// sandbox started (or was queued), if any.
    pub active_execution_since: Option<SystemTime>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkflowOwnedSandbox {
    pub thread_key: ThreadKey,
    pub sandbox_id: String,
}

/// A thread's proxy-binding lock, returned by
/// [`PgSessionStore::lock_proxy_binding`]. Dropping it releases the lock.
pub struct ProxyBindingLock {
    _tx: sqlx::Transaction<'static, sqlx::Postgres>,
    _permit: OwnedSemaphorePermit,
}

#[derive(Clone)]
pub struct PgSessionStore {
    pool: PgPool,
    proxy_binding_permits: Arc<Semaphore>,
}

impl PgSessionStore {
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            proxy_binding_permits: Arc::new(Semaphore::new(PROXY_BINDING_LOCK_CONCURRENCY)),
        }
    }

    pub async fn connect(database_url: &str) -> Result<Self, SessionStoreError> {
        let pool = PgPoolOptions::new()
            .max_connections(DEFAULT_MAX_CONNECTIONS)
            .connect(database_url)
            .await?;
        Ok(Self::new(pool))
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub async fn run_migrations(
        &self,
        text_search: TextSearchBackend,
    ) -> Result<(), SessionStoreError> {
        let mut conn = self.pool.acquire().await?;
        migrate(&mut conn, text_search).await
    }

    /// Slack Connect workspaces admitted for Slack ingress; empty when unset.
    pub async fn slack_external_team_ids(&self) -> Result<Vec<String>, SessionStoreError> {
        let team_ids = sqlx::query_scalar::<_, Vec<String>>(
            "select team_ids from slack_external_team_allowlist",
        )
        .fetch_optional(&self.pool)
        .await?;
        Ok(team_ids.unwrap_or_default())
    }

    /// Replace the admitted Slack Connect workspaces.
    pub async fn replace_slack_external_team_ids(
        &self,
        team_ids: &[String],
    ) -> Result<(), SessionStoreError> {
        sqlx::query(
            r#"
            insert into slack_external_team_allowlist (singleton, team_ids)
            values (true, $1)
            on conflict (singleton)
            do update set team_ids = excluded.team_ids, updated_at = now()
            "#,
        )
        .bind(team_ids)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Set the admitted Slack Connect workspaces only if they were never
    /// configured, so a later Console edit (including clearing the list) wins.
    pub async fn seed_slack_external_team_ids(
        &self,
        team_ids: &[String],
    ) -> Result<bool, SessionStoreError> {
        let result = sqlx::query(
            r#"
            insert into slack_external_team_allowlist (singleton, team_ids)
            values (true, $1)
            on conflict (singleton) do nothing
            "#,
        )
        .bind(team_ids)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn listen_session_events(&self) -> Result<SessionEventListener, SessionStoreError> {
        let mut listener = PgListener::connect_with(&self.pool).await?;
        listener.listen(SESSION_EVENTS_CHANNEL).await?;
        Ok(SessionEventListener { listener })
    }

    pub async fn create_or_get_session(
        &self,
        thread_key: &ThreadKey,
        harness_type: &HarnessType,
        persona_id: Option<&str>,
        metadata: Value,
        proxy_labels: BTreeMap<String, String>,
    ) -> Result<Session, SessionStoreError> {
        self.create_or_get_session_inner(
            thread_key,
            harness_type,
            persona_id,
            metadata,
            proxy_labels,
            false,
        )
        .await
    }

    /// Create or load a session while merging newly learned metadata into an
    /// existing row. The conflict update is skipped when every supplied value
    /// is already present, so unchanged calls do not write or touch updated_at.
    pub async fn create_or_get_session_merging_metadata(
        &self,
        thread_key: &ThreadKey,
        harness_type: &HarnessType,
        persona_id: Option<&str>,
        metadata: Value,
        proxy_labels: BTreeMap<String, String>,
    ) -> Result<Session, SessionStoreError> {
        self.create_or_get_session_inner(
            thread_key,
            harness_type,
            persona_id,
            metadata,
            proxy_labels,
            true,
        )
        .await
    }

    async fn create_or_get_session_inner(
        &self,
        thread_key: &ThreadKey,
        harness_type: &HarnessType,
        persona_id: Option<&str>,
        metadata: Value,
        proxy_labels: BTreeMap<String, String>,
        merge_metadata: bool,
    ) -> Result<Session, SessionStoreError> {
        let query = if merge_metadata {
            sqlx::query(
                r#"
                insert into sessions (thread_key, harness_type, persona_id, status, metadata, proxy_labels)
                values ($1, $2, $3, $4, $5, $6)
                on conflict (thread_key) do update
                set metadata = sessions.metadata || excluded.metadata,
                    updated_at = now()
                where sessions.harness_type = excluded.harness_type
                  and not sessions.metadata @> excluded.metadata
                "#,
            )
        } else {
            sqlx::query(
                r#"
                insert into sessions (thread_key, harness_type, persona_id, status, metadata, proxy_labels)
                values ($1, $2, $3, $4, $5, $6)
                on conflict (thread_key) do nothing
                "#,
            )
        };
        query
            .bind(thread_key.as_str())
            .bind(harness_type.as_ref())
            .bind(persona_id)
            .bind(SessionStatus::Idle.as_ref())
            .bind(metadata)
            .bind(Json(proxy_labels.clone()))
            .execute(&self.pool)
            .await?;

        if !proxy_labels.is_empty() {
            sqlx::query(
                r#"
                update sessions
                set proxy_labels = $2, updated_at = now()
                where thread_key = $1 and proxy_labels = '{}'::jsonb
                "#,
            )
            .bind(thread_key.as_str())
            .bind(Json(proxy_labels))
            .execute(&self.pool)
            .await?;
        }

        let session = self.get_session(thread_key).await?;
        if session.harness_type != *harness_type {
            return Err(SessionStoreError::HarnessConflict {
                thread_key: thread_key.as_str().to_owned(),
                existing: session.harness_type.to_string(),
                requested: harness_type.as_ref().to_owned(),
            });
        }
        Ok(session)
    }

    pub async fn get_session(&self, thread_key: &ThreadKey) -> Result<Session, SessionStoreError> {
        let row = sqlx::query_as::<_, SessionRow>(
            r#"
            select thread_key, title, sandbox_id, sandbox_repo_cache_enabled, sandbox_repo_cache_access, sandbox_observability_enabled, harness_type, harness_thread_id, persona_id, status, iron_control_principal, proxy_labels, sandbox_last_active_at, created_at, updated_at
            from sessions
            where thread_key = $1
            "#,
        )
        .bind(thread_key.as_str())
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| SessionStoreError::NotFound {
            thread_key: thread_key.as_str().to_owned(),
        })?;

        row.try_into()
    }

    pub async fn get_session_title(
        &self,
        thread_key: &ThreadKey,
    ) -> Result<Option<String>, SessionStoreError> {
        let title = sqlx::query_scalar::<_, Option<String>>(
            r#"
            select title
            from sessions
            where thread_key = $1
            "#,
        )
        .bind(thread_key.as_str())
        .fetch_optional(&self.pool)
        .await?
        .flatten();

        Ok(title)
    }

    pub async fn append_messages(
        &self,
        thread_key: &ThreadKey,
        messages: &[SessionMessageInput],
    ) -> Result<Vec<String>, SessionStoreError> {
        let mut tx = self.pool.begin().await?;
        let mut message_ids = Vec::with_capacity(messages.len());

        for message in messages {
            let message_id = prefixed_id("msg");
            let parts = Value::Array(message.parts.clone());
            let persisted_message_id = sqlx::query_scalar::<_, String>(
                r#"
                insert into session_messages
                    (message_id, thread_key, client_message_id, role, parts, metadata)
                values ($1, $2, $3, $4, $5, $6)
                on conflict (thread_key, client_message_id)
                    where client_message_id is not null
                do update set client_message_id = excluded.client_message_id
                returning message_id
                "#,
            )
            .bind(&message_id)
            .bind(thread_key.as_str())
            .bind(message.client_message_id.as_deref())
            .bind(message.role.as_ref())
            .bind(parts)
            .bind(message.metadata.clone())
            .fetch_one(&mut *tx)
            .await?;
            message_ids.push(persisted_message_id);
        }

        tx.commit().await?;
        Ok(message_ids)
    }

    pub async fn title_generation_candidate(
        &self,
        thread_key: &ThreadKey,
    ) -> Result<Option<Vec<Value>>, SessionStoreError> {
        let rows = sqlx::query_scalar::<_, Value>(
            r#"
            select m.parts
            from sessions s
            join session_messages m on m.thread_key = s.thread_key
            where s.thread_key = $1 and s.title is null
                and m.role = $2
            order by m.created_at, m.message_id
            "#,
        )
        .bind(thread_key.as_str())
        .bind(MessageRole::User.as_ref())
        .fetch_all(&self.pool)
        .await?;

        if rows.is_empty() {
            return Ok(None);
        }

        let parts = rows
            .into_iter()
            .flat_map(|parts| match parts {
                Value::Array(parts) => parts,
                other => vec![other],
            })
            .collect();
        Ok(Some(parts))
    }

    pub async fn set_session_title_if_empty(
        &self,
        thread_key: &ThreadKey,
        title: &str,
    ) -> Result<bool, SessionStoreError> {
        let result = sqlx::query(
            r#"
            update sessions
            set title = $2, updated_at = now()
            where thread_key = $1 and title is null
            "#,
        )
        .bind(thread_key.as_str())
        .bind(title)
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected() > 0)
    }

    pub async fn list_messages(
        &self,
        thread_key: &ThreadKey,
    ) -> Result<Vec<SessionMessage>, SessionStoreError> {
        let rows = sqlx::query_as::<_, SessionMessageRow>(
            r#"
            select message_id, client_message_id, thread_key, role, parts, metadata, created_at
            from session_messages
            where thread_key = $1
            order by created_at, message_id
            "#,
        )
        .bind(thread_key.as_str())
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter().map(TryInto::try_into).collect()
    }

    pub async fn create_execution(
        &self,
        thread_key: &ThreadKey,
        idempotency_key: Option<&str>,
        metadata: Value,
    ) -> Result<CreateExecutionResult, SessionStoreError> {
        self.create_execution_with_request(thread_key, idempotency_key, metadata, empty_object())
            .await
    }

    pub async fn create_execution_with_request(
        &self,
        thread_key: &ThreadKey,
        idempotency_key: Option<&str>,
        metadata: Value,
        request: Value,
    ) -> Result<CreateExecutionResult, SessionStoreError> {
        let execution_id = prefixed_id("exe");
        let row = sqlx::query_as::<_, CreateExecutionRow>(
            r#"
            insert into session_executions
                (execution_id, thread_key, idempotency_key, status, metadata, request)
            values ($1, $2, $3, $4, $5, $6)
            on conflict (thread_key, idempotency_key)
                where idempotency_key is not null
            do update set
                idempotency_key = excluded.idempotency_key,
                request = case
                    when session_executions.request = '{}'::jsonb then excluded.request
                    else session_executions.request
                end
            returning
                execution_id = $1 as created,
                execution_id,
                idempotency_key,
                thread_key,
                status,
                metadata,
                error,
                created_at,
                updated_at,
                started_at,
                completed_at
            "#,
        )
        .bind(&execution_id)
        .bind(thread_key.as_str())
        .bind(idempotency_key)
        .bind(ExecutionStatus::Queued.as_ref())
        .bind(metadata)
        .bind(request)
        .fetch_one(&self.pool)
        .await?;

        row.try_into()
    }

    pub async fn execution_request(&self, execution_id: &str) -> Result<Value, SessionStoreError> {
        sqlx::query_scalar::<_, Value>(
            r#"
            select request
            from session_executions
            where execution_id = $1
            "#,
        )
        .bind(execution_id)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| SessionStoreError::ExecutionNotFound {
            execution_id: execution_id.to_owned(),
        })
    }

    /// Persist the execution trace context before input is delivered to the
    /// sandbox. Keeping it on the durable execution row lets recovery and
    /// steering continue the same trace after a control-plane restart.
    pub async fn set_execution_traceparent(
        &self,
        execution_id: &str,
        traceparent: &str,
    ) -> Result<(), SessionStoreError> {
        let updated = sqlx::query_scalar::<_, String>(
            r#"
            update session_executions
            set metadata = metadata || jsonb_build_object('centaur.traceparent', $2::text),
                updated_at = now()
            where execution_id = $1
            returning execution_id
            "#,
        )
        .bind(execution_id)
        .bind(traceparent)
        .fetch_optional(&self.pool)
        .await?;
        if updated.is_none() {
            return Err(SessionStoreError::ExecutionNotFound {
                execution_id: execution_id.to_owned(),
            });
        }
        Ok(())
    }

    pub async fn active_execution_for_thread(
        &self,
        thread_key: &ThreadKey,
    ) -> Result<Option<SessionExecution>, SessionStoreError> {
        let row = sqlx::query_as::<_, SessionExecutionRow>(
            r#"
            select execution_id, idempotency_key, thread_key, status, metadata, error, created_at, updated_at, started_at, completed_at
            from session_executions
            where thread_key = $1 and status in ($2, $3)
            order by created_at desc, execution_id desc
            limit 1
            "#,
        )
        .bind(thread_key.as_str())
        .bind(ExecutionStatus::Queued.as_ref())
        .bind(ExecutionStatus::Running.as_ref())
        .fetch_optional(&self.pool)
        .await?;

        row.map(TryInto::try_into).transpose()
    }

    /// Lists every execution still marked queued or running. Used at startup
    /// to adopt executions orphaned by a previous control plane process.
    pub async fn list_active_executions(&self) -> Result<Vec<SessionExecution>, SessionStoreError> {
        let rows = sqlx::query_as::<_, SessionExecutionRow>(
            r#"
            select execution_id, idempotency_key, thread_key, status, metadata, error, created_at, updated_at, started_at, completed_at
            from session_executions
            where status in ($1, $2)
            order by created_at, execution_id
            "#,
        )
        .bind(ExecutionStatus::Queued.as_ref())
        .bind(ExecutionStatus::Running.as_ref())
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter().map(TryInto::try_into).collect()
    }

    pub async fn list_active_executions_with_ownership(
        &self,
    ) -> Result<Vec<ActiveExecutionOwnership>, SessionStoreError> {
        let rows = sqlx::query_as::<_, ActiveExecutionOwnershipRow>(
            r#"
            select execution_id, idempotency_key, thread_key, status, metadata, error, created_at, updated_at, started_at, completed_at,
                   stdout_owner_id,
                   coalesce(stdout_owner_lease_expires_at > now(), false) as stdout_owner_lease_active
            from session_executions
            where status in ($1, $2)
            order by created_at, execution_id
            "#,
        )
        .bind(ExecutionStatus::Queued.as_ref())
        .bind(ExecutionStatus::Running.as_ref())
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter()
            .map(|row| {
                Ok(ActiveExecutionOwnership {
                    execution: row.execution.try_into()?,
                    stdout_owner_id: row.stdout_owner_id,
                    stdout_owner_lease_active: row.stdout_owner_lease_active,
                })
            })
            .collect()
    }

    /// The execution an idempotency key already created on a thread, if any.
    pub async fn execution_for_idempotency_key(
        &self,
        thread_key: &ThreadKey,
        idempotency_key: &str,
    ) -> Result<Option<SessionExecution>, SessionStoreError> {
        let row = sqlx::query_as::<_, SessionExecutionRow>(
            r#"
            select execution_id, idempotency_key, thread_key, status, metadata, error, created_at, updated_at, started_at, completed_at
            from session_executions
            where thread_key = $1 and idempotency_key = $2
            "#,
        )
        .bind(thread_key.as_str())
        .bind(idempotency_key)
        .fetch_optional(&self.pool)
        .await?;

        row.map(TryInto::try_into).transpose()
    }

    /// Waits for, then holds, the thread's proxy-binding lock until the
    /// returned guard is dropped. Every api-rs replica shares the lock, so a
    /// binding decision and the proxy writes that carry it out never
    /// interleave with another replica's binding for the same thread. A
    /// replica-wide permit is taken before any pool connection, so at most
    /// [`PROXY_BINDING_LOCK_CONCURRENCY`] locks are held or awaited at once.
    pub async fn lock_proxy_binding(
        &self,
        thread_key: &ThreadKey,
    ) -> Result<ProxyBindingLock, SessionStoreError> {
        let permit = self
            .proxy_binding_permits
            .clone()
            .acquire_owned()
            .await
            .expect("the proxy-binding semaphore is never closed");
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "select pg_advisory_xact_lock(hashtextextended('centaur:proxy-binding:' || $1::text, 0))",
        )
        .bind(thread_key.as_str())
        .execute(&mut *tx)
        .await?;
        Ok(ProxyBindingLock {
            _tx: tx,
            _permit: permit,
        })
    }

    pub async fn latest_execution_for_thread(
        &self,
        thread_key: &ThreadKey,
    ) -> Result<Option<SessionExecution>, SessionStoreError> {
        let row = sqlx::query_as::<_, SessionExecutionRow>(
            r#"
            select execution_id, idempotency_key, thread_key, status, metadata, error, created_at, updated_at, started_at, completed_at
            from session_executions
            where thread_key = $1
            order by created_at desc, execution_id desc
            limit 1
            "#,
        )
        .bind(thread_key.as_str())
        .fetch_optional(&self.pool)
        .await?;

        row.map(TryInto::try_into).transpose()
    }

    pub async fn mark_execution_running(
        &self,
        execution_id: &str,
    ) -> Result<ClaimExecutionResult, SessionStoreError> {
        let maybe_row = sqlx::query_as::<_, SessionExecutionRow>(
            r#"
            update session_executions
            set status = $2, started_at = coalesce(started_at, now()), updated_at = now()
            where execution_id = $1 and status = $3
            returning execution_id, idempotency_key, thread_key, status, metadata, error, created_at, updated_at, started_at, completed_at
            "#,
        )
        .bind(execution_id)
        .bind(ExecutionStatus::Running.as_ref())
        .bind(ExecutionStatus::Queued.as_ref())
        .fetch_optional(&self.pool)
        .await?;

        let Some(row) = maybe_row else {
            // The execution was not queued: a concurrent request already
            // claimed it or it reached a terminal state. Report the current
            // row without taking ownership.
            let row = sqlx::query_as::<_, SessionExecutionRow>(
                r#"
                select execution_id, idempotency_key, thread_key, status, metadata, error, created_at, updated_at, started_at, completed_at
                from session_executions
                where execution_id = $1
                "#,
            )
            .bind(execution_id)
            .fetch_one(&self.pool)
            .await?;
            return Ok(ClaimExecutionResult {
                execution: row.try_into()?,
                claimed: false,
            });
        };

        self.set_session_status(&row.thread_key, SessionStatus::Executing)
            .await?;
        Ok(ClaimExecutionResult {
            execution: row.try_into()?,
            claimed: true,
        })
    }

    pub async fn requeue_execution_if_running_without_stdout_owner(
        &self,
        execution_id: &str,
    ) -> Result<Option<SessionExecution>, SessionStoreError> {
        let row = sqlx::query_as::<_, SessionExecutionRow>(
            r#"
            update session_executions
            set status = $2, started_at = null, updated_at = now()
            where execution_id = $1
              and status = $3
              and stdout_owner_id is null
            returning execution_id, idempotency_key, thread_key, status, metadata, error, created_at, updated_at, started_at, completed_at
            "#,
        )
        .bind(execution_id)
        .bind(ExecutionStatus::Queued.as_ref())
        .bind(ExecutionStatus::Running.as_ref())
        .fetch_optional(&self.pool)
        .await?;

        let Some(row) = row else {
            return Ok(None);
        };
        self.set_session_status(&row.thread_key, SessionStatus::Idle)
            .await?;
        row.try_into().map(Some)
    }

    pub async fn sandbox_reap_state(
        &self,
        sandbox_id: &str,
    ) -> Result<SandboxReapState, SessionStoreError> {
        let (claimed_at, active_execution_since) =
            sqlx::query_as::<_, (Option<OffsetDateTime>, Option<OffsetDateTime>)>(
                r#"
            select
                (
                    select claimed_at
                    from session_warm_sandboxes
                    where sandbox_id = $1 and status = 'claimed'
                ),
                (
                    select min(coalesce(session_executions.started_at, session_executions.created_at))
                    from sessions
                    join session_executions
                      on session_executions.thread_key = sessions.thread_key
                    where sessions.sandbox_id = $1
                      and session_executions.status in ($2, $3)
                )
            "#,
            )
            .bind(sandbox_id)
            .bind(ExecutionStatus::Queued.as_ref())
            .bind(ExecutionStatus::Running.as_ref())
            .fetch_one(&self.pool)
            .await?;

        Ok(SandboxReapState {
            claimed_at: claimed_at.map(SystemTime::from),
            active_execution_since: active_execution_since.map(SystemTime::from),
        })
    }

    /// Takes a ready warm sandbox out of the pool so it can be reaped without
    /// racing a claim. Returns `false` when the sandbox is claimed, including
    /// by a claim that commits concurrently; the caller must not stop it then.
    /// Sandboxes without a ready or claimed warm row are not pool-owned and
    /// return `true`.
    pub async fn evict_unclaimed_warm_sandbox(
        &self,
        sandbox_id: &str,
    ) -> Result<bool, SessionStoreError> {
        // Locking the row with an update, rather than reading it, makes a
        // concurrent claim either finish first (status 'claimed') or skip the
        // row once it is 'evicting'.
        let status = sqlx::query_scalar::<_, String>(
            r#"
            update session_warm_sandboxes
            set
                status = case when status = 'ready' then 'evicting' else status end,
                updated_at = case when status = 'ready' then now() else updated_at end
            where sandbox_id = $1 and status in ('ready', 'claimed')
            returning status
            "#,
        )
        .bind(sandbox_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(status.as_deref() != Some("claimed"))
    }

    /// Returns whether a sandbox is durably known to be idle and safe for an
    /// unforced drain. Unknown and partially assigned sandboxes fail closed.
    pub async fn sandbox_is_idle_for_drain(
        &self,
        sandbox_id: &str,
    ) -> Result<bool, SessionStoreError> {
        let idle = sqlx::query_scalar::<_, bool>(
            r#"
            select exists (
                select 1
                from sessions
                where sessions.sandbox_id = $1
                  and not exists (
                      select 1
                      from session_executions
                      where session_executions.thread_key = sessions.thread_key
                        and session_executions.status in ($2, $3)
                  )

                union all

                select 1
                from session_warm_sandboxes
                where sandbox_id = $1 and status = 'ready'
            )
            "#,
        )
        .bind(sandbox_id)
        .bind(ExecutionStatus::Queued.as_ref())
        .bind(ExecutionStatus::Running.as_ref())
        .fetch_one(&self.pool)
        .await?;

        Ok(idle)
    }

    pub async fn claim_stdout_owner(
        &self,
        execution_id: &str,
        owner_id: &str,
        lease: Duration,
    ) -> Result<bool, SessionStoreError> {
        let lease_expires_at = stdout_lease_expires_at(lease);
        let result = sqlx::query(
            r#"
            update session_executions
            set stdout_owner_id = $2,
                stdout_owner_lease_expires_at = $3,
                updated_at = now()
            where execution_id = $1
              and status in ($4, $5)
              and (
                stdout_owner_id is null
                or stdout_owner_id = $2
                or stdout_owner_lease_expires_at < now()
              )
            "#,
        )
        .bind(execution_id)
        .bind(owner_id)
        .bind(lease_expires_at)
        .bind(ExecutionStatus::Queued.as_ref())
        .bind(ExecutionStatus::Running.as_ref())
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected() > 0)
    }

    pub async fn claim_expired_stdout_owner(
        &self,
        execution_id: &str,
        owner_id: &str,
        lease: Duration,
    ) -> Result<bool, SessionStoreError> {
        let lease_expires_at = stdout_lease_expires_at(lease);
        let result = sqlx::query(
            r#"
            update session_executions
            set stdout_owner_id = $2,
                stdout_owner_lease_expires_at = $3,
                updated_at = now()
            where execution_id = $1
              and status in ($4, $5)
              and (
                stdout_owner_id is null
                or stdout_owner_lease_expires_at < now()
              )
            "#,
        )
        .bind(execution_id)
        .bind(owner_id)
        .bind(lease_expires_at)
        .bind(ExecutionStatus::Queued.as_ref())
        .bind(ExecutionStatus::Running.as_ref())
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected() > 0)
    }

    pub async fn renew_stdout_owner(
        &self,
        execution_id: &str,
        owner_id: &str,
        lease: Duration,
    ) -> Result<bool, SessionStoreError> {
        let lease_expires_at = stdout_lease_expires_at(lease);
        let result = sqlx::query(
            r#"
            update session_executions
            set stdout_owner_lease_expires_at = $3,
                updated_at = now()
            where execution_id = $1
              and stdout_owner_id = $2
              and status in ($4, $5)
            "#,
        )
        .bind(execution_id)
        .bind(owner_id)
        .bind(lease_expires_at)
        .bind(ExecutionStatus::Queued.as_ref())
        .bind(ExecutionStatus::Running.as_ref())
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected() > 0)
    }

    pub async fn release_stdout_owner(
        &self,
        execution_id: &str,
        owner_id: &str,
    ) -> Result<bool, SessionStoreError> {
        let result = sqlx::query(
            r#"
            update session_executions
            set stdout_owner_id = null,
                stdout_owner_lease_expires_at = null,
                updated_at = now()
            where execution_id = $1 and stdout_owner_id = $2
            "#,
        )
        .bind(execution_id)
        .bind(owner_id)
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected() > 0)
    }

    pub async fn count_executions_with_stdout_owner(
        &self,
        owner_id: &str,
    ) -> Result<u64, SessionStoreError> {
        let count = sqlx::query_scalar::<_, i64>(
            r#"
            select count(*)
            from session_executions
            where stdout_owner_id = $1 and status in ($2, $3)
            "#,
        )
        .bind(owner_id)
        .bind(ExecutionStatus::Queued.as_ref())
        .bind(ExecutionStatus::Running.as_ref())
        .fetch_one(&self.pool)
        .await?;

        Ok(u64::try_from(count).unwrap_or_default())
    }

    /// Releases every active stdout-owner lease held by `owner_id` in one
    /// statement, returning the affected executions. Used by a clean
    /// control-plane shutdown so a peer's adoption scan can claim the
    /// executions immediately instead of waiting out the lease TTL.
    pub async fn release_stdout_owned_executions(
        &self,
        owner_id: &str,
    ) -> Result<Vec<ReleasedExecution>, SessionStoreError> {
        let rows = sqlx::query_as::<_, (String, String)>(
            r#"
            update session_executions
            set stdout_owner_id = null,
                stdout_owner_lease_expires_at = null,
                updated_at = now()
            where stdout_owner_id = $1 and status in ($2, $3)
            returning execution_id, thread_key
            "#,
        )
        .bind(owner_id)
        .bind(ExecutionStatus::Queued.as_ref())
        .bind(ExecutionStatus::Running.as_ref())
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter()
            .map(|(execution_id, thread_key)| {
                Ok(ReleasedExecution {
                    execution_id,
                    thread_key: parse_persisted(thread_key)?,
                })
            })
            .collect()
    }

    pub async fn complete_execution(
        &self,
        execution_id: &str,
    ) -> Result<SessionExecution, SessionStoreError> {
        let row = sqlx::query_as::<_, SessionExecutionRow>(
            r#"
            update session_executions
            set status = $2, completed_at = coalesce(completed_at, now()), updated_at = now()
            where execution_id = $1
            returning execution_id, idempotency_key, thread_key, status, metadata, error, created_at, updated_at, started_at, completed_at
            "#,
        )
        .bind(execution_id)
        .bind(ExecutionStatus::Completed.as_ref())
        .fetch_one(&self.pool)
        .await?;

        self.set_session_status(&row.thread_key, SessionStatus::Idle)
            .await?;
        row.try_into()
    }

    pub async fn complete_execution_if_active(
        &self,
        execution_id: &str,
    ) -> Result<Option<SessionExecution>, SessionStoreError> {
        let row = sqlx::query_as::<_, SessionExecutionRow>(
            r#"
            update session_executions
            set status = $2, completed_at = coalesce(completed_at, now()), updated_at = now()
            where execution_id = $1 and status in ($3, $4)
            returning execution_id, idempotency_key, thread_key, status, metadata, error, created_at, updated_at, started_at, completed_at
            "#,
        )
        .bind(execution_id)
        .bind(ExecutionStatus::Completed.as_ref())
        .bind(ExecutionStatus::Queued.as_ref())
        .bind(ExecutionStatus::Running.as_ref())
        .fetch_optional(&self.pool)
        .await?;

        let Some(row) = row else {
            return Ok(None);
        };
        self.set_session_status(&row.thread_key, SessionStatus::Idle)
            .await?;
        row.try_into().map(Some)
    }

    pub async fn complete_execution_if_active_and_stdout_owner(
        &self,
        execution_id: &str,
        owner_id: &str,
    ) -> Result<Option<SessionExecution>, SessionStoreError> {
        let row = sqlx::query_as::<_, SessionExecutionRow>(
            r#"
            update session_executions
            set status = $2,
                completed_at = coalesce(completed_at, now()),
                stdout_owner_id = null,
                stdout_owner_lease_expires_at = null,
                updated_at = now()
            where execution_id = $1
              and status in ($3, $4)
              and stdout_owner_id = $5
            returning execution_id, idempotency_key, thread_key, status, metadata, error, created_at, updated_at, started_at, completed_at
            "#,
        )
        .bind(execution_id)
        .bind(ExecutionStatus::Completed.as_ref())
        .bind(ExecutionStatus::Queued.as_ref())
        .bind(ExecutionStatus::Running.as_ref())
        .bind(owner_id)
        .fetch_optional(&self.pool)
        .await?;

        let Some(row) = row else {
            return Ok(None);
        };
        self.set_session_status(&row.thread_key, SessionStatus::Idle)
            .await?;
        row.try_into().map(Some)
    }

    pub async fn fail_execution(
        &self,
        execution_id: &str,
        error: &str,
    ) -> Result<SessionExecution, SessionStoreError> {
        let row = sqlx::query_as::<_, SessionExecutionRow>(
            r#"
            update session_executions
            set status = $2, error = $3, completed_at = coalesce(completed_at, now()), updated_at = now()
            where execution_id = $1
            returning execution_id, idempotency_key, thread_key, status, metadata, error, created_at, updated_at, started_at, completed_at
            "#,
        )
        .bind(execution_id)
        .bind(ExecutionStatus::Failed.as_ref())
        .bind(error)
        .fetch_one(&self.pool)
        .await?;

        self.set_session_status(&row.thread_key, SessionStatus::Failed)
            .await?;
        row.try_into()
    }

    pub async fn fail_execution_if_active(
        &self,
        execution_id: &str,
        error: &str,
    ) -> Result<Option<SessionExecution>, SessionStoreError> {
        let row = sqlx::query_as::<_, SessionExecutionRow>(
            r#"
            update session_executions
            set status = $2, error = $3, completed_at = coalesce(completed_at, now()), updated_at = now()
            where execution_id = $1 and status in ($4, $5)
            returning execution_id, idempotency_key, thread_key, status, metadata, error, created_at, updated_at, started_at, completed_at
            "#,
        )
        .bind(execution_id)
        .bind(ExecutionStatus::Failed.as_ref())
        .bind(error)
        .bind(ExecutionStatus::Queued.as_ref())
        .bind(ExecutionStatus::Running.as_ref())
        .fetch_optional(&self.pool)
        .await?;

        let Some(row) = row else {
            return Ok(None);
        };
        self.set_session_status(&row.thread_key, SessionStatus::Failed)
            .await?;
        row.try_into().map(Some)
    }

    pub async fn fail_execution_if_active_and_stdout_owner(
        &self,
        execution_id: &str,
        owner_id: &str,
        error: &str,
    ) -> Result<Option<SessionExecution>, SessionStoreError> {
        let row = sqlx::query_as::<_, SessionExecutionRow>(
            r#"
            update session_executions
            set status = $2,
                error = $3,
                completed_at = coalesce(completed_at, now()),
                stdout_owner_id = null,
                stdout_owner_lease_expires_at = null,
                updated_at = now()
            where execution_id = $1
              and status in ($4, $5)
              and stdout_owner_id = $6
            returning execution_id, idempotency_key, thread_key, status, metadata, error, created_at, updated_at, started_at, completed_at
            "#,
        )
        .bind(execution_id)
        .bind(ExecutionStatus::Failed.as_ref())
        .bind(error)
        .bind(ExecutionStatus::Queued.as_ref())
        .bind(ExecutionStatus::Running.as_ref())
        .bind(owner_id)
        .fetch_optional(&self.pool)
        .await?;

        let Some(row) = row else {
            return Ok(None);
        };
        self.set_session_status(&row.thread_key, SessionStatus::Failed)
            .await?;
        row.try_into().map(Some)
    }

    pub async fn cancel_execution_if_active_and_stdout_owner(
        &self,
        execution_id: &str,
        owner_id: &str,
        reason: &str,
    ) -> Result<Option<SessionExecution>, SessionStoreError> {
        let row = sqlx::query_as::<_, SessionExecutionRow>(
            r#"
            update session_executions
            set status = $2,
                error = $3,
                completed_at = coalesce(completed_at, now()),
                stdout_owner_id = null,
                stdout_owner_lease_expires_at = null,
                updated_at = now()
            where execution_id = $1
              and status in ($4, $5)
              and stdout_owner_id = $6
            returning execution_id, idempotency_key, thread_key, status, metadata, error, created_at, updated_at, started_at, completed_at
            "#,
        )
        .bind(execution_id)
        .bind(ExecutionStatus::Cancelled.as_ref())
        .bind(reason)
        .bind(ExecutionStatus::Queued.as_ref())
        .bind(ExecutionStatus::Running.as_ref())
        .bind(owner_id)
        .fetch_optional(&self.pool)
        .await?;

        let Some(row) = row else {
            return Ok(None);
        };
        self.set_session_status(&row.thread_key, SessionStatus::Idle)
            .await?;
        row.try_into().map(Some)
    }

    pub async fn append_event(
        &self,
        thread_key: &ThreadKey,
        execution_id: Option<&str>,
        event_type: &str,
        payload: Value,
    ) -> Result<SessionEvent, SessionStoreError> {
        insert_session_event(&self.pool, thread_key, execution_id, event_type, payload)
            .await?
            .try_into()
    }

    /// Appends an event for a queued or running execution unless one of the
    /// same type was appended for it within `within`. The per-thread event lock
    /// serializes the check with concurrent appends, so competing api-rs
    /// replicas publish once and nothing lands after the terminal event.
    pub async fn append_active_execution_event_unless_recent(
        &self,
        thread_key: &ThreadKey,
        execution_id: &str,
        event_type: &str,
        payload: Value,
        within: Duration,
    ) -> Result<Option<SessionEvent>, SessionStoreError> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "select pg_advisory_xact_lock(hashtextextended('centaur:session-events:' || $1::text, 0))",
        )
        .bind(thread_key.as_str())
        .execute(&mut *tx)
        .await?;
        let allowed = sqlx::query_scalar::<_, bool>(
            r#"
            select exists (
                select 1
                from session_executions
                where execution_id = $1
                  and thread_key = $4
                  and status in ($5, $6)
            ) and not exists (
                select 1
                from session_events
                where execution_id = $1
                  and event_type = $2
                  and created_at > clock_timestamp() - make_interval(secs => $3)
            )
            "#,
        )
        .bind(execution_id)
        .bind(event_type)
        .bind(within.as_secs_f64())
        .bind(thread_key.as_str())
        .bind(ExecutionStatus::Queued.as_ref())
        .bind(ExecutionStatus::Running.as_ref())
        .fetch_one(&mut *tx)
        .await?;
        if !allowed {
            tx.commit().await?;
            return Ok(None);
        }
        let row = insert_session_event(
            &mut *tx,
            thread_key,
            Some(execution_id),
            event_type,
            payload,
        )
        .await?;
        tx.commit().await?;
        row.try_into().map(Some)
    }

    pub async fn append_event_if_stdout_owner(
        &self,
        thread_key: &ThreadKey,
        execution_id: &str,
        owner_id: &str,
        lease: Duration,
        event_type: &str,
        payload: Value,
    ) -> Result<Option<SessionEvent>, SessionStoreError> {
        let lease_expires_at = stdout_lease_expires_at(lease);
        let mut tx = self.pool.begin().await?;
        let result = sqlx::query(
            r#"
            update session_executions
            set stdout_owner_lease_expires_at = $3,
                updated_at = now()
            where execution_id = $1
              and stdout_owner_id = $2
              and status in ($4, $5)
              and thread_key = $6
            "#,
        )
        .bind(execution_id)
        .bind(owner_id)
        .bind(lease_expires_at)
        .bind(ExecutionStatus::Queued.as_ref())
        .bind(ExecutionStatus::Running.as_ref())
        .bind(thread_key.as_str())
        .execute(&mut *tx)
        .await?;

        if result.rows_affected() == 0 {
            tx.commit().await?;
            return Ok(None);
        }

        let row = insert_session_event(
            &mut *tx,
            thread_key,
            Some(execution_id),
            event_type,
            payload,
        )
        .await?;

        tx.commit().await?;
        row.try_into().map(Some)
    }

    pub async fn list_events_after(
        &self,
        thread_key: &ThreadKey,
        after_event_id: i64,
        execution_id: Option<&str>,
        limit: i64,
    ) -> Result<Vec<SessionEvent>, SessionStoreError> {
        let rows = sqlx::query_as::<_, SessionEventRow>(
            r#"
            select event_id, thread_key, execution_id, event_type, payload, created_at
            from session_events
            where thread_key = $1
              and event_id > $2
              and ($3::text is null or execution_id = $3)
            order by event_id
            limit $4
            "#,
        )
        .bind(thread_key.as_str())
        .bind(after_event_id)
        .bind(execution_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter().map(TryInto::try_into).collect()
    }

    pub async fn execution_event_exists(
        &self,
        execution_id: &str,
        event_type: &str,
    ) -> Result<bool, SessionStoreError> {
        let exists = sqlx::query_scalar::<_, bool>(
            r#"
            select exists (
                select 1
                from session_events
                where execution_id = $1
                  and event_type = $2
                limit 1
            )
            "#,
        )
        .bind(execution_id)
        .bind(event_type)
        .fetch_one(&self.pool)
        .await?;

        Ok(exists)
    }

    pub async fn list_referenced_sandbox_ids(&self) -> Result<Vec<String>, SessionStoreError> {
        let rows = sqlx::query_scalar::<_, String>(
            r#"
            select sandbox_id
            from sessions
            where sandbox_id is not null

            union

            select sandbox_id
            from session_warm_sandboxes
            where status in ('ready', 'claimed', 'evicting')
            "#,
        )
        .fetch_all(&self.pool)
        .await?;

        Ok(rows)
    }

    pub async fn list_idle_sandbox_candidates(
        &self,
        idle_backstop: Duration,
    ) -> Result<Vec<IdleSandboxCandidate>, SessionStoreError> {
        let rows = sqlx::query_as::<_, IdleSandboxCandidateRow>(
            r#"
            select
                s.thread_key,
                s.sandbox_id as sandbox_id,
                latest.execution_id,
                latest.idle_timeout_ms,
                greatest(
                    coalesce(s.sandbox_last_active_at, latest.completed_at),
                    latest.completed_at
                ) as last_active_at
            from sessions s
            cross join lateral (
                select
                    execution_id,
                    status,
                    completed_at,
                    metadata -> 'idle_timeout_ms' as idle_timeout_ms
                from session_executions
                where thread_key = s.thread_key
                order by created_at desc, execution_id desc
                limit 1
            ) latest
            where s.sandbox_id is not null
              and latest.status in ('completed', 'failed', 'cancelled')
              and latest.completed_at is not null
              and not exists (
                  select 1
                  from session_executions active
                  where active.thread_key = s.thread_key
                    and active.status in ('queued', 'running')
              )
            order by latest.completed_at, s.thread_key
            "#,
        )
        .fetch_all(&self.pool)
        .await?;

        let now = OffsetDateTime::now_utc();
        rows.into_iter()
            .filter_map(|row| idle_candidate_from_row(row, idle_backstop, now).transpose())
            .collect()
    }

    /// Whether the manually installed retention index is ready for queries.
    pub async fn stdout_retention_index_is_valid(&self) -> Result<bool, SessionStoreError> {
        Ok(sqlx::query_scalar(
            r#"
            select exists (
                select 1
                from pg_catalog.pg_index
                where indexrelid = to_regclass('session_events_stdout_created_at_idx')
                  and indrelid = 'session_events'::regclass
                  and indisvalid
                  and indisready
                  and indislive
            )
            "#,
        )
        .fetch_one(&self.pool)
        .await?)
    }

    /// Deletes one batch of `session.output.line` events older than `cutoff`,
    /// returning how many rows went. Other event types are preserved. Returns
    /// fewer than `batch_limit` when no more eligible, unlocked rows remain.
    ///
    /// Batched rather than a single statement because this table is the largest
    /// in the schema — a deployment can accumulate millions of rows before
    /// retention is first switched on, and one unbounded delete would hold locks
    /// and bloat the table for the duration.
    ///
    /// An execution's output is eligible only after its completion time passes
    /// the cutoff, preserving early output for the full retention window after
    /// completion. Events without an execution are eligible by event age alone.
    pub async fn delete_stdout_events_older_than(
        &self,
        cutoff: std::time::SystemTime,
        batch_limit: i64,
    ) -> Result<u64, SessionStoreError> {
        let cutoff = OffsetDateTime::from(cutoff);
        let result = sqlx::query(
            r#"
            with doomed as (
                select e.event_id
                from session_events e
                left join session_executions x on x.execution_id = e.execution_id
                where e.created_at < $1
                  and e.event_type = 'session.output.line'
                  and (
                      e.execution_id is null
                      or x.completed_at < $1
                )
                order by e.created_at
                limit $2
                for update of e skip locked
            )
            delete from session_events
            where event_id in (select event_id from doomed)
            "#,
        )
        .bind(cutoff)
        .bind(batch_limit)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    pub async fn list_workflow_owned_sandboxes(
        &self,
        workflow_run_id: &str,
    ) -> Result<Vec<WorkflowOwnedSandbox>, SessionStoreError> {
        let rows = sqlx::query_as::<_, WorkflowOwnedSandboxRow>(
            r#"
            select thread_key, sandbox_id as sandbox_id
            from sessions
            where sandbox_id is not null
              and metadata->>'workflow_owned_thread' = 'true'
              and metadata->>'workflow_run_id' = $1
            order by thread_key
            "#,
        )
        .bind(workflow_run_id)
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter().map(TryInto::try_into).collect()
    }

    pub async fn update_sandbox_id(
        &self,
        thread_key: &ThreadKey,
        sandbox_id: Option<&str>,
    ) -> Result<Session, SessionStoreError> {
        let row = sqlx::query_as::<_, SessionRow>(
            r#"
            update sessions
            set
                sandbox_id = $2,
                sandbox_repo_cache_enabled = null,
                sandbox_repo_cache_access = null,
                sandbox_observability_enabled = null,
                sandbox_last_active_at = case
                    when $2::text is null then null
                    else now()
                end,
                updated_at = now()
            where thread_key = $1
            returning thread_key, title, sandbox_id, sandbox_repo_cache_enabled, sandbox_repo_cache_access, sandbox_observability_enabled, harness_type, harness_thread_id, persona_id, status, iron_control_principal, proxy_labels, sandbox_last_active_at, created_at, updated_at
            "#,
        )
        .bind(thread_key.as_str())
        .bind(sandbox_id)
        .fetch_one(&self.pool)
        .await?;

        row.try_into()
    }

    pub async fn update_sandbox_assignment(
        &self,
        thread_key: &ThreadKey,
        sandbox_id: &str,
        capabilities: &SandboxCapabilities,
    ) -> Result<Session, SessionStoreError> {
        let row = sqlx::query_as::<_, SessionRow>(
            r#"
            update sessions
            set
                sandbox_id = $2,
                sandbox_repo_cache_enabled = $3,
                sandbox_repo_cache_access = $4,
                sandbox_observability_enabled = $5,
                sandbox_last_active_at = now(),
                -- A legacy nanocodex session becomes Codex with its new sandbox
                -- (see LEGACY_NANOCODEX_HARNESS). Both cases read the old row.
                harness_type = case
                    when harness_type = 'nanocodex' then 'codex'
                    else harness_type
                end,
                harness_thread_id = case
                    when harness_type = 'nanocodex' then null
                    else harness_thread_id
                end,
                updated_at = now()
            where thread_key = $1
            returning thread_key, title, sandbox_id, sandbox_repo_cache_enabled, sandbox_repo_cache_access, sandbox_observability_enabled, harness_type, harness_thread_id, persona_id, status, iron_control_principal, proxy_labels, sandbox_last_active_at, created_at, updated_at
            "#,
        )
        .bind(thread_key.as_str())
        .bind(sandbox_id)
        .bind(capabilities.repo_cache_enabled())
        .bind(capabilities.repo_cache.as_str())
        .bind(capabilities.observability_enabled)
        .fetch_one(&self.pool)
        .await?;

        row.try_into()
    }

    pub async fn clear_sandbox_id_if_matches(
        &self,
        thread_key: &ThreadKey,
        sandbox_id: &str,
    ) -> Result<bool, SessionStoreError> {
        let result = sqlx::query(
            r#"
            update sessions
            set
                sandbox_id = null,
                sandbox_repo_cache_enabled = null,
                sandbox_repo_cache_access = null,
                sandbox_observability_enabled = null,
                sandbox_last_active_at = null,
                updated_at = now()
            where thread_key = $1 and sandbox_id = $2
            "#,
        )
        .bind(thread_key.as_str())
        .bind(sandbox_id)
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected() > 0)
    }

    /// Detach the session's sandbox when no turn is queued or running, and
    /// return the detached id (`None` if the session had no sandbox). Its
    /// warm-pool row, if any, leaves the pool in the same transaction so the
    /// detached sandbox is unreferenced even if the caller never stops it.
    /// A workflow-owned session is refused: its run keeps the sandbox between
    /// agent steps and stops it when the run ends. Locking
    /// the session row blocks a concurrent execution insert at its foreign-key
    /// check, so a new turn either is seen here and refused, or starts after
    /// the detach and provisions a fresh sandbox.
    pub async fn detach_idle_session_sandbox(
        &self,
        thread_key: &ThreadKey,
    ) -> Result<Option<String>, SessionStoreError> {
        let mut tx = self.pool.begin().await?;
        let (sandbox_id, workflow_owned) = sqlx::query_as::<_, (Option<String>, bool)>(
            r#"
            select sandbox_id, coalesce(metadata->>'workflow_owned_thread' = 'true', false)
            from sessions
            where thread_key = $1
            for update
            "#,
        )
        .bind(thread_key.as_str())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| SessionStoreError::NotFound {
            thread_key: thread_key.as_str().to_owned(),
        })?;
        if workflow_owned {
            return Err(SessionStoreError::WorkflowOwnedSandbox {
                thread_key: thread_key.as_str().to_owned(),
            });
        }
        let active = sqlx::query_scalar::<_, String>(
            r#"
            select execution_id
            from session_executions
            where thread_key = $1 and status in ($2, $3)
            limit 1
            "#,
        )
        .bind(thread_key.as_str())
        .bind(ExecutionStatus::Queued.as_ref())
        .bind(ExecutionStatus::Running.as_ref())
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(execution_id) = active {
            return Err(SessionStoreError::ExecutionActive {
                thread_key: thread_key.as_str().to_owned(),
                execution_id,
            });
        }
        let Some(sandbox_id) = sandbox_id else {
            return Ok(None);
        };
        sqlx::query(
            r#"
            update sessions
            set
                sandbox_id = null,
                sandbox_repo_cache_enabled = null,
                sandbox_repo_cache_access = null,
                sandbox_observability_enabled = null,
                sandbox_last_active_at = null,
                updated_at = now()
            where thread_key = $1
            "#,
        )
        .bind(thread_key.as_str())
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            r#"
            update session_warm_sandboxes
            set status = 'failed', last_error = 'session sandbox released', updated_at = now()
            where sandbox_id = $1
            "#,
        )
        .bind(&sandbox_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(sandbox_id))
    }

    /// Move an existing session onto a different harness. Clears the sandbox
    /// and harness thread state (they belong to the old harness) and resets
    /// the session to idle; messages and events are preserved. The persona is
    /// deliberately preserved for the lifetime of the session.
    pub async fn switch_session_harness(
        &self,
        thread_key: &ThreadKey,
        harness_type: &HarnessType,
    ) -> Result<Session, SessionStoreError> {
        let row = sqlx::query_as::<_, SessionRow>(
            r#"
            update sessions
            set harness_type = $2,
                harness_thread_id = null,
                sandbox_id = null,
                sandbox_repo_cache_enabled = null,
                sandbox_repo_cache_access = null,
                sandbox_observability_enabled = null,
                sandbox_last_active_at = null,
                status = $3,
                updated_at = now()
            where thread_key = $1
            returning thread_key, title, sandbox_id, sandbox_repo_cache_enabled, sandbox_repo_cache_access, sandbox_observability_enabled, harness_type, harness_thread_id, persona_id, status, iron_control_principal, proxy_labels, sandbox_last_active_at, created_at, updated_at
            "#,
        )
        .bind(thread_key.as_str())
        .bind(harness_type.as_ref())
        .bind(SessionStatus::Idle.as_ref())
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| SessionStoreError::NotFound {
            thread_key: thread_key.as_str().to_owned(),
        })?;

        row.try_into()
    }

    pub async fn set_iron_control_principal(
        &self,
        thread_key: &ThreadKey,
        iron_control_principal: Option<&str>,
    ) -> Result<Session, SessionStoreError> {
        let row = sqlx::query_as::<_, SessionRow>(
            r#"
            update sessions
            set iron_control_principal = $2, updated_at = now()
            where thread_key = $1
            returning thread_key, title, sandbox_id, sandbox_repo_cache_enabled, sandbox_repo_cache_access, sandbox_observability_enabled, harness_type, harness_thread_id, persona_id, status, iron_control_principal, proxy_labels, sandbox_last_active_at, created_at, updated_at
            "#,
        )
        .bind(thread_key.as_str())
        .bind(iron_control_principal)
        .fetch_one(&self.pool)
        .await?;

        row.try_into()
    }

    /// Bind a principal to a session without allowing an existing binding to
    /// change. The conditional update makes concurrent first bindings atomic:
    /// one caller wins, and a caller selecting a different principal receives
    /// a conflict instead of rebinding the session.
    pub async fn bind_iron_control_principal(
        &self,
        thread_key: &ThreadKey,
        iron_control_principal: &str,
    ) -> Result<Session, SessionStoreError> {
        let row = sqlx::query_as::<_, SessionRow>(
            r#"
            update sessions
            set iron_control_principal = $2, updated_at = now()
            where thread_key = $1
              and (iron_control_principal is null or iron_control_principal = $2)
            returning thread_key, title, sandbox_id, sandbox_repo_cache_enabled, sandbox_repo_cache_access, sandbox_observability_enabled, harness_type, harness_thread_id, persona_id, status, iron_control_principal, proxy_labels, sandbox_last_active_at, created_at, updated_at
            "#,
        )
        .bind(thread_key.as_str())
        .bind(iron_control_principal)
        .fetch_optional(&self.pool)
        .await?;

        if let Some(row) = row {
            return row.try_into();
        }

        let session = self.get_session(thread_key).await?;
        match session.iron_control_principal {
            Some(existing) => Err(SessionStoreError::PrincipalConflict {
                thread_key: thread_key.as_str().to_owned(),
                existing,
                requested: iron_control_principal.to_owned(),
            }),
            None => Err(SessionStoreError::InvalidPersistedValue(format!(
                "session {} remained unbound after principal binding",
                thread_key.as_str()
            ))),
        }
    }

    pub async fn insert_ready_warm_sandbox(
        &self,
        sandbox_id: &str,
        workload_key: &str,
    ) -> Result<(), SessionStoreError> {
        sqlx::query(
            r#"
            insert into session_warm_sandboxes (sandbox_id, workload_key, status)
            values ($1, $2, 'ready')
            "#,
        )
        .bind(sandbox_id)
        .bind(workload_key)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn count_ready_warm_sandboxes(
        &self,
        workload_key: &str,
    ) -> Result<i64, SessionStoreError> {
        let count = sqlx::query_scalar::<_, i64>(
            r#"
            select count(*)::bigint
            from session_warm_sandboxes
            where workload_key = $1 and status = 'ready'
            "#,
        )
        .bind(workload_key)
        .fetch_one(&self.pool)
        .await?;
        Ok(count)
    }

    pub async fn list_ready_warm_sandbox_ids(&self) -> Result<Vec<String>, SessionStoreError> {
        let sandbox_ids = sqlx::query_scalar::<_, String>(
            r#"
            select sandbox_id
            from session_warm_sandboxes
            where status = 'ready'
            order by created_at, sandbox_id
            "#,
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(sandbox_ids)
    }

    /// Ready warm sandboxes, older than `min_age`, whose workload key is not
    /// one of `workload_keys`: left over from a removed pool or a previous
    /// sandbox spec, so no claim can ever take them.
    pub async fn list_unclaimable_ready_warm_sandbox_ids(
        &self,
        workload_keys: &[String],
        min_age: Duration,
    ) -> Result<Vec<String>, SessionStoreError> {
        let sandbox_ids = sqlx::query_scalar::<_, String>(
            r#"
            select sandbox_id
            from session_warm_sandboxes
            where status = 'ready'
              and workload_key <> all($1)
              and created_at <= now() - ($2::float8 * interval '1 second')
            order by created_at, sandbox_id
            "#,
        )
        .bind(workload_keys)
        .bind(min_age.as_secs_f64())
        .fetch_all(&self.pool)
        .await?;
        Ok(sandbox_ids)
    }

    pub async fn claim_ready_warm_sandbox(
        &self,
        workload_key: &str,
        thread_key: &str,
    ) -> Result<Option<String>, SessionStoreError> {
        let sandbox_id = sqlx::query_scalar::<_, String>(
            r#"
            with candidate as (
                select sandbox_id
                from session_warm_sandboxes
                where workload_key = $1 and status = 'ready'
                order by created_at, sandbox_id
                for update skip locked
                limit 1
            )
            update session_warm_sandboxes warm
            set
                status = 'claimed',
                claimed_thread_key = $2,
                claimed_at = now(),
                updated_at = now()
            from candidate
            where warm.sandbox_id = candidate.sandbox_id
            returning warm.sandbox_id
            "#,
        )
        .bind(workload_key)
        .bind(thread_key)
        .fetch_optional(&self.pool)
        .await?;
        Ok(sandbox_id)
    }

    pub async fn list_stale_evicting_warm_sandbox_ids(
        &self,
        min_age: Duration,
    ) -> Result<Vec<String>, SessionStoreError> {
        let rows = sqlx::query_scalar::<_, String>(
            r#"
            select sandbox_id
            from session_warm_sandboxes
            where status = 'evicting'
              and updated_at <= now() - ($1::float8 * interval '1 second')
            order by updated_at, sandbox_id
            "#,
        )
        .bind(min_age.as_secs_f64())
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    pub async fn mark_warm_sandbox_failed(
        &self,
        sandbox_id: &str,
        error: &str,
    ) -> Result<(), SessionStoreError> {
        sqlx::query(
            r#"
            update session_warm_sandboxes
            set status = 'failed', last_error = $2, updated_at = now()
            where sandbox_id = $1
            "#,
        )
        .bind(sandbox_id)
        .bind(error)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn update_harness_thread_id(
        &self,
        thread_key: &ThreadKey,
        harness_thread_id: Option<&str>,
    ) -> Result<Session, SessionStoreError> {
        let row = sqlx::query_as::<_, SessionRow>(
            r#"
            update sessions
            set harness_thread_id = $2, updated_at = now()
            where thread_key = $1
            returning thread_key, title, sandbox_id, sandbox_repo_cache_enabled, sandbox_repo_cache_access, sandbox_observability_enabled, harness_type, harness_thread_id, persona_id, status, iron_control_principal, proxy_labels, sandbox_last_active_at, created_at, updated_at
            "#,
        )
        .bind(thread_key.as_str())
        .bind(harness_thread_id)
        .fetch_one(&self.pool)
        .await?;

        row.try_into()
    }

    pub async fn touch_session_sandbox_activity(
        &self,
        thread_key: &ThreadKey,
    ) -> Result<bool, SessionStoreError> {
        let result = sqlx::query(
            r#"
            update sessions
            set sandbox_last_active_at = now()
            where thread_key = $1 and sandbox_id is not null
            "#,
        )
        .bind(thread_key.as_str())
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected() > 0)
    }

    pub async fn touch_sandbox_activity(
        &self,
        thread_key: &ThreadKey,
        sandbox_id: &str,
    ) -> Result<bool, SessionStoreError> {
        let result = sqlx::query(
            r#"
            update sessions
            set sandbox_last_active_at = now()
            where thread_key = $1 and sandbox_id = $2
            "#,
        )
        .bind(thread_key.as_str())
        .bind(sandbox_id)
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected() > 0)
    }

    async fn set_session_status(
        &self,
        thread_key: &str,
        status: SessionStatus,
    ) -> Result<(), SessionStoreError> {
        sqlx::query(
            r#"
            update sessions
            set status = $2, updated_at = now()
            where thread_key = $1
            "#,
        )
        .bind(thread_key)
        .bind(status.as_ref())
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

pub struct SessionEventListener {
    listener: PgListener,
}

impl SessionEventListener {
    pub async fn recv(&mut self) -> Result<SessionEventNotification, SessionStoreError> {
        loop {
            let notification = self.listener.recv().await?;
            if notification.channel() != SESSION_EVENTS_CHANNEL {
                continue;
            }

            let payload = notification.payload();
            return serde_json::from_str(payload).map_err(|error| {
                SessionStoreError::InvalidNotification {
                    channel: notification.channel().to_owned(),
                    payload: payload.to_owned(),
                    error,
                }
            });
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct SessionEventNotification {
    pub thread_key: String,
    pub event_id: i64,
}

#[derive(Debug, Error)]
pub enum SessionStoreError {
    #[error("session not found for thread_key {thread_key}")]
    NotFound { thread_key: String },
    #[error(
        "session {thread_key} already exists with harness_type {existing}, requested {requested}"
    )]
    HarnessConflict {
        thread_key: String,
        existing: String,
        requested: String,
    },
    #[error("session {thread_key} already exists with principal {existing}, requested {requested}")]
    PrincipalConflict {
        thread_key: String,
        existing: String,
        requested: String,
    },
    #[error("invalid persisted value: {0}")]
    InvalidPersistedValue(String),
    #[error("session execution not found for execution_id {execution_id}")]
    ExecutionNotFound { execution_id: String },
    #[error("session {thread_key} has an active execution {execution_id}")]
    ExecutionActive {
        thread_key: String,
        execution_id: String,
    },
    #[error("session {thread_key} sandbox is owned by its workflow run")]
    WorkflowOwnedSandbox { thread_key: String },
    #[error("invalid notification payload on {channel}: {payload}: {error}")]
    InvalidNotification {
        channel: String,
        payload: String,
        error: serde_json::Error,
    },
    #[error(transparent)]
    Sqlx(#[from] sqlx::Error),
    #[error(transparent)]
    Migrate(#[from] sqlx::migrate::MigrateError),
    #[error(
        "database was migrated with the {applied} text search backend, but {configured} is configured"
    )]
    TextSearchBackendMismatch {
        configured: TextSearchBackend,
        applied: TextSearchBackend,
    },
    #[error(
        "database has ParadeDB BM25 indexes ({}) from before text search backends were selectable; configure the paradedb text search backend",
        indexes.join(", ")
    )]
    Bm25IndexesPresent { indexes: Vec<String> },
}

/// Harness type of sessions created before the nanocodex harness was removed.
/// Such rows are left in place: they load as Codex sessions with no harness
/// thread or sandbox (Codex cannot resume a Nanocodex run, and the old sandbox
/// runs the removed harness), and `update_sandbox_assignment` rewrites them to
/// Codex once a new sandbox is assigned.
const LEGACY_NANOCODEX_HARNESS: &str = "nanocodex";

#[derive(Debug, FromRow)]
struct SessionRow {
    thread_key: String,
    title: Option<String>,
    sandbox_id: Option<String>,
    sandbox_repo_cache_enabled: Option<bool>,
    sandbox_repo_cache_access: Option<String>,
    sandbox_observability_enabled: Option<bool>,
    harness_type: String,
    harness_thread_id: Option<String>,
    persona_id: Option<String>,
    status: String,
    iron_control_principal: Option<String>,
    proxy_labels: Json<BTreeMap<String, String>>,
    sandbox_last_active_at: Option<OffsetDateTime>,
    created_at: OffsetDateTime,
    updated_at: OffsetDateTime,
}

impl TryFrom<SessionRow> for Session {
    type Error = SessionStoreError;

    fn try_from(mut row: SessionRow) -> Result<Self, Self::Error> {
        if row.harness_type == LEGACY_NANOCODEX_HARNESS {
            row.harness_type = HarnessType::Codex.to_string();
            row.harness_thread_id = None;
            row.sandbox_id = None;
            row.sandbox_repo_cache_enabled = None;
            row.sandbox_repo_cache_access = None;
            row.sandbox_observability_enabled = None;
            row.sandbox_last_active_at = None;
        }
        Ok(Self {
            thread_key: parse_persisted(row.thread_key)?,
            title: row.title,
            sandbox_id: row.sandbox_id,
            sandbox_capabilities: match (
                row.sandbox_repo_cache_enabled,
                row.sandbox_repo_cache_access,
                row.sandbox_observability_enabled,
            ) {
                (Some(repo_cache_enabled), repo_cache_access, Some(observability_enabled)) => {
                    Some(SandboxCapabilities {
                        repo_cache: repo_cache_access
                            .as_deref()
                            .and_then(SandboxRepoCacheAccess::parse)
                            .unwrap_or_else(|| {
                                SandboxRepoCacheAccess::from_legacy_enabled(repo_cache_enabled)
                            }),
                        observability_enabled,
                    })
                }
                _ => None,
            },
            harness_type: parse_persisted(row.harness_type)?,
            harness_thread_id: row.harness_thread_id,
            persona_id: row.persona_id,
            status: parse_persisted(row.status)?,
            iron_control_principal: row.iron_control_principal,
            proxy_labels: row.proxy_labels.0,
            sandbox_last_active_at: row.sandbox_last_active_at,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }
}

#[derive(Debug, FromRow)]
struct SessionMessageRow {
    message_id: String,
    client_message_id: Option<String>,
    thread_key: String,
    role: String,
    parts: Value,
    metadata: Value,
    created_at: OffsetDateTime,
}

impl TryFrom<SessionMessageRow> for SessionMessage {
    type Error = SessionStoreError;

    fn try_from(row: SessionMessageRow) -> Result<Self, Self::Error> {
        let parts = match row.parts {
            Value::Array(parts) => parts,
            other => vec![other],
        };
        Ok(Self {
            message_id: row.message_id,
            client_message_id: row.client_message_id,
            thread_key: parse_persisted(row.thread_key)?,
            role: parse_persisted(row.role)?,
            parts,
            metadata: row.metadata,
            created_at: row.created_at,
        })
    }
}

#[derive(Debug, FromRow)]
struct SessionExecutionRow {
    execution_id: String,
    idempotency_key: Option<String>,
    thread_key: String,
    status: String,
    metadata: Value,
    error: Option<String>,
    created_at: OffsetDateTime,
    updated_at: OffsetDateTime,
    started_at: Option<OffsetDateTime>,
    completed_at: Option<OffsetDateTime>,
}

#[derive(Debug, FromRow)]
struct ActiveExecutionOwnershipRow {
    #[sqlx(flatten)]
    execution: SessionExecutionRow,
    stdout_owner_id: Option<String>,
    stdout_owner_lease_active: bool,
}

#[derive(Debug, FromRow)]
struct IdleSandboxCandidateRow {
    thread_key: String,
    sandbox_id: String,
    execution_id: String,
    idle_timeout_ms: Option<Value>,
    last_active_at: OffsetDateTime,
}

fn idle_candidate_from_row(
    row: IdleSandboxCandidateRow,
    idle_backstop: Duration,
    now: OffsetDateTime,
) -> Result<Option<IdleSandboxCandidate>, SessionStoreError> {
    let idle_timeout = effective_idle_timeout(row.idle_timeout_ms.as_ref(), idle_backstop);
    if !idle_deadline_elapsed(row.last_active_at, idle_timeout, now) {
        return Ok(None);
    }
    Ok(Some(IdleSandboxCandidate {
        thread_key: parse_persisted(row.thread_key)?,
        sandbox_id: row.sandbox_id,
        execution_id: row.execution_id,
        idle_timeout,
    }))
}

fn effective_idle_timeout(idle_timeout_ms: Option<&Value>, idle_backstop: Duration) -> Duration {
    idle_timeout_ms
        .and_then(Value::as_u64)
        .filter(|value| *value > 0)
        .map(Duration::from_millis)
        .unwrap_or_else(|| std::cmp::max(idle_backstop, Duration::from_millis(1)))
}

fn idle_deadline_elapsed(
    completed_at: OffsetDateTime,
    idle_timeout: Duration,
    now: OffsetDateTime,
) -> bool {
    let elapsed = now - completed_at;
    if elapsed.is_negative() {
        return false;
    }
    elapsed.whole_nanoseconds() >= idle_timeout.as_nanos() as i128
}

#[derive(Debug, FromRow)]
struct WorkflowOwnedSandboxRow {
    thread_key: String,
    sandbox_id: String,
}

impl TryFrom<WorkflowOwnedSandboxRow> for WorkflowOwnedSandbox {
    type Error = SessionStoreError;

    fn try_from(row: WorkflowOwnedSandboxRow) -> Result<Self, Self::Error> {
        Ok(Self {
            thread_key: parse_persisted(row.thread_key)?,
            sandbox_id: row.sandbox_id,
        })
    }
}

impl TryFrom<SessionExecutionRow> for SessionExecution {
    type Error = SessionStoreError;

    fn try_from(row: SessionExecutionRow) -> Result<Self, Self::Error> {
        Ok(Self {
            execution_id: row.execution_id,
            idempotency_key: row.idempotency_key,
            thread_key: parse_persisted(row.thread_key)?,
            status: parse_persisted(row.status)?,
            metadata: row.metadata,
            error: row.error,
            created_at: row.created_at,
            updated_at: row.updated_at,
            started_at: row.started_at,
            completed_at: row.completed_at,
        })
    }
}

#[derive(Debug, FromRow)]
struct CreateExecutionRow {
    created: bool,
    execution_id: String,
    idempotency_key: Option<String>,
    thread_key: String,
    status: String,
    metadata: Value,
    error: Option<String>,
    created_at: OffsetDateTime,
    updated_at: OffsetDateTime,
    started_at: Option<OffsetDateTime>,
    completed_at: Option<OffsetDateTime>,
}

impl TryFrom<CreateExecutionRow> for CreateExecutionResult {
    type Error = SessionStoreError;

    fn try_from(row: CreateExecutionRow) -> Result<Self, Self::Error> {
        Ok(Self {
            created: row.created,
            execution: SessionExecutionRow {
                execution_id: row.execution_id,
                idempotency_key: row.idempotency_key,
                thread_key: row.thread_key,
                status: row.status,
                metadata: row.metadata,
                error: row.error,
                created_at: row.created_at,
                updated_at: row.updated_at,
                started_at: row.started_at,
                completed_at: row.completed_at,
            }
            .try_into()?,
        })
    }
}

#[derive(Debug, FromRow)]
struct SessionEventRow {
    event_id: i64,
    thread_key: String,
    execution_id: Option<String>,
    event_type: String,
    payload: Value,
    created_at: OffsetDateTime,
}

impl TryFrom<SessionEventRow> for SessionEvent {
    type Error = SessionStoreError;

    fn try_from(row: SessionEventRow) -> Result<Self, Self::Error> {
        Ok(Self {
            event_id: row.event_id,
            thread_key: parse_persisted(row.thread_key)?,
            execution_id: row.execution_id,
            event_type: row.event_type,
            payload: row.payload,
            created_at: row.created_at,
        })
    }
}

fn parse_persisted<T>(value: String) -> Result<T, SessionStoreError>
where
    T: FromStr,
    T::Err: std::fmt::Display,
{
    value
        .parse()
        .map_err(|err: T::Err| SessionStoreError::InvalidPersistedValue(err.to_string()))
}

fn prefixed_id(prefix: &str) -> String {
    format!("{prefix}_{}", Uuid::new_v4().simple())
}

pub fn default_metadata(metadata: Option<Value>) -> Value {
    metadata.unwrap_or_else(empty_object)
}

fn stdout_lease_expires_at(lease: Duration) -> OffsetDateTime {
    let seconds = i64::try_from(lease.as_secs()).unwrap_or(i64::MAX);
    OffsetDateTime::now_utc() + TimeDuration::new(seconds, lease.subsec_nanos() as i32)
}

/// Serialized per thread so event ids commit in order for `after_event_id` readers.
async fn insert_session_event<'e, E>(
    executor: E,
    thread_key: &ThreadKey,
    execution_id: Option<&str>,
    event_type: &str,
    payload: Value,
) -> Result<SessionEventRow, sqlx::Error>
where
    E: sqlx::PgExecutor<'e>,
{
    sqlx::query_as::<_, SessionEventRow>(
        r#"
        with thread_event_lock as (
            select pg_advisory_xact_lock(
                hashtextextended('centaur:session-events:' || $1::text, 0)
            )
        )
        insert into session_events (thread_key, execution_id, event_type, payload)
        select $1::text, $2::text, $3::text, $4::jsonb
        from thread_event_lock
        returning event_id, thread_key, execution_id, event_type, payload, created_at
        "#,
    )
    .bind(thread_key.as_str())
    .bind(execution_id)
    .bind(event_type)
    .bind(payload)
    .fetch_one(executor)
    .await
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        time::{Duration, UNIX_EPOCH},
    };

    use centaur_session_core::{HarnessType, ThreadKey};
    use serde_json::json;
    use time::{Duration as TimeDuration, OffsetDateTime};
    use uuid::Uuid;

    use super::{
        IdleSandboxCandidate, IdleSandboxCandidateRow, PgSessionStore, SessionEventNotification,
    };

    async fn test_store() -> Option<PgSessionStore> {
        let Ok(url) = std::env::var("SESSION_RUNTIME_TEST_DATABASE_URL") else {
            eprintln!("skipping: SESSION_RUNTIME_TEST_DATABASE_URL not set");
            return None;
        };
        let store = PgSessionStore::connect(&url)
            .await
            .expect("connect test db");
        store
            .run_migrations(crate::TextSearchBackend::Postgres)
            .await
            .expect("run migrations");
        Some(store)
    }

    #[tokio::test]
    async fn slack_external_team_ids_seed_only_until_configured() {
        let Some(store) = test_store().await else {
            return;
        };
        sqlx::query("delete from slack_external_team_allowlist")
            .execute(store.pool())
            .await
            .unwrap();
        let ids = |values: &[&str]| {
            values
                .iter()
                .map(|value| (*value).to_owned())
                .collect::<Vec<_>>()
        };

        assert!(store.slack_external_team_ids().await.unwrap().is_empty());
        assert!(
            store
                .seed_slack_external_team_ids(&ids(&["TLEGACY"]))
                .await
                .unwrap()
        );
        assert!(
            !store
                .seed_slack_external_team_ids(&ids(&["TOTHER"]))
                .await
                .unwrap()
        );
        assert_eq!(store.slack_external_team_ids().await.unwrap(), ["TLEGACY"]);

        store.replace_slack_external_team_ids(&[]).await.unwrap();
        assert!(
            !store
                .seed_slack_external_team_ids(&ids(&["TLEGACY"]))
                .await
                .unwrap()
        );
        assert!(store.slack_external_team_ids().await.unwrap().is_empty());

        sqlx::query("delete from slack_external_team_allowlist")
            .execute(store.pool())
            .await
            .unwrap();
    }

    #[test]
    fn parses_session_event_notification_payload() {
        let notification: SessionEventNotification =
            serde_json::from_str(r#"{"thread_key":"cli:test","event_id":42}"#).unwrap();

        assert_eq!(
            notification,
            SessionEventNotification {
                thread_key: "cli:test".to_owned(),
                event_id: 42,
            }
        );
    }

    fn idle_row(
        idle_timeout_ms: serde_json::Value,
        last_active_at: OffsetDateTime,
    ) -> IdleSandboxCandidateRow {
        IdleSandboxCandidateRow {
            thread_key: "test:idle-row".to_owned(),
            sandbox_id: "sbx-idle-row".to_owned(),
            execution_id: "exe-idle-row".to_owned(),
            idle_timeout_ms: Some(idle_timeout_ms),
            last_active_at,
        }
    }

    #[test]
    fn idle_candidate_uses_persisted_timeout_deadline() {
        let now = OffsetDateTime::now_utc();
        let candidate = super::idle_candidate_from_row(
            idle_row(json!(1000), now - TimeDuration::seconds(2)),
            Duration::from_secs(3600),
            now,
        )
        .unwrap()
        .expect("candidate should use persisted timeout");

        assert_eq!(candidate.idle_timeout, Duration::from_secs(1));
    }

    #[test]
    fn idle_candidate_waits_for_persisted_timeout_even_when_backstop_elapsed() {
        let now = OffsetDateTime::now_utc();
        let candidate = super::idle_candidate_from_row(
            idle_row(json!(10_000), now - TimeDuration::seconds(2)),
            Duration::from_secs(1),
            now,
        )
        .unwrap();

        assert!(candidate.is_none());
    }

    #[test]
    fn idle_candidate_falls_back_to_backstop_for_missing_or_invalid_timeout() {
        let now = OffsetDateTime::now_utc();
        let candidate = super::idle_candidate_from_row(
            idle_row(json!("not-a-number"), now - TimeDuration::seconds(2)),
            Duration::from_secs(1),
            now,
        )
        .unwrap()
        .expect("candidate should use backstop");

        assert_eq!(candidate.idle_timeout, Duration::from_secs(1));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn legacy_nanocodex_sessions_load_as_codex_until_reassigned() {
        let Some(store) = test_store().await else {
            return;
        };
        let thread_key = ThreadKey::parse(format!("test:nanocodex-{}", Uuid::new_v4())).unwrap();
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
        sqlx::query(
            "update sessions set harness_type = 'nanocodex', harness_thread_id = 'nano-run', \
             sandbox_id = 'sbx-nano', sandbox_repo_cache_enabled = true, \
             sandbox_observability_enabled = false, sandbox_last_active_at = now() \
             where thread_key = $1",
        )
        .bind(thread_key.as_str())
        .execute(store.pool())
        .await
        .unwrap();

        // Reads hide the Nanocodex thread and sandbox without rewriting the row.
        let legacy = store.get_session(&thread_key).await.unwrap();
        assert_eq!(legacy.harness_type, HarnessType::Codex);
        assert_eq!(legacy.harness_thread_id, None);
        assert_eq!(legacy.sandbox_id, None);
        assert_eq!(legacy.sandbox_capabilities, None);
        let stored: (String, Option<String>) = sqlx::query_as(
            "select harness_type, harness_thread_id from sessions where thread_key = $1",
        )
        .bind(thread_key.as_str())
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(
            stored,
            ("nanocodex".to_owned(), Some("nano-run".to_owned()))
        );

        // A new sandbox makes it a Codex session whose new thread id sticks.
        let capabilities = centaur_session_core::SandboxCapabilities {
            repo_cache: Default::default(),
            observability_enabled: false,
        };
        let assigned = store
            .update_sandbox_assignment(&thread_key, "sbx-codex", &capabilities)
            .await
            .unwrap();
        assert_eq!(assigned.sandbox_id.as_deref(), Some("sbx-codex"));
        assert_eq!(assigned.harness_thread_id, None);
        let resumed = store
            .update_harness_thread_id(&thread_key, Some("codex-thread"))
            .await
            .unwrap();
        assert_eq!(resumed.harness_type, HarnessType::Codex);
        assert_eq!(resumed.harness_thread_id.as_deref(), Some("codex-thread"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sessions_round_trip_proxy_labels() {
        let Some(store) = test_store().await else {
            return;
        };
        let thread_key = ThreadKey::parse(format!("test:proxy-labels-{}", Uuid::new_v4())).unwrap();
        let labels = BTreeMap::from([
            ("centaur.slack_user_id".to_owned(), "U123".to_owned()),
            ("centaur.slack_team_id".to_owned(), "T123".to_owned()),
            ("centaur.slack_channel_id".to_owned(), "C123".to_owned()),
        ]);

        let created = store
            .create_or_get_session(
                &thread_key,
                &HarnessType::Codex,
                None,
                json!({}),
                labels.clone(),
            )
            .await
            .expect("create session");

        assert_eq!(created.proxy_labels, labels);
        assert_eq!(
            store
                .get_session(&thread_key)
                .await
                .expect("get session")
                .proxy_labels,
            labels
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn proxy_binding_lock_excludes_other_holders_of_the_thread() {
        let Some(store) = test_store().await else {
            return;
        };
        let thread_key =
            ThreadKey::parse(format!("test:proxy-binding-{}", Uuid::new_v4())).unwrap();
        let other_thread =
            ThreadKey::parse(format!("test:proxy-binding-{}", Uuid::new_v4())).unwrap();

        let held = store
            .lock_proxy_binding(&thread_key)
            .await
            .expect("take the lock");
        let _other = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            store.lock_proxy_binding(&other_thread),
        )
        .await
        .expect("another thread's lock is independent")
        .expect("take the other thread's lock");

        let waiter = tokio::spawn({
            let store = store.clone();
            let thread_key = thread_key.clone();
            async move { store.lock_proxy_binding(&thread_key).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!waiter.is_finished(), "a second holder waits for the first");

        drop(held);
        tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
            .await
            .expect("dropping the guard releases the lock")
            .expect("join waiter")
            .expect("take the released lock");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn proxy_binding_locks_are_capped_per_replica() {
        let Some(store) = test_store().await else {
            return;
        };
        let mut held = Vec::new();
        for _ in 0..super::PROXY_BINDING_LOCK_CONCURRENCY {
            let thread_key =
                ThreadKey::parse(format!("test:proxy-binding-{}", Uuid::new_v4())).unwrap();
            held.push(
                store
                    .lock_proxy_binding(&thread_key)
                    .await
                    .expect("take a lock"),
            );
        }

        // Even an uncontended thread waits for a permit, without a connection.
        let (open, idle) = (store.pool().size(), store.pool().num_idle());
        let waiter = tokio::spawn({
            let store = store.clone();
            let thread_key =
                ThreadKey::parse(format!("test:proxy-binding-{}", Uuid::new_v4())).unwrap();
            async move { store.lock_proxy_binding(&thread_key).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!waiter.is_finished(), "a lock past the cap waits");
        assert_eq!(
            (store.pool().size(), store.pool().num_idle()),
            (open, idle),
            "a waiter holds no pool connection"
        );

        held.pop();
        tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
            .await
            .expect("a released permit admits the waiter")
            .expect("join waiter")
            .expect("take the lock");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn create_or_get_session_merges_only_changed_metadata() {
        let Some(store) = test_store().await else {
            return;
        };
        let thread_key =
            ThreadKey::parse(format!("test:metadata-merge-{}", Uuid::new_v4())).unwrap();
        let created = store
            .create_or_get_session_merging_metadata(
                &thread_key,
                &HarnessType::Codex,
                None,
                json!({
                    "mcp_tool_host": true,
                    "mcp_principal_id": "prn_test",
                    "console_user_name": "Old Name",
                }),
                Default::default(),
            )
            .await
            .expect("create session");

        let updated = store
            .create_or_get_session_merging_metadata(
                &thread_key,
                &HarnessType::Codex,
                None,
                json!({
                    "mcp_tool_host": true,
                    "mcp_principal_id": "prn_test",
                    "console_user_email": "test@example.com",
                    "console_user_name": "Test User",
                }),
                Default::default(),
            )
            .await
            .expect("merge session metadata");
        assert!(updated.updated_at >= created.updated_at);

        let unchanged = store
            .create_or_get_session_merging_metadata(
                &thread_key,
                &HarnessType::Codex,
                None,
                json!({
                    "mcp_tool_host": true,
                    "mcp_principal_id": "prn_test",
                    "console_user_email": "test@example.com",
                    "console_user_name": "Test User",
                }),
                Default::default(),
            )
            .await
            .expect("load session with unchanged metadata");
        assert_eq!(unchanged.updated_at, updated.updated_at);

        let metadata = sqlx::query_scalar::<_, serde_json::Value>(
            "select metadata from sessions where thread_key = $1",
        )
        .bind(thread_key.as_str())
        .fetch_one(store.pool())
        .await
        .expect("load session metadata");

        assert_eq!(
            metadata,
            json!({
                "mcp_tool_host": true,
                "mcp_principal_id": "prn_test",
                "console_user_email": "test@example.com",
                "console_user_name": "Test User",
            })
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn execution_requests_are_durable_and_idempotent() {
        let Some(store) = test_store().await else {
            return;
        };
        let thread_key =
            ThreadKey::parse(format!("test:execution-request-{}", Uuid::new_v4())).unwrap();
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
        let first_request = json!({
            "idempotency_key": "slack-message-1",
            "input_lines": ["{\"type\":\"user\",\"text\":\"first\"}"],
            "metadata": {"source": "slackbotv2"},
            "idle_timeout_ms": 1000,
            "max_duration_ms": null
        });
        let first = store
            .create_execution_with_request(
                &thread_key,
                Some("slack-message-1"),
                json!({"source": "slackbotv2"}),
                first_request.clone(),
            )
            .await
            .expect("create execution with request");

        let replay = store
            .create_execution_with_request(
                &thread_key,
                Some("slack-message-1"),
                json!({"source": "different-replay"}),
                json!({"input_lines": ["different replay"]}),
            )
            .await
            .expect("replay idempotent execution request");

        assert!(first.created);
        assert!(!replay.created);
        assert_eq!(replay.execution.execution_id, first.execution.execution_id);
        store
            .set_execution_traceparent(
                &first.execution.execution_id,
                "00-0123456789abcdef0123456789abcdef-1111111111111111-01",
            )
            .await
            .expect("persist execution traceparent");
        assert_eq!(
            store
                .latest_execution_for_thread(&thread_key)
                .await
                .expect("load traced execution")
                .expect("execution exists")
                .metadata["centaur.traceparent"],
            "00-0123456789abcdef0123456789abcdef-1111111111111111-01"
        );
        assert_eq!(
            store
                .execution_request(&first.execution.execution_id)
                .await
                .expect("load persisted execution request"),
            first_request
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn idle_candidates_use_persisted_execution_idle_timeout() {
        let Some(store) = test_store().await else {
            return;
        };
        let thread_key = ThreadKey::parse(format!("test:idle-cleanup-{}", Uuid::new_v4())).unwrap();
        let sandbox_id = format!("sbx-idle-{}", Uuid::new_v4());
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
            .update_sandbox_id(&thread_key, Some(&sandbox_id))
            .await
            .expect("set sandbox id");
        let execution_id = store
            .create_execution(&thread_key, None, json!({"idle_timeout_ms": 1000}))
            .await
            .expect("create execution")
            .execution
            .execution_id;
        store
            .complete_execution(&execution_id)
            .await
            .expect("complete execution");
        sqlx::query(
            r#"
            update session_executions
            set completed_at = now() - interval '2 seconds', updated_at = now()
            where execution_id = $1
            "#,
        )
        .bind(&execution_id)
        .execute(store.pool())
        .await
        .expect("age execution");
        sqlx::query(
            r#"
            update sessions
            set sandbox_last_active_at = now() - interval '2 seconds'
            where thread_key = $1
            "#,
        )
        .bind(thread_key.as_str())
        .execute(store.pool())
        .await
        .expect("age sandbox activity");

        let candidates = store
            .list_idle_sandbox_candidates(Duration::from_secs(3600))
            .await
            .expect("list idle sandbox candidates");
        let candidate = candidates
            .iter()
            .find(|candidate| candidate.thread_key == thread_key)
            .expect("candidate should use execution idle timeout, not backstop");

        assert_eq!(candidate.sandbox_id, sandbox_id);
        assert_eq!(candidate.execution_id, execution_id);
        assert_eq!(candidate.idle_timeout, Duration::from_secs(1));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sandbox_reap_state_reports_claim_time_and_active_execution() {
        let Some(store) = test_store().await else {
            return;
        };
        let thread_key = ThreadKey::parse(format!("test:reap-state-{}", Uuid::new_v4())).unwrap();
        let workload_key = format!("test-reap-state-{}", Uuid::new_v4());
        let sandbox_id = format!("sbx-reap-state-{}", Uuid::new_v4());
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
            .insert_ready_warm_sandbox(&sandbox_id, &workload_key)
            .await
            .expect("insert warm sandbox");
        assert_eq!(
            store.sandbox_reap_state(&sandbox_id).await.unwrap(),
            super::SandboxReapState::default()
        );

        store
            .claim_ready_warm_sandbox(&workload_key, thread_key.as_str())
            .await
            .expect("claim warm sandbox");
        let claimed_at: OffsetDateTime = sqlx::query_scalar(
            "select claimed_at from session_warm_sandboxes where sandbox_id = $1",
        )
        .bind(&sandbox_id)
        .fetch_one(store.pool())
        .await
        .expect("load claimed_at");
        store
            .update_sandbox_id(&thread_key, Some(&sandbox_id))
            .await
            .expect("set sandbox id");
        let execution = store
            .create_execution(&thread_key, None, json!({}))
            .await
            .expect("create execution")
            .execution;

        let state = store.sandbox_reap_state(&sandbox_id).await.unwrap();
        assert_eq!(state.claimed_at, Some(claimed_at.into()));
        assert_eq!(
            state.active_execution_since,
            Some(execution.created_at.into())
        );

        store
            .complete_execution(&execution.execution_id)
            .await
            .expect("complete execution");
        store
            .mark_warm_sandbox_failed(&sandbox_id, "test failure")
            .await
            .expect("mark warm sandbox failed");
        assert_eq!(
            store.sandbox_reap_state(&sandbox_id).await.unwrap(),
            super::SandboxReapState::default(),
            "a failed claim must not extend the lifetime"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn evicting_unclaimed_warm_sandbox_blocks_claims_and_spares_claimed_ones() {
        let Some(store) = test_store().await else {
            return;
        };
        let thread_key = ThreadKey::parse(format!("test:evict-{}", Uuid::new_v4())).unwrap();
        let workload_key = format!("test-evict-{}", Uuid::new_v4());
        let ready_id = format!("sbx-evict-ready-{}", Uuid::new_v4());
        let claimed_id = format!("sbx-evict-claimed-{}", Uuid::new_v4());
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
            .insert_ready_warm_sandbox(&claimed_id, &workload_key)
            .await
            .expect("insert warm sandbox to claim");
        assert_eq!(
            store
                .claim_ready_warm_sandbox(&workload_key, thread_key.as_str())
                .await
                .unwrap(),
            Some(claimed_id.clone())
        );
        store
            .insert_ready_warm_sandbox(&ready_id, &workload_key)
            .await
            .expect("insert ready warm sandbox");

        assert!(
            !store
                .evict_unclaimed_warm_sandbox(&claimed_id)
                .await
                .unwrap()
        );
        assert!(store.evict_unclaimed_warm_sandbox(&ready_id).await.unwrap());
        assert!(
            store
                .evict_unclaimed_warm_sandbox(&format!("sbx-unpooled-{}", Uuid::new_v4()))
                .await
                .unwrap()
        );
        assert_eq!(
            store
                .claim_ready_warm_sandbox(&workload_key, thread_key.as_str())
                .await
                .unwrap(),
            None,
            "an evicted sandbox must not be claimable"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn idle_candidates_never_precede_execution_completion_deadline() {
        let Some(store) = test_store().await else {
            return;
        };
        let thread_key = ThreadKey::parse(format!("test:idle-floor-{}", Uuid::new_v4())).unwrap();
        let sandbox_id = format!("sbx-idle-floor-{}", Uuid::new_v4());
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
            .update_sandbox_id(&thread_key, Some(&sandbox_id))
            .await
            .expect("set sandbox id");
        let execution_id = store
            .create_execution(&thread_key, None, json!({"idle_timeout_ms": 1000}))
            .await
            .expect("create execution")
            .execution
            .execution_id;
        store
            .complete_execution(&execution_id)
            .await
            .expect("complete execution");
        sqlx::query(
            r#"
            update session_executions
            set completed_at = now() - interval '500 milliseconds', updated_at = now()
            where execution_id = $1
            "#,
        )
        .bind(&execution_id)
        .execute(store.pool())
        .await
        .expect("set recent execution completion");
        sqlx::query(
            r#"
            update sessions
            set sandbox_last_active_at = now() - interval '2 seconds'
            where thread_key = $1
            "#,
        )
        .bind(thread_key.as_str())
        .execute(store.pool())
        .await
        .expect("set older sandbox activity");

        let candidates = store
            .list_idle_sandbox_candidates(Duration::from_secs(3600))
            .await
            .expect("list idle sandbox candidates");
        assert!(
            candidates
                .iter()
                .all(|candidate| candidate.thread_key != thread_key),
            "execution completion must remain the earliest idle deadline"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn idle_candidates_use_only_the_latest_execution() {
        let Some(store) = test_store().await else {
            return;
        };
        let thread_key = ThreadKey::parse(format!("test:idle-latest-{}", Uuid::new_v4())).unwrap();
        let sandbox_id = format!("sbx-idle-latest-{}", Uuid::new_v4());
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
            .update_sandbox_id(&thread_key, Some(&sandbox_id))
            .await
            .expect("set sandbox id");
        let mut execution_ids = Vec::new();
        for _ in 0..3 {
            let execution_id = store
                .create_execution(&thread_key, None, json!({"idle_timeout_ms": 1000}))
                .await
                .expect("create execution")
                .execution
                .execution_id;
            store
                .complete_execution(&execution_id)
                .await
                .expect("complete execution");
            execution_ids.push(execution_id);
        }
        let oldest_execution_id = &execution_ids[0];
        sqlx::query(
            r#"
            update session_executions
            set created_at = case
                    when execution_id = $2 then now() - interval '1 hour'
                    else now() - interval '30 minutes'
                end,
                completed_at = now() - interval '2 seconds',
                updated_at = now()
            where thread_key = $1
            "#,
        )
        .bind(thread_key.as_str())
        .bind(oldest_execution_id)
        .execute(store.pool())
        .await
        .expect("tie the two newest executions on created_at");
        let latest_execution_id: String = sqlx::query_scalar(
            r#"
            select execution_id
            from session_executions
            where thread_key = $1 and execution_id <> $2
            order by execution_id desc
            limit 1
            "#,
        )
        .bind(thread_key.as_str())
        .bind(oldest_execution_id)
        .fetch_one(store.pool())
        .await
        .expect("load tie-break winner");
        sqlx::query(
            r#"
            update session_executions
            set metadata = jsonb_build_object('idle_timeout_ms', 864000000)
            where thread_key = $1 and execution_id not in ($2, $3)
            "#,
        )
        .bind(thread_key.as_str())
        .bind(oldest_execution_id)
        .bind(&latest_execution_id)
        .execute(store.pool())
        .await
        .expect("give the tie-break loser a long timeout");
        sqlx::query(
            r#"
            update sessions
            set sandbox_last_active_at = now() - interval '2 seconds'
            where thread_key = $1
            "#,
        )
        .bind(thread_key.as_str())
        .execute(store.pool())
        .await
        .expect("age sandbox activity");

        let candidates = store
            .list_idle_sandbox_candidates(Duration::from_secs(3600))
            .await
            .expect("list idle sandbox candidates")
            .into_iter()
            .filter(|candidate| candidate.thread_key == thread_key)
            .collect::<Vec<_>>();

        assert_eq!(
            candidates,
            vec![IdleSandboxCandidate {
                thread_key: thread_key.clone(),
                sandbox_id,
                execution_id: latest_execution_id,
                idle_timeout: Duration::from_secs(1),
            }]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stdout_retention_is_bounded_and_waits_for_execution_completion_cutoff() {
        let Some(store) = test_store().await else {
            return;
        };
        for active_status in ["queued", "running"] {
            let thread_key =
                ThreadKey::parse(format!("test:event-retention-{}", Uuid::new_v4())).unwrap();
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

            let old = OffsetDateTime::from_unix_timestamp(946_684_800).expect("valid timestamp");
            let cutoff = UNIX_EPOCH + Duration::from_secs(978_307_200);
            let retained =
                OffsetDateTime::from_unix_timestamp(1_009_843_200).expect("valid timestamp");
            let mut completed_execution_ids = Vec::new();
            for completed_at in [old, OffsetDateTime::from(cutoff), retained] {
                let execution_id = store
                    .create_execution(&thread_key, None, json!({}))
                    .await
                    .expect("create execution")
                    .execution
                    .execution_id;
                store
                    .complete_execution(&execution_id)
                    .await
                    .expect("complete execution");
                sqlx::query(
                    "update session_executions set completed_at = $2 where execution_id = $1",
                )
                .bind(&execution_id)
                .bind(completed_at)
                .execute(store.pool())
                .await
                .expect("set execution completion time");
                completed_execution_ids.push(execution_id);
            }
            let active_execution_id = store
                .create_execution(&thread_key, None, json!({}))
                .await
                .expect("create queued execution")
                .execution
                .execution_id;
            if active_status == "running" {
                store
                    .mark_execution_running(&active_execution_id)
                    .await
                    .expect("mark execution running");
            }

            let completed = Some(completed_execution_ids[0].as_str());
            let completed_at_cutoff = Some(completed_execution_ids[1].as_str());
            let recently_completed = Some(completed_execution_ids[2].as_str());
            let active = Some(active_execution_id.as_str());
            let mut expected_retained_ids = Vec::new();
            for (execution_id, event_type, created_at, preserve) in [
                (completed, "session.output.line", old, false),
                (completed, "session.output.line", old, false),
                (None, "session.output.line", old, false),
                (active, "session.output.line", old, true),
                (completed_at_cutoff, "session.output.line", old, true),
                (recently_completed, "session.output.line", old, true),
                (recently_completed, "session.output.line", retained, true),
                (completed, "session.output.line", retained, true),
                (completed, "session.execution_completed", old, true),
                (completed, "session.execution_failed", old, true),
                (completed, "session.execution_cancelled", old, true),
                (completed, "session.activity_summary", old, true),
                (None, "session.sandbox_paused", old, true),
                (None, "session.sandbox_ready", old, true),
                (None, "session.sandbox_resumed", old, true),
            ] {
                let payload = if event_type == "session.output.line" {
                    json!(r#"{"method":"turn/started","params":{}}"#)
                } else {
                    json!({})
                };
                let event_id = sqlx::query_scalar::<_, i64>(
                    r#"
                    insert into session_events
                        (thread_key, execution_id, event_type, payload, created_at)
                    values ($1, $2, $3, $4, $5)
                    returning event_id
                    "#,
                )
                .bind(thread_key.as_str())
                .bind(execution_id)
                .bind(event_type)
                .bind(payload)
                .bind(created_at)
                .fetch_one(store.pool())
                .await
                .expect("insert retention event");
                if preserve {
                    expected_retained_ids.push(event_id);
                }
            }

            assert_eq!(
                store
                    .delete_stdout_events_older_than(cutoff, 2)
                    .await
                    .expect("delete first retention batch"),
                2
            );
            assert_eq!(
                store
                    .delete_stdout_events_older_than(cutoff, 10)
                    .await
                    .expect("delete remaining retention batch"),
                1
            );
            assert_eq!(
                store
                    .delete_stdout_events_older_than(cutoff, 10)
                    .await
                    .expect("sweep drained backlog"),
                0
            );

            let retained_ids = sqlx::query_scalar::<_, i64>(
                "select event_id from session_events where thread_key = $1 order by event_id",
            )
            .bind(thread_key.as_str())
            .fetch_all(store.pool())
            .await
            .expect("load retained events");
            assert_eq!(retained_ids, expected_retained_ids, "{active_status}");

            sqlx::query("delete from sessions where thread_key = $1")
                .bind(thread_key.as_str())
                .execute(store.pool())
                .await
                .expect("delete test session");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stdout_owner_fences_output_and_terminal_updates() {
        let Some(store) = test_store().await else {
            return;
        };
        let thread_key = ThreadKey::parse(format!("test:stdout-owner-{}", Uuid::new_v4())).unwrap();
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
        store
            .mark_execution_running(&execution_id)
            .await
            .expect("mark running");

        assert!(
            store
                .claim_stdout_owner(&execution_id, "owner-a", Duration::from_millis(25))
                .await
                .expect("owner-a claims stdout")
        );
        assert!(
            store
                .append_event_if_stdout_owner(
                    &thread_key,
                    &execution_id,
                    "owner-a",
                    Duration::from_millis(25),
                    "session.output.line",
                    json!("line-from-owner-a"),
                )
                .await
                .expect("owner-a appends")
                .is_some()
        );
        assert!(
            store
                .append_event_if_stdout_owner(
                    &thread_key,
                    &execution_id,
                    "owner-b",
                    Duration::from_millis(25),
                    "session.output.line",
                    json!("line-from-stale-owner-b"),
                )
                .await
                .expect("owner-b append is fenced")
                .is_none()
        );
        assert!(
            store
                .complete_execution_if_active_and_stdout_owner(&execution_id, "owner-b")
                .await
                .expect("owner-b terminal update is fenced")
                .is_none()
        );

        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(
            store
                .claim_expired_stdout_owner(&execution_id, "owner-b", Duration::from_secs(5))
                .await
                .expect("owner-b claims after lease expiry")
        );
        assert!(
            store
                .append_event_if_stdout_owner(
                    &thread_key,
                    &execution_id,
                    "owner-a",
                    Duration::from_secs(5),
                    "session.output.line",
                    json!("line-from-expired-owner-a"),
                )
                .await
                .expect("expired owner-a append is fenced")
                .is_none()
        );
        let completed = store
            .complete_execution_if_active_and_stdout_owner(&execution_id, "owner-b")
            .await
            .expect("owner-b completes")
            .expect("completion should be recorded");
        assert_eq!(
            completed.status,
            centaur_session_core::ExecutionStatus::Completed
        );
    }

    #[tokio::test]
    async fn active_execution_event_unless_recent_appends_once_per_window() {
        let Some(store) = test_store().await else {
            return;
        };
        let thread_key =
            ThreadKey::parse(format!("test:unless-recent-{}", Uuid::new_v4())).unwrap();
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
        let append = |within| {
            store.append_active_execution_event_unless_recent(
                &thread_key,
                &execution_id,
                "session.progress_update",
                json!({"text": "update"}),
                within,
            )
        };

        assert!(append(Duration::from_secs(60)).await.unwrap().is_some());
        assert!(append(Duration::from_secs(60)).await.unwrap().is_none());
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(append(Duration::from_millis(10)).await.unwrap().is_some());
        store
            .complete_execution(&execution_id)
            .await
            .expect("complete execution");
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(append(Duration::from_millis(10)).await.unwrap().is_none());

        sqlx::query("delete from sessions where thread_key = $1")
            .bind(thread_key.as_str())
            .execute(store.pool())
            .await
            .expect("delete test session");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn event_cursor_never_skips_an_event_that_commits_late() {
        let Some(store) = test_store().await else {
            return;
        };
        let thread_key = ThreadKey::parse(format!("test:event-order-{}", Uuid::new_v4())).unwrap();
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

        // Inserted but not yet committed.
        let mut slow_writer = store.pool().begin().await.expect("begin slow writer");
        super::insert_session_event(&mut *slow_writer, &thread_key, None, "test.slow", json!({}))
            .await
            .expect("insert slow event");

        let mut fast_writer = tokio::spawn({
            let store = store.clone();
            let thread_key = thread_key.clone();
            async move {
                store
                    .append_event(&thread_key, None, "test.fast", json!({}))
                    .await
            }
        });
        let early = tokio::time::timeout(Duration::from_millis(500), &mut fast_writer).await;

        let first_read = store
            .list_events_after(&thread_key, 0, None, 100)
            .await
            .expect("first read");
        let cursor = first_read.last().map_or(0, |event| event.event_id);

        slow_writer.commit().await.expect("commit slow writer");
        match early {
            Ok(joined) => joined,
            Err(_) => fast_writer.await,
        }
        .expect("join fast writer")
        .expect("append fast event");

        let second_read = store
            .list_events_after(&thread_key, cursor, None, 100)
            .await
            .expect("second read");
        let delivered = first_read
            .iter()
            .chain(&second_read)
            .map(|event| event.event_type.as_str())
            .collect::<Vec<_>>();
        assert_eq!(delivered, ["test.slow", "test.fast"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn releases_all_stdout_leases_held_by_one_owner() {
        let Some(store) = test_store().await else {
            return;
        };
        let owner = format!("owner-{}", Uuid::new_v4().simple());
        let peer = format!("peer-{}", Uuid::new_v4().simple());
        let mut owned = Vec::new();
        for label in ["a", "b"] {
            let thread_key =
                ThreadKey::parse(format!("test:handoff-{label}-{}", Uuid::new_v4())).unwrap();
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
            store
                .mark_execution_running(&execution_id)
                .await
                .expect("mark running");
            assert!(
                store
                    .claim_stdout_owner(&execution_id, &owner, Duration::from_secs(60))
                    .await
                    .expect("claim stdout owner")
            );
            owned.push((execution_id, thread_key));
        }
        // A bystander owner's lease must survive the release untouched.
        let bystander_thread =
            ThreadKey::parse(format!("test:handoff-bystander-{}", Uuid::new_v4())).unwrap();
        store
            .create_or_get_session(
                &bystander_thread,
                &HarnessType::Codex,
                None,
                json!({}),
                Default::default(),
            )
            .await
            .expect("create bystander session");
        let bystander_execution = store
            .create_execution(&bystander_thread, None, json!({}))
            .await
            .expect("create bystander execution")
            .execution
            .execution_id;
        store
            .mark_execution_running(&bystander_execution)
            .await
            .expect("mark bystander running");
        let bystander = format!("bystander-{}", Uuid::new_v4().simple());
        assert!(
            store
                .claim_stdout_owner(&bystander_execution, &bystander, Duration::from_secs(60))
                .await
                .expect("claim bystander lease")
        );
        assert_eq!(
            store
                .count_executions_with_stdout_owner(&owner)
                .await
                .expect("count owned"),
            2
        );

        let released = store
            .release_stdout_owned_executions(&owner)
            .await
            .expect("release owned leases");
        assert_eq!(released.len(), 2);
        for (execution_id, thread_key) in &owned {
            assert!(
                released.iter().any(|execution| {
                    execution.execution_id == *execution_id && execution.thread_key == *thread_key
                }),
                "released set must include {execution_id}"
            );
        }
        assert_eq!(
            store
                .count_executions_with_stdout_owner(&owner)
                .await
                .expect("count after release"),
            0
        );

        // Released leases are immediately claimable by a peer, without
        // waiting for expiry.
        assert!(
            store
                .claim_stdout_owner(&owned[0].0, &peer, Duration::from_secs(60))
                .await
                .expect("peer claims released lease")
        );

        assert_eq!(
            store
                .count_executions_with_stdout_owner(&bystander)
                .await
                .expect("count bystander"),
            1,
            "release must be scoped to the requested owner"
        );
        store
            .fail_execution_if_active(&bystander_execution, "test cleanup")
            .await
            .expect("terminalize bystander");

        // Terminal executions are never part of a release, even if a lease
        // column is still populated.
        for (execution_id, _) in &owned {
            store
                .fail_execution_if_active(execution_id, "test cleanup")
                .await
                .expect("terminalize execution");
        }
        assert!(
            store
                .release_stdout_owned_executions(&peer)
                .await
                .expect("release for peer")
                .is_empty()
        );
    }
}
