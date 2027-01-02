use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use tokio::time::{Instant, MissedTickBehavior, interval_at};
use tracing::{info, warn};

use crate::{WORKFLOW_SCHEDULE_QUEUE, WorkflowRuntimeError};

/// Delay before the first sweep so cleanup does not contend with startup
/// `absurd.create_queue` calls.
const INITIAL_SWEEP_DELAY: Duration = Duration::from_secs(60);

/// Per-batch statement timeout so a slow sweep cannot monopolize a pool
/// connection.
const BATCH_STATEMENT_TIMEOUT_MS: &str = "30000";

/// Checkpoint rows deleted per transaction and maximum batches per queue per
/// sweep (up to 100k checkpoint rows per sweep).
const CHECKPOINT_BATCH_SIZE: i64 = 5_000;

/// Operational tasks deleted per transaction and maximum batches per queue per
/// sweep (up to 40k tasks per sweep).
const TASK_BATCH_SIZE: i64 = 2_000;

const MAX_BATCHES_PER_QUEUE: usize = 20;

/// Finished-task checkpoints are never read again once a task reaches a
/// terminal state; retain them briefly for debugging, then prune across every
/// queue while preserving task/run history and idempotency keys.
const CHECKPOINT_TTL_SECS: i64 = 7 * 24 * 60 * 60;

/// Schedule ticks are pure scheduler machinery; active ticks stay `sleeping`
/// and are never deleted.
const SCHEDULE_TASK_TTL_SECS: i64 = 7 * 24 * 60 * 60;

/// Company-context queues persist durable sync state in their own tables.
/// Keeping 30 days stays well above the default 7-day Slack thread refresh
/// window while bounding table growth.
const COMPANY_CONTEXT_TASK_TTL_SECS: i64 = 30 * 24 * 60 * 60;

