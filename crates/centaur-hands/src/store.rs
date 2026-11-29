use std::collections::BTreeSet;

use async_trait::async_trait;
use sqlx::PgPool;
use thiserror::Error;
use time::OffsetDateTime;

use crate::model::{HandBox, HandSize, LeaseClaim};

pub type HandsResult<T> = Result<T, HandsError>;

#[derive(Debug, Error)]
pub enum HandsError {
    #[error(transparent)]
    Store(#[from] sqlx::Error),
    #[error("hand backend failed: {0}")]
    Backend(String),
    #[error("hand lease not found")]
    NotFound,
    #[error("the hand pool is at capacity")]
    Capacity,
    #[error("no hand became ready: {0}")]
    NotReady(String),
    #[error("invalid hand request: {0}")]
    Invalid(String),
    /// Another checkout won the per-thread unique claim. The caller must wait
    /// for that hand rather than touching it.
    #[error("another checkout is claiming a hand for this thread")]
    ThreadBusy,
}

/// The durable pool and lease state. Kept behind a trait so pool decisions are
/// testable without Postgres; [`PgHandStore`] carries the SQL that makes every
/// state transition conditional.
#[async_trait]
pub trait HandStore: Send + Sync {
    /// Insert the authoritative row before any proxy, Secret, or pod exists.
    async fn insert_creating(
        &self,
        id: &str,
        size: HandSize,
        pod_name: &str,
    ) -> HandsResult<HandBox>;
    /// Record the proxy id once the proxy exists, while still `creating`.
    async fn record_proxy(&self, id: &str, proxy_id: &str) -> HandsResult<Option<HandBox>>;
    /// Move `creating` to `warming` once the pod exists.
    async fn mark_warming(&self, id: &str, pod_ip: Option<&str>) -> HandsResult<Option<HandBox>>;
    /// `warming -> ready`, idempotent when the row is already `ready`.
    async fn mark_ready(&self, id: &str, pod_ip: &str) -> HandsResult<Option<HandBox>>;
    /// `ready -> binding` for one hand from the pool.
    async fn claim_ready(&self, size: HandSize, claim: &LeaseClaim)
    -> HandsResult<Option<HandBox>>;
    /// `ready -> binding` for a specific hand.
    async fn claim_specific(&self, id: &str, claim: &LeaseClaim) -> HandsResult<Option<HandBox>>;
    /// `binding -> leased`, only for the winning `lease_id`.
    async fn mark_leased(
        &self,
        id: &str,
        lease_id: &str,
        lease_duration: std::time::Duration,
    ) -> HandsResult<Option<HandBox>>;
    /// Push a live lease's expiry to `now + lease_duration`. Only a lease that
    /// is still `leased` under this `lease_id` and not yet expired is
    /// extended, so the sweeper's expiry transition and an extension can never
    /// both win.
    async fn extend_lease(
        &self,
        id: &str,
        lease_id: &str,
        lease_duration: std::time::Duration,
    ) -> HandsResult<Option<HandBox>>;
    /// `binding -> deleting` when proxy assignment or acknowledgement failed.
    async fn fail_binding(&self, id: &str, lease_id: &str) -> HandsResult<Option<HandBox>>;
    /// The thread's `binding` or `leased` row; at most one by construction.
    async fn find_thread_live(&self, thread_key: &str) -> HandsResult<Option<HandBox>>;
    async fn find_by_lease(&self, lease_id: &str) -> HandsResult<Option<HandBox>>;
    /// `leased -> deleting` for exactly this lease, only when it is expired.
    async fn expire_lease(
        &self,
        id: &str,
        lease_id: &str,
        now: OffsetDateTime,
    ) -> HandsResult<Option<HandBox>>;
    /// `leased -> deleting` for exactly this lease.
    async fn retire_leased(&self, id: &str, lease_id: &str) -> HandsResult<Option<HandBox>>;
    /// `binding -> deleting` for exactly this claim.
    async fn retire_binding(&self, id: &str, lease_id: &str) -> HandsResult<Option<HandBox>>;
    /// A named unleased state (`creating`, `warming`, or `ready`) to `deleting`.
    async fn retire_unleased(&self, id: &str, expected_state: &str)
    -> HandsResult<Option<HandBox>>;
    /// Delete the row only after its resources are gone.
    async fn delete_deleting(&self, id: &str) -> HandsResult<bool>;
    /// Hands that count against the global cap, excluding `deleting`.
    async fn total_hands(&self) -> HandsResult<usize>;
    /// Warming plus ready rows for one size.
    async fn count_pool(&self, size: HandSize) -> HandsResult<usize>;
    async fn list_stuck_creating(&self, older_than: OffsetDateTime) -> HandsResult<Vec<HandBox>>;
    async fn list_warming(&self) -> HandsResult<Vec<HandBox>>;
    async fn list_ready(&self) -> HandsResult<Vec<HandBox>>;
    async fn list_binding(&self) -> HandsResult<Vec<HandBox>>;
    async fn list_leased(&self) -> HandsResult<Vec<HandBox>>;
    async fn list_deleting(&self) -> HandsResult<Vec<HandBox>>;
    async fn live_ids(&self) -> HandsResult<BTreeSet<String>>;
}

/// Postgres-backed pool and lease state. api-rs applies the `hand_boxes`
/// migration through the session database migrator.
#[derive(Clone, Debug)]
pub struct PgHandStore {
    pool: PgPool,
}

impl PgHandStore {
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    #[must_use]
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }
}

