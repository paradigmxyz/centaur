use std::time::Duration;

use sqlx::PgPool;
use tokio::time::{MissedTickBehavior, interval};
use tracing::{info, warn};

use crate::WorkflowRuntimeError;

/// The most `cleanup_limit` batches one sweep runs per queue. Each batch commits
/// on its own, but `absurd.cleanup_tasks` reads every finished task to pick its
/// rows, so a batch costs about the same however few rows it deletes: roughly
/// 1 second at 1 million finished tasks (PostgreSQL 16 on a laptop, 2026-12-31).
const CLEANUP_MAX_BATCHES: usize = 20;

#[derive(sqlx::FromRow)]
struct CleanupBatch {
    tasks_deleted: i32,
    events_deleted: i32,
}

pub(crate) fn spawn(pool: PgPool, sweep_interval: Duration) {
    tokio::spawn(async move {
        let mut tick = interval(sweep_interval);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if let Err(error) = sweep_once(&pool).await {
                warn!(%error, "absurd cleanup sweep failed");
            }
        }
    });
}

/// Delete expired tasks and events from every queue in `absurd.queues`,
/// including queues other services work, under each queue's stored policy.
async fn sweep_once(pool: &PgPool) -> Result<(), WorkflowRuntimeError> {
    let queues: Vec<(String, i32)> =
        sqlx::query_as("select queue_name, cleanup_limit from absurd.queues order by queue_name")
            .fetch_all(pool)
            .await?;
    for (queue, cleanup_limit) in queues {
        if let Err(error) = sweep_queue(pool, &queue, cleanup_limit).await {
            warn!(%error, queue, "absurd queue cleanup failed");
        }
    }
    Ok(())
}

async fn sweep_queue(
    pool: &PgPool,
    queue: &str,
    cleanup_limit: i32,
) -> Result<(), WorkflowRuntimeError> {
    let mut tasks_deleted = 0;
    let mut events_deleted = 0;
    for _ in 0..CLEANUP_MAX_BATCHES {
        let Some(batch) = cleanup_batch(pool, queue).await? else {
            break;
        };
        tasks_deleted += i64::from(batch.tasks_deleted);
        events_deleted += i64::from(batch.events_deleted);
        if batch.tasks_deleted < cleanup_limit && batch.events_deleted < cleanup_limit {
            break;
        }
    }
    if tasks_deleted > 0 || events_deleted > 0 {
        info!(
            queue,
            tasks_deleted, events_deleted, "deleted expired absurd tasks and events"
        );
    }
    Ok(())
}

/// Run one cleanup batch, or return `None` when another replica is cleaning the
/// queue. Concurrent `absurd.cleanup_tasks` calls pick the same oldest tasks and
/// can lock them in different orders, which PostgreSQL ends as a deadlock.
async fn cleanup_batch(
    pool: &PgPool,
    queue: &str,
) -> Result<Option<CleanupBatch>, WorkflowRuntimeError> {
    let mut tx = pool.begin().await?;
    let locked: bool = sqlx::query_scalar(
        "select pg_try_advisory_xact_lock(hashtextextended('centaur:absurd-cleanup:' || $1, 0))",
    )
    .bind(queue)
    .fetch_one(&mut *tx)
    .await?;
    if !locked {
        return Ok(None);
    }
    // absurd.create_queue, which every starting replica runs, locks the run table
    // before the wait table; cleanup_tasks locks them the other way round. Taking
    // the run table first keeps the two from deadlocking.
    let lock_runs: String = sqlx::query_scalar(
        "select format('lock table absurd.%I in row exclusive mode', 'r_' || $1)",
    )
    .bind(queue)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query(sqlx::AssertSqlSafe(lock_runs))
        .execute(&mut *tx)
        .await?;
    let batch =
        sqlx::query_as("select tasks_deleted, events_deleted from absurd.cleanup_all_queues($1)")
            .bind(queue)
            .fetch_one(&mut *tx)
            .await?;
    tx.commit().await?;
    Ok(Some(batch))
}

#[cfg(test)]
mod tests {
    use std::{error::Error, str::FromStr};