const COMPANY_CONTEXT_QUEUES: &[&str] = &[
    "company_context",
    "company_context_slack",
    "company_context_slack_threads",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct QueueCleanupPolicy {
    checkpoint_ttl_secs: i64,
    task_ttl_secs: Option<i64>,
}

fn policy_for_queue(queue: &str) -> QueueCleanupPolicy {
    let task_ttl_secs = if queue == WORKFLOW_SCHEDULE_QUEUE {
        Some(SCHEDULE_TASK_TTL_SECS)
    } else if COMPANY_CONTEXT_QUEUES.contains(&queue) {
        Some(COMPANY_CONTEXT_TASK_TTL_SECS)
    } else {
        // User-facing workflow queues keep their task/run rows (Console history
        // and idempotency keys) and only prune terminal checkpoints.
        None
    };
    QueueCleanupPolicy {
        checkpoint_ttl_secs: CHECKPOINT_TTL_SECS,
        task_ttl_secs,
    }
}

fn is_valid_queue_name(queue: &str) -> bool {
    !queue.is_empty()
        && queue.len() <= 57
        && queue
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub(crate) fn spawn(pool: PgPool, sweep_interval: Duration) {
    tokio::spawn(async move {
        let start = Instant::now() + sweep_interval.min(INITIAL_SWEEP_DELAY);
        let mut tick = interval_at(start, sweep_interval);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if let Err(error) = sweep_once(&pool).await {
                warn!(%error, "absurd cleanup sweep failed");
            }
        }
    });
}

/// Prune expired terminal checkpoints from every queue in `absurd.queues`, and
/// prune expired terminal tasks/runs from operational queues only.
async fn sweep_once(pool: &PgPool) -> Result<(), WorkflowRuntimeError> {
    let queues: Vec<String> =
        sqlx::query_scalar("select queue_name from absurd.queues order by queue_name")
            .fetch_all(pool)
            .await?;
    let now = Utc::now();
    for queue in queues {
        if !is_valid_queue_name(&queue) {
            warn!(queue, "skipping absurd cleanup for invalid queue name");
            continue;
        }
        let policy = policy_for_queue(&queue);
        if let Err(error) = sweep_queue(pool, &queue, policy, now).await {
            warn!(%error, queue, "absurd queue cleanup failed");
        }
    }
    Ok(())
}

async fn sweep_queue(
    pool: &PgPool,
    queue: &str,
    policy: QueueCleanupPolicy,
    now: DateTime<Utc>,
) -> Result<(), WorkflowRuntimeError> {
    sweep_queue_with_limits(
        pool,
        queue,
        policy,
        now,
        TASK_BATCH_SIZE,
        CHECKPOINT_BATCH_SIZE,
    )
    .await
}

async fn sweep_queue_with_limits(
    pool: &PgPool,
    queue: &str,
    policy: QueueCleanupPolicy,
    now: DateTime<Utc>,
    task_batch_size: i64,
    checkpoint_batch_size: i64,
) -> Result<(), WorkflowRuntimeError> {
    let mut tasks_deleted: u64 = 0;
    if let Some(task_ttl_secs) = policy.task_ttl_secs {
        let cutoff = now - chrono::Duration::seconds(task_ttl_secs);
        for _ in 0..MAX_BATCHES_PER_QUEUE {
            let Some(deleted) = cleanup_tasks_batch(pool, queue, cutoff, task_batch_size).await?
            else {
                return Ok(());
            };
            tasks_deleted += deleted as u64;
            if deleted < task_batch_size {
                break;
            }
        }
    }

    let mut checkpoints_deleted: u64 = 0;
    let checkpoint_cutoff = now - chrono::Duration::seconds(policy.checkpoint_ttl_secs);
    for _ in 0..MAX_BATCHES_PER_QUEUE {
        let Some(deleted) =
            cleanup_checkpoints_batch(pool, queue, checkpoint_cutoff, checkpoint_batch_size)
                .await?
        else {
            return Ok(());
        };
        checkpoints_deleted += deleted as u64;
        if deleted < checkpoint_batch_size {
            break;
        }
    }

    if tasks_deleted > 0 {
        centaur_telemetry::record_absurd_cleanup_deleted(queue, "tasks", tasks_deleted);
    }
    if checkpoints_deleted > 0 {
        centaur_telemetry::record_absurd_cleanup_deleted(queue, "checkpoints", checkpoints_deleted);
    }
    if tasks_deleted > 0 || checkpoints_deleted > 0 {
        info!(
            queue,
            tasks_deleted, checkpoints_deleted, "deleted expired absurd rows"
        );
    }
    Ok(())
}

/// Delete one batch of checkpoints belonging to completed or cancelled tasks
/// older than `cutoff`. Failed tasks keep their checkpoints so in-place
/// `absurd.retry_task` never repeats already-completed steps.
///
/// Uses `c_<queue>`'s leading `task_id` primary key with `absurd.uuidv7_floor`
/// so each batch is bounded by `limit` with no full scan.
async fn cleanup_checkpoints_batch(
    pool: &PgPool,
    queue: &str,
    cutoff: DateTime<Utc>,
    limit: i64,
) -> Result<Option<i64>, WorkflowRuntimeError> {
    let mut tx = pool.begin().await?;
    if !try_lock_queue(&mut tx, queue).await? {
        return Ok(None);
    }
    set_batch_statement_timeout(&mut tx).await?;
    let query = format!(
        r#"with to_delete as (
            select c.task_id, c.checkpoint_name
              from absurd."c_{queue}" c
              join absurd."t_{queue}" t on t.task_id = c.task_id
             where c.task_id < absurd.uuidv7_floor($1)
               and c.updated_at < $1
               and t.state in ('completed', 'cancelled')
             order by c.task_id, c.checkpoint_name
             limit $2
        ),
        deleted as (
            delete from absurd."c_{queue}" c
             using to_delete d
             where c.task_id = d.task_id
               and c.checkpoint_name = d.checkpoint_name
             returning 1
        )
        select count(*) from deleted"#
    );
    let deleted: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(query))
        .bind(cutoff)
        .bind(limit)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Some(deleted))
}