fn is_unique_violation(error: &sqlx::Error) -> bool {
    matches!(
        error,
        sqlx::Error::Database(database) if database.code().as_deref() == Some("23505")
    )
}

fn busy_or(error: sqlx::Error) -> HandsError {
    if is_unique_violation(&error) {
        HandsError::ThreadBusy
    } else {
        error.into()
    }
}

#[async_trait]
impl HandStore for PgHandStore {
    async fn insert_creating(
        &self,
        id: &str,
        size: HandSize,
        pod_name: &str,
    ) -> HandsResult<HandBox> {
        Ok(sqlx::query_as::<_, HandBox>(
            r#"
            insert into hand_boxes (id, size, state, pod_name)
            values ($1, $2, 'creating', $3)
            returning *
            "#,
        )
        .bind(id)
        .bind(size.as_str())
        .bind(pod_name)
        .fetch_one(&self.pool)
        .await?)
    }

    async fn record_proxy(&self, id: &str, proxy_id: &str) -> HandsResult<Option<HandBox>> {
        Ok(sqlx::query_as::<_, HandBox>(
            r#"
            update hand_boxes
            set iron_proxy_id = $2, updated_at = now()
            where id = $1 and state = 'creating'
            returning *
            "#,
        )
        .bind(id)
        .bind(proxy_id)
        .fetch_optional(&self.pool)
        .await?)
    }

    async fn mark_warming(&self, id: &str, pod_ip: Option<&str>) -> HandsResult<Option<HandBox>> {
        Ok(sqlx::query_as::<_, HandBox>(
            r#"
            update hand_boxes
            set state = 'warming',
                pod_ip = coalesce($2, pod_ip),
                updated_at = now()
            where id = $1 and state = 'creating'
            returning *
            "#,
        )
        .bind(id)
        .bind(pod_ip)
        .fetch_optional(&self.pool)
        .await?)
    }

    async fn mark_ready(&self, id: &str, pod_ip: &str) -> HandsResult<Option<HandBox>> {
        Ok(sqlx::query_as::<_, HandBox>(
            r#"
            update hand_boxes
            set state = 'ready',
                pod_ip = case when state = 'warming' then $2 else pod_ip end,
                updated_at = case when state = 'warming' then now() else updated_at end
            where id = $1 and state in ('warming', 'ready')
            returning *
            "#,
        )
        .bind(id)
        .bind(pod_ip)
        .fetch_optional(&self.pool)
        .await?)
    }

    async fn claim_ready(
        &self,
        size: HandSize,
        claim: &LeaseClaim,
    ) -> HandsResult<Option<HandBox>> {
        let claimed = sqlx::query_as::<_, HandBox>(
            r#"
            update hand_boxes
            set state = 'binding',
                lease_id = $2,
                thread_key = $3,
                principal = $4,
                binding_at = now(),
                updated_at = now()
            where id = (
                select id from hand_boxes
                where state = 'ready' and size = $1
                order by created_at
                for update skip locked
                limit 1
            )
            returning *
            "#,
        )
        .bind(size.as_str())
        .bind(&claim.lease_id)
        .bind(&claim.thread_key)
        .bind(&claim.principal)
        .fetch_optional(&self.pool)
        .await;
        claimed.map_err(busy_or)
    }