    use absurd::{
        AwaitEventOptions, Client, ClientOptions, CreateQueueOptions, QueuePolicyOptions,
        SpawnOptions, TaskResultSnapshot, WorkBatchOptions,
    };
    use serde_json::{Value, json};
    use sqlx::postgres::PgConnectOptions;
    use tokio::time::timeout;
    use uuid::Uuid;

    use super::*;

    #[tokio::test]
    async fn cleanup_deletes_only_expired_rows_and_drains_in_bounded_sweeps()
    -> Result<(), Box<dyn Error>> {
        let Ok(database_url) = std::env::var("SESSION_RUNTIME_TEST_DATABASE_URL") else {
            eprintln!("skipping: SESSION_RUNTIME_TEST_DATABASE_URL not set");
            return Ok(());
        };
        // A sweep covers every queue in its database, so it needs its own.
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
        // Sorts first and fails every sweep; the queues after it must still be cleaned.
        create_queue(pool, "broken", "30 days", 1000).await?;
        sqlx::raw_sql("drop table absurd.t_broken")
            .execute(pool)
            .await?;

        let short = create_queue(pool, "short", "7 days", 2).await?;
        let expired = finish_task(&short, "expired", 8).await?;
        for n in 0..4 {
            finish_task(&short, &format!("backlog-{n}"), 8).await?;
        }
        let recent = finish_task(&short, "recent", 6).await?;
        let waiting = short.spawn("wait", json!({}), Default::default()).await?;
        short.work_batch(WorkBatchOptions::default()).await?;
        sqlx::query(
            "update absurd.t_short set enqueue_at = now() - interval '60 days'
             where task_id = $1::uuid",
        )
        .bind(&waiting.task_id)
        .execute(pool)
        .await?;

        let long = create_queue(pool, "long", "30 days", 1000).await?;
        finish_task(&long, "expired", 31).await?;
        let within_long_ttl = finish_task(&long, "recent", 8).await?;

        assert_eq!(row_counts(pool, "short").await?, (7, 7, 6, 1));
        assert_eq!(row_counts(pool, "long").await?, (2, 2, 2, 0));

        // While another replica holds a queue's lock, the sweep leaves it alone.
        let mut replica = pool.begin().await?;
        sqlx::query(
            "select pg_advisory_xact_lock(hashtextextended('centaur:absurd-cleanup:short', 0))",
        )
        .execute(&mut *replica)
        .await?;
        sweep_once(pool).await?;
        assert_eq!(row_counts(pool, "short").await?, (7, 7, 6, 1));
        assert_eq!(row_counts(pool, "long").await?, (1, 1, 1, 0));
        assert_eq!(task_ids(pool, "long").await?, vec![within_long_ttl]);
        replica.rollback().await?;

        // Five expired tasks at two per batch drain in one sweep. The waiting
        // task has no checkpoint yet, and its event placeholder is deleted.
        sweep_once(pool).await?;
        assert_eq!(row_counts(pool, "short").await?, (2, 2, 1, 0));
        let mut kept = vec![recent.clone(), waiting.task_id.clone()];
        kept.sort();
        assert_eq!(task_ids(pool, "short").await?, kept);

        short
            .emit_event("go", json!({"message": "ready"}), None)
            .await?;
        short.work_batch(WorkBatchOptions::default()).await?;
        assert_eq!(
            short.fetch_task_result(&waiting.task_id, None).await?,
            Some(TaskResultSnapshot::Completed {
                result: json!({"message": "ready"})
            })
        );

        // A key lasts as long as its task.
        assert_eq!(finish_task(&short, "recent", 6).await?, recent);
        assert_ne!(finish_task(&short, "expired", 0).await?, expired);

        let bounded = create_queue(pool, "bounded", "7 days", 1).await?;
        for n in 0..=CLEANUP_MAX_BATCHES {
            finish_task(&bounded, &format!("backlog-{n}"), 8).await?;
        }
        assert_eq!(row_counts(pool, "bounded").await?, (21, 21, 21, 0));
        sweep_once(pool).await?;
        assert_eq!(row_counts(pool, "bounded").await?, (1, 1, 1, 0));
        sweep_once(pool).await?;
        assert_eq!(row_counts(pool, "bounded").await?, (0, 0, 0, 0));

        let events = create_queue(pool, "events", "7 days", 2).await?;
        for n in 0..5 {
            events
                .emit_event(&format!("event-{n}"), json!({}), None)
                .await?;
        }
        sqlx::query("update absurd.e_events set emitted_at = now() - interval '8 days'")
            .execute(pool)
            .await?;
        assert_eq!(row_counts(pool, "events").await?, (0, 0, 0, 5));
        sweep_once(pool).await?;
        assert_eq!(row_counts(pool, "events").await?, (0, 0, 0, 0));

        timeout(Duration::from_secs(30), check_queue_creation_overlap(pool)).await?
    }