/// Delete one batch of expired terminal tasks (and their runs, checkpoints,
/// and waits) from an operational queue.
///
/// Locks candidate rows in `t_<queue>` with `FOR UPDATE OF t SKIP LOCKED` so
/// a concurrent `absurd.retry_task` cannot revive a task mid-delete, then
/// deletes sequentially in `r_` -> `c_` -> `w_` -> `t_` order to guarantee
/// lock-order compatibility with `absurd.create_queue`.
async fn cleanup_tasks_batch(
    pool: &PgPool,
    queue: &str,
    cutoff: DateTime<Utc>,
    limit: i64,
) -> Result<Option<i64>, WorkflowRuntimeError> {
    let mut tx = pool.begin().await?;
    if !try_lock_queue(&mut tx, queue).await? {
        return Ok(None);
    }
    set_batch_statement_timeout(&mut tx).await?;
    let select_query = format!(
        r#"select t.task_id::text
             from absurd."t_{queue}" t
             left join absurd."r_{queue}" r on r.run_id = t.last_attempt_run
            where t.task_id < absurd.uuidv7_floor($1)
              and t.state in ('completed', 'failed', 'cancelled')
              and coalesce(
                    case
                      when t.state = 'completed' then r.completed_at
                      when t.state = 'failed' then r.failed_at
                      when t.state = 'cancelled' then t.cancelled_at
                    end,
                    t.enqueue_at
                  ) < $1
            order by t.task_id
            limit $2
              for update of t skip locked"#
    );
    let task_ids: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(select_query))
        .bind(cutoff)
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?;
    if task_ids.is_empty() {
        tx.commit().await?;
        return Ok(Some(0));
    }

    for table_prefix in ["r_", "c_", "w_"] {
        let delete_query = format!(
            r#"delete from absurd."{table_prefix}{queue}" where task_id = any($1::uuid[])"#
        );
        sqlx::query(sqlx::AssertSqlSafe(delete_query))
            .bind(&task_ids)
            .execute(&mut *tx)
            .await?;
    }
    let delete_tasks_query =
        format!(r#"delete from absurd."t_{queue}" where task_id = any($1::uuid[])"#);
    let deleted = sqlx::query(sqlx::AssertSqlSafe(delete_tasks_query))
        .bind(&task_ids)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    tx.commit().await?;
    Ok(Some(deleted as i64))
}