    async fn claim_specific(&self, id: &str, claim: &LeaseClaim) -> HandsResult<Option<HandBox>> {
        let claimed = sqlx::query_as::<_, HandBox>(
            r#"
            update hand_boxes
            set state = 'binding',
                lease_id = $2,
                thread_key = $3,
                principal = $4,
                binding_at = now(),
                updated_at = now()
            where id = $1 and state = 'ready'
            returning *
            "#,
        )
        .bind(id)
        .bind(&claim.lease_id)
        .bind(&claim.thread_key)
        .bind(&claim.principal)
        .fetch_optional(&self.pool)
        .await;
        claimed.map_err(busy_or)
    }

    async fn mark_leased(
        &self,
        id: &str,
        lease_id: &str,
        lease_duration: std::time::Duration,
    ) -> HandsResult<Option<HandBox>> {
        Ok(sqlx::query_as::<_, HandBox>(
            r#"
            update hand_boxes
            set state = 'leased',
                leased_at = now(),
                lease_expires_at = now() + $3,
                updated_at = now()
            where id = $1 and state = 'binding' and lease_id = $2
            returning *
            "#,
        )
        .bind(id)
        .bind(lease_id)
        .bind(lease_duration)
        .fetch_optional(&self.pool)
        .await?)
    }

    async fn extend_lease(
        &self,
        id: &str,
        lease_id: &str,
        lease_duration: std::time::Duration,
    ) -> HandsResult<Option<HandBox>> {
        Ok(sqlx::query_as::<_, HandBox>(
            r#"
            update hand_boxes
            set lease_expires_at = now() + $3,
                updated_at = now()
            where id = $1
              and state = 'leased'
              and lease_id = $2
              and lease_expires_at > now()
            returning *
            "#,
        )
        .bind(id)
        .bind(lease_id)
        .bind(lease_duration)
        .fetch_optional(&self.pool)
        .await?)
    }

    async fn fail_binding(&self, id: &str, lease_id: &str) -> HandsResult<Option<HandBox>> {
        self.retire_binding(id, lease_id).await
    }

    async fn find_thread_live(&self, thread_key: &str) -> HandsResult<Option<HandBox>> {
        Ok(sqlx::query_as::<_, HandBox>(
            r#"
            select * from hand_boxes
            where thread_key = $1 and state in ('binding', 'leased')
            order by binding_at desc nulls last
            limit 1
            "#,
        )
        .bind(thread_key)
        .fetch_optional(&self.pool)
        .await?)
    }