    /// Take `absurd.create_queue`'s table locks in its order, with a sweep
    /// arriving between the first and the second.
    async fn check_queue_creation_overlap(pool: &PgPool) -> Result<(), Box<dyn Error>> {
        let client = create_queue(pool, "starting", "7 days", 1000).await?;
        finish_task(&client, "expired", 8).await?;
        let mut creation = pool.begin().await?;
        sqlx::query("lock table absurd.r_starting in share mode")
            .execute(&mut *creation)
            .await?;
        let sweep_pool = pool.clone();
        let sweep = tokio::spawn(async move { sweep_queue(&sweep_pool, "starting", 1000).await });
        while !sqlx::query_scalar::<_, bool>(
            "select exists (select 1 from pg_locks
             where relation = 'absurd.r_starting'::regclass and not granted)",
        )
        .fetch_one(pool)
        .await?
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        sqlx::query("lock table absurd.w_starting in share mode")
            .execute(&mut *creation)
            .await?;
        creation.commit().await?;
        sweep.await??;
        assert_eq!(row_counts(pool, "starting").await?, (0, 0, 0, 0));
        Ok(())
    }

    async fn create_queue(
        pool: &PgPool,
        queue: &str,
        cleanup_ttl: &str,
        cleanup_limit: i32,
    ) -> absurd::Result<Client> {
        let client = Client::from_pool_with_options(
            pool.clone(),
            ClientOptions {
                queue_name: queue.to_owned(),
                ..ClientOptions::default()
            },
        )?;
        client
            .create_queue(
                None,
                CreateQueueOptions {
                    policy: QueuePolicyOptions {
                        cleanup_ttl: Some(cleanup_ttl.to_owned()),
                        cleanup_limit: Some(cleanup_limit),
                        ..QueuePolicyOptions::default()
                    },
                    ..CreateQueueOptions::default()
                },
            )
            .await?;
        client.register_task("finish", |_: Value, ctx| async move {
            ctx.step("only", || async { Ok(json!("done")) }).await
        })?;
        client.register_task("wait", |_: Value, ctx| async move {
            ctx.await_event::<Value>("go", AwaitEventOptions::default())
                .await
        })?;
        Ok(client)
    }

    /// Run a one-step task to completion and move its finish time back.
    async fn finish_task(
        client: &Client,
        idempotency_key: &str,
        days_ago: i32,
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
        let updated = sqlx::query(sqlx::AssertSqlSafe(format!(
            "update absurd.r_{} set completed_at = now() - make_interval(days => $2)
             where task_id = $1::uuid and state = 'completed'",
            client.queue_name()
        )))
        .bind(&task.task_id)
        .bind(days_ago)
        .execute(client.pool())
        .await?;
        assert_eq!(updated.rows_affected(), 1);
        Ok(task.task_id)
    }

    /// Task, run, checkpoint, and event rows left in `queue`.
    async fn row_counts(pool: &PgPool, queue: &str) -> sqlx::Result<(i64, i64, i64, i64)> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select (select count(*) from absurd.t_{queue}), (select count(*) from absurd.r_{queue}),
                    (select count(*) from absurd.c_{queue}), (select count(*) from absurd.e_{queue})"
        )))
        .fetch_one(pool)
        .await
    }

    async fn task_ids(pool: &PgPool, queue: &str) -> sqlx::Result<Vec<String>> {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select task_id::text from absurd.t_{queue} order by 1"
        )))
        .fetch_all(pool)
        .await
    }
}