async fn set_batch_statement_timeout(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
) -> Result<(), WorkflowRuntimeError> {
    sqlx::query("select set_config('statement_timeout', $1, true)")
        .bind(BATCH_STATEMENT_TIMEOUT_MS)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn try_lock_queue(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    queue: &str,
) -> Result<bool, WorkflowRuntimeError> {
    let locked: bool = sqlx::query_scalar(
        "select pg_try_advisory_xact_lock(hashtextextended('centaur:absurd-cleanup:' || $1, 0))",
    )
    .bind(queue)
    .fetch_one(&mut **tx)
    .await?;
    Ok(locked)
}

#[cfg(test)]
mod tests {
    use std::{error::Error, str::FromStr};

    use absurd::{
        AwaitEventOptions, Client, ClientOptions, CreateQueueOptions, SpawnOptions,
        TaskResultSnapshot, WorkBatchOptions,
    };
    use serde_json::{Value, json};
    use sqlx::postgres::PgConnectOptions;
    use tokio::time::timeout;
    use uuid::Uuid;

    use super::*;
    use crate::WORKFLOW_QUEUE;

    #[test]
    fn queue_policy_keeps_workflow_tasks_and_prunes_operational_queues() {
        assert_eq!(
            policy_for_queue(WORKFLOW_QUEUE),
            QueueCleanupPolicy {
                checkpoint_ttl_secs: CHECKPOINT_TTL_SECS,
                task_ttl_secs: None,
            }
        );
        assert_eq!(
            policy_for_queue("custom_queue"),
            QueueCleanupPolicy {
                checkpoint_ttl_secs: CHECKPOINT_TTL_SECS,
                task_ttl_secs: None,
            }
        );
        assert_eq!(
            policy_for_queue(WORKFLOW_SCHEDULE_QUEUE),
            QueueCleanupPolicy {
                checkpoint_ttl_secs: CHECKPOINT_TTL_SECS,
                task_ttl_secs: Some(SCHEDULE_TASK_TTL_SECS),
            }
        );
        for queue in COMPANY_CONTEXT_QUEUES {
            assert_eq!(
                policy_for_queue(queue),
                QueueCleanupPolicy {
                    checkpoint_ttl_secs: CHECKPOINT_TTL_SECS,
                    task_ttl_secs: Some(COMPANY_CONTEXT_TASK_TTL_SECS),
                }
            );
        }
    }

    #[test]
    fn queue_name_validation_rejects_unsafe_identifiers() {
        assert!(is_valid_queue_name("centaur_workflows"));
        assert!(is_valid_queue_name("company-context_1"));
        assert!(!is_valid_queue_name(""));
        assert!(!is_valid_queue_name("bad;drop"));
        assert!(!is_valid_queue_name("bad\"quote"));
        assert!(!is_valid_queue_name(&"a".repeat(58)));
    }

    #[tokio::test]
    async fn cleanup_prunes_checkpoints_and_operational_queues_without_touching_workflow_history()
    -> Result<(), Box<dyn Error>> {
        let Ok(database_url) = std::env::var("SESSION_RUNTIME_TEST_DATABASE_URL") else {
            eprintln!("skipping: SESSION_RUNTIME_TEST_DATABASE_URL not set");
            return Ok(());
        };
        let admin = PgPool::connect(&database_url).await?;
        let database = format!("absurd_cleanup_test_{}", Uuid::new_v4().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("create database {database}")))
            .execute(&admin)
            .await?;
        let options = PgConnectOptions::from_str(&database_url)?.database(&database);
        let pool = PgPool::connect_with(options).await?;
        let result = check_cleanup(&pool).await;
        pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "drop database if exists {database} with (force)"
        )))
        .execute(&admin)
        .await?;
        admin.close().await;
        result
    }

    async fn check_cleanup(pool: &PgPool) -> Result<(), Box<dyn Error>> {
        for migration in [
            include_str!("../../centaur-session-sqlx/migrations/0007_absurd_workflows.sql"),
            include_str!(
                "../../centaur-session-sqlx/migrations/0008_absurd_complete_run_clears_failure.sql"
            ),
            include_str!(
                "../../centaur-session-sqlx/migrations/0009_absurd_await_event_task_guard.sql"
            ),
        ] {
            sqlx::raw_sql(migration).execute(pool).await?;
        }

        // Broken queue sorts first and fails; queues after it must still sweep.
        create_queue(pool, "aaa_broken").await?;
        sqlx::raw_sql("drop table absurd.c_aaa_broken")
            .execute(pool)
            .await?;

        // 1. centaur_workflows: prune old completed/cancelled checkpoints, keep
        //    ALL tasks, runs, idempotency keys, failed checkpoints, recent
        //    checkpoints, and sleeping checkpoints.
        let wf = create_queue(pool, WORKFLOW_QUEUE).await?;
        let old_wf = finish_task(&wf, "deploy:release-42", 45).await?;
        let recent_wf = finish_task(&wf, "deploy:release-43", 3).await?;
        let failed_wf = fail_task(&wf, "deploy:failed-1", 45).await?;
        let waiting_wf = wf.spawn("wait", json!({}), Default::default()).await?;
        wf.work_batch(WorkBatchOptions::default()).await?;
        let waiting_wf_id = age_task(pool, WORKFLOW_QUEUE, &waiting_wf.task_id, 45).await?;

        // 2. centaur_workflow_schedules: prune expired tasks/runs/checkpoints (>7d).
        let sched = create_queue(pool, WORKFLOW_SCHEDULE_QUEUE).await?;
        finish_task(&sched, "sched:old", 10).await?;
        let recent_sched = finish_task(&sched, "sched:recent", 3).await?;

        // 3. company_context: prune tasks >30d, prune checkpoints >7d.
        //    A failed task locked by a concurrent retry_task is skipped cleanly.
        let cc = create_queue(pool, "company_context").await?;
        finish_task(&cc, "cc:old", 35).await?;
        let retrying_cc = fail_task(&cc, "cc:retrying", 35).await?;
        let mid_cc = finish_task(&cc, "cc:mid", 14).await?;
        let recent_cc = finish_task(&cc, "cc:recent", 3).await?;

        assert_eq!(row_counts(pool, WORKFLOW_QUEUE).await?, (4, 4, 4, 1));
        assert_eq!(
            row_counts(pool, WORKFLOW_SCHEDULE_QUEUE).await?,
            (2, 2, 2, 0)
        );
        assert_eq!(row_counts(pool, "company_context").await?, (4, 4, 4, 0));

        // Simulate a concurrent absurd.retry_task locking retrying_cc, while
        // another replica holds the schedules advisory lock.
        let mut retry_tx = pool.begin().await?;
        sqlx::query("select * from absurd.retry_task('company_context', $1::uuid)")
            .bind(&retrying_cc)
            .execute(&mut *retry_tx)
            .await?;

        let mut replica = pool.begin().await?;
        sqlx::query(
            "select pg_advisory_xact_lock(hashtextextended('centaur:absurd-cleanup:centaur_workflow_schedules', 0))",
        )
        .execute(&mut *replica)
        .await?;
        sweep_once(pool).await?;
        assert_eq!(
            row_counts(pool, WORKFLOW_SCHEDULE_QUEUE).await?,
            (2, 2, 2, 0)
        );
        replica.rollback().await?;
        retry_tx.commit().await?;

        // centaur_workflows kept all 4 tasks + runs, deleted only old_wf's
        // checkpoint (recent_wf, waiting_wf, and failed_wf keep theirs).
        assert_eq!(row_counts(pool, WORKFLOW_QUEUE).await?, (4, 4, 3, 1));
        let failed_cp_count: i64 = sqlx::query_scalar(
            "select count(*) from absurd.c_centaur_workflows where task_id = $1::uuid",
        )
        .bind(&failed_wf)
        .fetch_one(pool)
        .await?;
        assert_eq!(failed_cp_count, 1);
        // Idempotency key of old_wf is still preserved!
        let dedup = wf
            .spawn(
                "finish",
                json!({}),
                SpawnOptions {
                    idempotency_key: Some("deploy:release-42".to_owned()),
                    ..SpawnOptions::default()
                },
            )
            .await?;
        assert_eq!(dedup.task_id, old_wf);
        assert!(!dedup.created);
        assert_ne!(recent_wf, old_wf);

        // company_context deleted cc:old (>30d), skipped retrying_cc (now
        // pending with 2 runs and its checkpoint intact!), kept cc:mid (14d)
        // without its checkpoint (>7d), and kept cc:recent (3d) with its checkpoint.
        assert_eq!(row_counts(pool, "company_context").await?, (3, 4, 2, 0));
        let mut kept_cc = vec![retrying_cc, mid_cc, recent_cc];
        kept_cc.sort();
        assert_eq!(task_ids(pool, "company_context").await?, kept_cc);

        // Now schedules lock is released: sched:old is deleted, sched:recent stays.
        sweep_once(pool).await?;
        assert_eq!(
            row_counts(pool, WORKFLOW_SCHEDULE_QUEUE).await?,
            (1, 1, 1, 0)
        );
        assert_eq!(
            task_ids(pool, WORKFLOW_SCHEDULE_QUEUE).await?,
            vec![recent_sched]
        );

        // Waiting task still wakes up and completes cleanly (its event placeholder
        // is untouched by cleanup).
        wf.emit_event("go", json!({"message": "ready"}), None)
            .await?;
        wf.work_batch(WorkBatchOptions::default()).await?;
        assert_eq!(
            wf.fetch_task_result(&waiting_wf_id, None).await?,
            Some(TaskResultSnapshot::Completed {
                result: json!({"message": "ready"})
            })
        );

        // Bounded sweep check: MAX_BATCHES_PER_QUEUE + 1 expired tasks drain in 2 sweeps.
        let bounded = create_queue(pool, "company_context_slack").await?;
        for n in 0..=MAX_BATCHES_PER_QUEUE {
            finish_task(&bounded, &format!("backlog-{n}"), 35).await?;
        }
        assert_eq!(
            row_counts(pool, "company_context_slack").await?,
            (
                (MAX_BATCHES_PER_QUEUE + 1) as i64,
                (MAX_BATCHES_PER_QUEUE + 1) as i64,
                (MAX_BATCHES_PER_QUEUE + 1) as i64,
                0
            )
        );
        let policy = policy_for_queue("company_context_slack");
        sweep_queue_with_limits(pool, "company_context_slack", policy, Utc::now(), 1, 1).await?;
        // 20 tasks deleted by task pass; the 1 remaining task's checkpoint is
        // also pruned by the checkpoint pass.
        assert_eq!(
            row_counts(pool, "company_context_slack").await?,
            (1, 1, 0, 0)
        );
        sweep_queue_with_limits(pool, "company_context_slack", policy, Utc::now(), 1, 1).await?;
        assert_eq!(
            row_counts(pool, "company_context_slack").await?,
            (0, 0, 0, 0)
        );

        timeout(Duration::from_secs(30), check_queue_creation_overlap(pool)).await?
    }

    /// Take `absurd.create_queue`'s table locks in its order (`r_` then `w_`),
    /// with a task cleanup batch arriving between them. Because `cleanup_tasks_batch`
    /// deletes `r_` before `w_`, it waits cleanly without deadlocking.
    async fn check_queue_creation_overlap(pool: &PgPool) -> Result<(), Box<dyn Error>> {
        let client = create_queue(pool, "company_context_slack_threads").await?;
        finish_task(&client, "expired", 35).await?;
        let mut creation = pool.begin().await?;
        sqlx::query("lock table absurd.r_company_context_slack_threads in share mode")
            .execute(&mut *creation)
            .await?;
        let sweep_pool = pool.clone();
        let policy = policy_for_queue("company_context_slack_threads");
        let sweep = tokio::spawn(async move {
            sweep_queue(
                &sweep_pool,
                "company_context_slack_threads",
                policy,
                Utc::now(),
            )
            .await
        });
        while !sqlx::query_scalar::<_, bool>(
            "select exists (select 1 from pg_locks
             where relation = 'absurd.r_company_context_slack_threads'::regclass and not granted)",
        )
        .fetch_one(pool)
        .await?
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        sqlx::query("lock table absurd.w_company_context_slack_threads in share mode")
            .execute(&mut *creation)
            .await?;
        creation.commit().await?;
        sweep.await??;
        assert_eq!(
            row_counts(pool, "company_context_slack_threads").await?,
            (0, 0, 0, 0)
        );
        Ok(())
    }

    async fn create_queue(pool: &PgPool, queue: &str) -> absurd::Result<Client> {
        let client = Client::from_pool_with_options(
            pool.clone(),
            ClientOptions {
                queue_name: queue.to_owned(),
                ..ClientOptions::default()
            },
        )?;
        client
            .create_queue(None, CreateQueueOptions::default())
            .await?;
        client.register_task("finish", |_: Value, ctx| async move {
            ctx.step("only", || async { Ok(json!("done")) }).await
        })?;
        client.register_task("wait", |_: Value, ctx| async move {
            ctx.step("before_wait", || async { Ok(json!("saved")) })
                .await?;
            ctx.await_event::<Value>("go", AwaitEventOptions::default())
                .await
        })?;
        client.register_task("fail_after_step", |_: Value, ctx| async move {
            ctx.step("side_effect", || async { Ok(json!("committed")) })
                .await?;
            Err::<Value, _>(crate::absurd_error(WorkflowRuntimeError::BadRequest(
                "boom".to_owned(),
            )))
        })?;
        Ok(client)
    }

    /// Run a task that commits one checkpoint and then fails permanently, then
    /// rewrite its UUIDv7 `task_id` and timestamps back by `days_ago`.
    async fn fail_task(
        client: &Client,
        idempotency_key: &str,
        days_ago: i64,
    ) -> Result<String, Box<dyn Error>> {
        let task = client
            .spawn(
                "fail_after_step",
                json!({}),
                SpawnOptions {
                    idempotency_key: Some(idempotency_key.to_owned()),
                    max_attempts: Some(1),
                    ..SpawnOptions::default()
                },
            )
            .await?;
        client.work_batch(WorkBatchOptions::default()).await?;
        age_task(client.pool(), client.queue_name(), &task.task_id, days_ago).await
    }

    /// Run a one-step task to completion and rewrite its UUIDv7 `task_id` and
    /// timestamps back by `days_ago`.
    async fn finish_task(
        client: &Client,
        idempotency_key: &str,
        days_ago: i64,
    ) -> Result<String, Box<dyn Error>> {
        let task = client
            .spawn(
                "finish",
                json!({}),
                SpawnOptions {
                    idempotency_key: Some(idempotency_key.to_owned()),
                    ..SpawnOptions::default()
                },
            )
            .await?;
        client.work_batch(WorkBatchOptions::default()).await?;
        age_task(client.pool(), client.queue_name(), &task.task_id, days_ago).await
    }

    /// Rewrite a task's UUIDv7 `task_id` (across t_/r_/c_/w_) and timestamps
    /// back by `days_ago` so UUIDv7 range bounds reflect its simulated age.
    async fn age_task(
        pool: &PgPool,
        queue: &str,
        task_id: &str,
        days_ago: i64,
    ) -> Result<String, Box<dyn Error>> {
        let old_ts = Utc::now() - chrono::Duration::days(days_ago);
        let new_id: String = sqlx::query_scalar(
            "select encode(
                set_byte(
                  set_byte(
                    overlay(uuid_send(gen_random_uuid()) placing substring(uuid_send(absurd.uuidv7_floor($1)) from 1 for 6) from 1 for 6),
                    6, (get_byte(uuid_send(gen_random_uuid()), 6) & 15) | (7 << 4)
                  ),
                  8, (get_byte(uuid_send(gen_random_uuid()), 8) & 63) | 128
                ),
                'hex'
              )::uuid::text",
        )
        .bind(old_ts)
        .fetch_one(pool)
        .await?;
        for sql in [
            format!(
                r#"update absurd."t_{queue}"
                      set task_id = $2::uuid,
                          enqueue_at = $3
                    where task_id = $1::uuid"#
            ),
            format!(
                r#"update absurd."r_{queue}"
                      set task_id = $2::uuid,
                          completed_at = case when state = 'completed' then $3 else completed_at end,
                          failed_at = case when state = 'failed' then $3 else failed_at end
                    where task_id = $1::uuid"#
            ),
            format!(
                r#"update absurd."c_{queue}"
                      set task_id = $2::uuid,
                          updated_at = $3
                    where task_id = $1::uuid"#
            ),
            format!(
                r#"update absurd."w_{queue}"
                      set task_id = $2::uuid
                    where task_id = $1::uuid"#
            ),
        ] {
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(task_id)
                .bind(&new_id)
                .bind(old_ts)
                .execute(pool)
                .await?;
        }
        Ok(new_id)
    }

    /// Task, run, checkpoint, and event rows left in `queue`.
    async fn row_counts(pool: &PgPool, queue: &str) -> sqlx::Result<(i64, i64, i64, i64)> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            r#"select (select count(*) from absurd."t_{queue}"),
                      (select count(*) from absurd."r_{queue}"),
                      (select count(*) from absurd."c_{queue}"),
                      (select count(*) from absurd."e_{queue}")"#
        )))
        .fetch_one(pool)
        .await
    }

    async fn task_ids(pool: &PgPool, queue: &str) -> sqlx::Result<Vec<String>> {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            r#"select task_id::text from absurd."t_{queue}" order by 1"#
        )))
        .fetch_all(pool)
        .await
    }
}