    async fn find_by_lease(&self, lease_id: &str) -> HandsResult<Option<HandBox>> {
        Ok(
            sqlx::query_as::<_, HandBox>("select * from hand_boxes where lease_id = $1 limit 1")
                .bind(lease_id)
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    async fn expire_lease(
        &self,
        id: &str,
        lease_id: &str,
        now: OffsetDateTime,
    ) -> HandsResult<Option<HandBox>> {
        Ok(sqlx::query_as::<_, HandBox>(
            r#"
            update hand_boxes
            set state = 'deleting', updated_at = now()
            where id = $1 and lease_id = $2 and state = 'leased' and lease_expires_at <= $3
            returning *
            "#,
        )
        .bind(id)
        .bind(lease_id)
        .bind(now)
        .fetch_optional(&self.pool)
        .await?)
    }

    async fn retire_leased(&self, id: &str, lease_id: &str) -> HandsResult<Option<HandBox>> {
        Ok(sqlx::query_as::<_, HandBox>(
            r#"
            update hand_boxes
            set state = 'deleting', updated_at = now()
            where id = $1 and lease_id = $2 and state = 'leased'
            returning *
            "#,
        )
        .bind(id)
        .bind(lease_id)
        .fetch_optional(&self.pool)
        .await?)
    }

    async fn retire_binding(&self, id: &str, lease_id: &str) -> HandsResult<Option<HandBox>> {
        Ok(sqlx::query_as::<_, HandBox>(
            r#"
            update hand_boxes
            set state = 'deleting', updated_at = now()
            where id = $1 and lease_id = $2 and state = 'binding'
            returning *
            "#,
        )
        .bind(id)
        .bind(lease_id)
        .fetch_optional(&self.pool)
        .await?)
    }

    async fn retire_unleased(
        &self,
        id: &str,
        expected_state: &str,
    ) -> HandsResult<Option<HandBox>> {
        Ok(sqlx::query_as::<_, HandBox>(
            r#"
            update hand_boxes
            set state = 'deleting', updated_at = now()
            where id = $1 and state = $2
            returning *
            "#,
        )
        .bind(id)
        .bind(expected_state)
        .fetch_optional(&self.pool)
        .await?)
    }

    async fn delete_deleting(&self, id: &str) -> HandsResult<bool> {
        let result = sqlx::query("delete from hand_boxes where id = $1 and state = 'deleting'")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    async fn total_hands(&self) -> HandsResult<usize> {
        let count: i64 =
            sqlx::query_scalar("select count(*) from hand_boxes where state <> 'deleting'")
                .fetch_one(&self.pool)
                .await?;
        Ok(count.max(0) as usize)
    }

    async fn count_pool(&self, size: HandSize) -> HandsResult<usize> {
        let count: i64 = sqlx::query_scalar(
            "select count(*) from hand_boxes \
             where size = $1 and state in ('warming', 'ready')",
        )
        .bind(size.as_str())
        .fetch_one(&self.pool)
        .await?;
        Ok(count.max(0) as usize)
    }

    async fn list_stuck_creating(&self, older_than: OffsetDateTime) -> HandsResult<Vec<HandBox>> {
        Ok(sqlx::query_as::<_, HandBox>(
            "select * from hand_boxes \
             where state = 'creating' and updated_at < $1 order by updated_at",
        )
        .bind(older_than)
        .fetch_all(&self.pool)
        .await?)
    }

    async fn list_warming(&self) -> HandsResult<Vec<HandBox>> {
        Ok(sqlx::query_as::<_, HandBox>(
            "select * from hand_boxes where state = 'warming' order by created_at",
        )
        .fetch_all(&self.pool)
        .await?)
    }

    async fn list_ready(&self) -> HandsResult<Vec<HandBox>> {
        Ok(sqlx::query_as::<_, HandBox>(
            "select * from hand_boxes where state = 'ready' order by created_at",
        )
        .fetch_all(&self.pool)
        .await?)
    }

    async fn list_binding(&self) -> HandsResult<Vec<HandBox>> {
        Ok(sqlx::query_as::<_, HandBox>(
            "select * from hand_boxes where state = 'binding' order by binding_at",
        )
        .fetch_all(&self.pool)
        .await?)
    }

    async fn list_leased(&self) -> HandsResult<Vec<HandBox>> {
        Ok(sqlx::query_as::<_, HandBox>(
            "select * from hand_boxes where state = 'leased' order by leased_at",
        )
        .fetch_all(&self.pool)
        .await?)
    }

    async fn list_deleting(&self) -> HandsResult<Vec<HandBox>> {
        Ok(sqlx::query_as::<_, HandBox>(
            "select * from hand_boxes where state = 'deleting' order by updated_at",
        )
        .fetch_all(&self.pool)
        .await?)
    }

    async fn live_ids(&self) -> HandsResult<BTreeSet<String>> {
        let ids: Vec<String> = sqlx::query_scalar("select id from hand_boxes")
            .fetch_all(&self.pool)
            .await?;
        Ok(ids.into_iter().collect())
    }
}

#[cfg(test)]
mod tests {
    use centaur_session_sqlx::{PgSessionStore, TextSearchBackend};
    use sqlx::postgres::PgPoolOptions;

    use super::*;
    use crate::model::new_lease_id;

    /// Postgres stores microseconds; truncate so round-tripped timestamps
    /// compare equal.
    fn now_micros() -> OffsetDateTime {
        let now = OffsetDateTime::now_utc();
        now.replace_nanosecond(now.nanosecond() / 1_000 * 1_000)
            .expect("a truncated nanosecond is valid")
    }

    /// Migrations take an advisory lock; concurrent tests running them on one
    /// database deadlock, so run them once per process.
    static MIGRATED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();

    /// Store tests claim from one shared table, so they run one at a time on
    /// an emptied table. Use a dedicated test database.
    static EXCLUSIVE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    async fn test_store() -> Option<(PgHandStore, tokio::sync::MutexGuard<'static, ()>)> {
        let url = std::env::var("HANDS_TEST_DATABASE_URL")
            .or_else(|_| std::env::var("SESSION_RUNTIME_TEST_DATABASE_URL"))
            .or_else(|_| std::env::var("SESSION_SQLX_TEST_DATABASE_URL"))
            .ok()?;
        let session = PgSessionStore::new(
            PgPoolOptions::new()
                .connect(&url)
                .await
                .expect("connect hand test database"),
        );
        MIGRATED
            .get_or_init(|| async {
                session
                    .run_migrations(TextSearchBackend::Postgres)
                    .await
                    .expect("run session migrations");
            })
            .await;
        let guard = EXCLUSIVE.lock().await;
        sqlx::query("delete from hand_boxes")
            .execute(session.pool())
            .await
            .expect("empty hand_boxes");
        Some((PgHandStore::new(session.pool().clone()), guard))
    }

    fn claim(thread: &str) -> LeaseClaim {
        LeaseClaim {
            lease_id: new_lease_id(),
            thread_key: thread.to_owned(),
            principal: "prn_hand_test".to_owned(),
        }
    }

    async fn ready_hand(store: &PgHandStore, id: &str, size: HandSize) -> HandBox {
        store
            .insert_creating(id, size, "hand-test")
            .await
            .expect("insert creating");
        store
            .record_proxy(id, &format!("prx_{id}"))
            .await
            .expect("record proxy")
            .expect("creating row");
        store
            .mark_warming(id, Some("10.0.0.9"))
            .await
            .expect("mark warming")
            .expect("creating row");
        store
            .mark_ready(id, "10.0.0.9")
            .await
            .expect("mark ready")
            .expect("warming row")
    }

    #[tokio::test]
    async fn every_state_transition_is_conditional() {
        let Some((store, _exclusive)) = test_store().await else {
            eprintln!("skipping: set HANDS_TEST_DATABASE_URL to a Postgres URL");
            return;
        };
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let id = format!("hnd_{}", &suffix[..10]);
        let thread = format!("test:hands:{suffix}");
        let claim = claim(&thread);

        let creating = store
            .insert_creating(&id, HandSize::Default, "hand-test")
            .await
            .expect("insert creating");
        assert_eq!(creating.state, "creating");
        assert!(
            store
                .claim_ready(HandSize::Default, &claim)
                .await
                .expect("claim before ready")
                .is_none()
        );

        let recorded = store
            .record_proxy(&id, "prx_conditional")
            .await
            .expect("record proxy")
            .expect("creating row");
        assert_eq!(recorded.iron_proxy_id.as_deref(), Some("prx_conditional"));
        store
            .mark_warming(&id, Some("10.0.0.10"))
            .await
            .expect("mark warming")
            .expect("creating row");
        assert!(
            store
                .record_proxy(&id, "prx_late")
                .await
                .expect("late record")
                .is_none(),
            "record_proxy is creating-only"
        );
        store
            .mark_ready(&id, "10.0.0.10")
            .await
            .expect("mark ready")
            .expect("warming row");
        // Idempotent, but does not rewrite the pod IP of an already-ready row.
        let ready_again = store
            .mark_ready(&id, "10.0.0.99")
            .await
            .expect("mark ready again")
            .expect("ready row");
        assert_eq!(ready_again.pod_ip.as_deref(), Some("10.0.0.10"));

        let binding = store
            .claim_ready(HandSize::Default, &claim)
            .await
            .expect("claim")
            .expect("ready row");
        assert_eq!(binding.state, "binding");
        assert_eq!(binding.lease_id.as_deref(), Some(claim.lease_id.as_str()));
        assert_eq!(binding.principal.as_deref(), Some("prn_hand_test"));
        assert!(binding.binding_at.is_some());
        assert!(binding.leased_at.is_none());
        assert!(
            store
                .find_thread_live(&thread)
                .await
                .expect("find live")
                .expect("binding row")
                .principal
                .as_deref()
                == Some("prn_hand_test")
        );
        assert!(
            store
                .mark_leased(&id, "hls_wrong", std::time::Duration::from_secs(60))
                .await
                .expect("wrong lease")
                .is_none()
        );

        let leased = store
            .mark_leased(&id, &claim.lease_id, std::time::Duration::from_secs(60))
            .await
            .expect("mark leased")
            .expect("binding row");
        assert_eq!(leased.state, "leased");
        let leased_at = leased.leased_at.expect("leased_at is set");
        let expires_at = leased.lease_expires_at.expect("expiry is set");
        let ttl = expires_at - leased_at;
        assert!(
            ttl >= time::Duration::seconds(59) && ttl <= time::Duration::seconds(61),
            "expiry is leased_at + the configured lease duration, got {ttl:?}"
        );
        assert!(
            store
                .mark_leased(&id, &claim.lease_id, std::time::Duration::from_secs(60))
                .await
                .expect("mark leased twice")
                .is_none(),
            "mark_leased is binding-only"
        );

        assert!(
            store
                .retire_unleased(&id, "ready")
                .await
                .expect("wrong state")
                .is_none()
        );
        assert!(
            store
                .delete_deleting(&id)
                .await
                .expect("delete leased")
                .eq(&false),
            "a leased row is not deleted by delete_deleting"
        );
        let deleting = store
            .retire_leased(&id, &claim.lease_id)
            .await
            .expect("retire")
            .expect("leased row");
        assert_eq!(deleting.state, "deleting");
        assert!(
            store
                .delete_deleting(&id)
                .await
                .expect("delete deleting row")
        );
        assert!(
            store
                .find_by_lease(&claim.lease_id)
                .await
                .expect("find deleted")
                .is_none()
        );
    }

    #[tokio::test]
    async fn the_partial_unique_index_guards_binding_and_leased_rows() {
        let Some((store, _exclusive)) = test_store().await else {
            eprintln!("skipping: set HANDS_TEST_DATABASE_URL to a Postgres URL");
            return;
        };
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let thread = format!("test:hands:unique:{suffix}");
        let first_id = format!("hnd_{}", &suffix[..10]);
        let second_id = format!("hnd_{}", &suffix[10..20]);
        let third_id = format!("hnd_{}", &suffix[20..30]);
        for id in [&first_id, &second_id, &third_id] {
            ready_hand(&store, id, HandSize::Default).await;
        }

        let first = claim(&thread);
        let winner = store
            .claim_ready(HandSize::Default, &first)
            .await
            .expect("first claim")
            .expect("a hand");
        assert_eq!(winner.state, "binding");

        let duplicate = claim(&thread);
        assert!(
            matches!(
                store.claim_ready(HandSize::Default, &duplicate).await,
                Err(HandsError::ThreadBusy)
            ),
            "a second binding row for one thread violates the unique index"
        );
        assert!(
            matches!(
                store.claim_specific(&second_id, &duplicate).await,
                Err(HandsError::ThreadBusy)
            ),
            "a specific claim honors the same index"
        );

        // Once leased, the thread still owns exactly one row.
        let leased = store
            .mark_leased(
                &winner.id,
                &first.lease_id,
                std::time::Duration::from_secs(60),
            )
            .await
            .expect("mark leased")
            .expect("binding row");
        assert!(matches!(
            store.claim_ready(HandSize::Default, &duplicate).await,
            Err(HandsError::ThreadBusy)
        ));
        assert_eq!(
            store
                .find_thread_live(&thread)
                .await
                .expect("find live")
                .expect("leased row")
                .id,
            leased.id
        );

        // A different thread is not blocked by the index.
        let other = claim(&format!("test:hands:other:{suffix}"));
        assert!(
            store
                .claim_ready(HandSize::Default, &other)
                .await
                .expect("other thread claims")
                .is_some()
        );

        // Deleting the first row releases the thread's slot.
        store
            .retire_leased(&leased.id, &first.lease_id)
            .await
            .expect("retire")
            .expect("leased row");
        store
            .delete_deleting(&leased.id)
            .await
            .expect("delete retired row");
        let retry = claim(&thread);
        assert!(
            store
                .claim_specific(&third_id, &retry)
                .await
                .expect("retry after deletion")
                .is_some()
                || store
                    .claim_ready(HandSize::Default, &retry)
                    .await
                    .expect("claim ready after deletion")
                    .is_some()
        );
    }

    #[tokio::test]
    async fn retire_and_expiry_require_the_exact_lease() {
        let Some((store, _exclusive)) = test_store().await else {
            eprintln!("skipping: set HANDS_TEST_DATABASE_URL to a Postgres URL");
            return;
        };
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let id = format!("hnd_{}", &suffix[..10]);
        let thread = format!("test:hands:expiry:{suffix}");
        ready_hand(&store, &id, HandSize::Default).await;
        let claim = claim(&thread);
        store
            .claim_ready(HandSize::Default, &claim)
            .await
            .expect("claim")
            .expect("ready row");
        store
            .mark_leased(&id, &claim.lease_id, std::time::Duration::from_secs(60))
            .await
            .expect("mark leased")
            .expect("binding row");

        let live = store
            .find_thread_live(&thread)
            .await
            .expect("find live")
            .expect("leased row");
        assert!(live.belongs_to(&thread, "prn_hand_test"));
        assert!(
            store
                .extend_lease(&id, "hls_wrong", std::time::Duration::from_secs(600))
                .await
                .expect("wrong lease extension")
                .is_none(),
            "only the exact lease is extended"
        );
        let extended = store
            .extend_lease(&id, &claim.lease_id, std::time::Duration::from_secs(600))
            .await
            .expect("extend")
            .expect("live lease");
        assert!(
            extended.lease_expires_at > live.lease_expires_at,
            "extension pushes the expiry out"
        );
        assert!(
            store
                .retire_leased(&id, "hls_wrong")
                .await
                .expect("wrong lease")
                .is_none()
        );

        // An expired lease is only expired for its exact lease id.
        sqlx::query("update hand_boxes set lease_expires_at = $2 where id = $1")
            .bind(&id)
            .bind(now_micros() - time::Duration::seconds(1))
            .execute(store.pool())
            .await
            .expect("expire row");
        assert!(
            store
                .extend_lease(&id, &claim.lease_id, std::time::Duration::from_secs(600))
                .await
                .expect("extend expired")
                .is_none(),
            "an expired lease is never revived"
        );
        assert!(
            store
                .expire_lease(&id, "hls_wrong", now_micros())
                .await
                .expect("wrong lease expiry")
                .is_none()
        );
        let expired = store
            .expire_lease(&id, &claim.lease_id, now_micros())
            .await
            .expect("expire")
            .expect("expired row");
        assert_eq!(expired.state, "deleting");
        assert!(
            store
                .retire_leased(&id, &claim.lease_id)
                .await
                .expect("retire already deleting")
                .is_none()
        );
        store
            .delete_deleting(&id)
            .await
            .expect("delete expired row");
    }

    #[tokio::test]
    async fn bind_failure_and_wrong_lease_retirement_only_touch_the_winner() {
        let Some((store, _exclusive)) = test_store().await else {
            eprintln!("skipping: set HANDS_TEST_DATABASE_URL to a Postgres URL");
            return;
        };
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let id = format!("hnd_{}", &suffix[..10]);
        let thread = format!("test:hands:binding:{suffix}");
        ready_hand(&store, &id, HandSize::Default).await;
        let claim = claim(&thread);
        store
            .claim_ready(HandSize::Default, &claim)
            .await
            .expect("claim")
            .expect("ready row");
        assert!(
            store
                .fail_binding(&id, "hls_wrong")
                .await
                .expect("wrong lease")
                .is_none()
        );
        let failed = store
            .fail_binding(&id, &claim.lease_id)
            .await
            .expect("fail binding")
            .expect("binding row");
        assert_eq!(failed.state, "deleting");
        assert!(
            store
                .retire_binding(&id, &claim.lease_id)
                .await
                .expect("second retire")
                .is_none()
        );
        store
            .delete_deleting(&id)
            .await
            .expect("delete failed binding");
    }

    #[tokio::test]
    async fn stale_binding_rows_are_listed_by_binding_time() {
        let Some((store, _exclusive)) = test_store().await else {
            eprintln!("skipping: set HANDS_TEST_DATABASE_URL to a Postgres URL");
            return;
        };
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let id = format!("hnd_{}", &suffix[..10]);
        let thread = format!("test:hands:stale:{suffix}");
        ready_hand(&store, &id, HandSize::Default).await;
        let claim = claim(&thread);
        store
            .claim_ready(HandSize::Default, &claim)
            .await
            .expect("claim")
            .expect("ready row");
        let binding = store.list_binding().await.expect("list binding");
        assert_eq!(binding.len(), 1);
        assert!(binding[0].binding_at.is_some());
        store
            .retire_binding(&id, &claim.lease_id)
            .await
            .expect("retire stale binding")
            .expect("binding row");
        store
            .delete_deleting(&id)
            .await
            .expect("delete stale binding");
    }
}
