use async_trait::async_trait;
use sqlx::PgPool;
use thiserror::Error;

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
    /// Another checkout won the per-thread unique claim. The caller must wait
    /// for that hand rather than touching it.
    #[error("another checkout is claiming a hand for this thread")]
    ThreadBusy,
}

/// The durable pool and lease state. Every state change is one conditional
/// update that returns the row only to the caller that made it, so only that
/// caller touches the hand's resources. Kept behind a trait so pool decisions
/// are testable without Postgres.
#[async_trait]
pub trait HandStore: Send + Sync {
    /// Every row. The table holds at most the pool's cap of hands, so the
    /// pool filters in memory.
    async fn list_all(&self) -> HandsResult<Vec<HandBox>>;
    /// The thread's `binding` or `leased` row; at most one by construction.
    async fn find_thread_live(&self, thread_key: &str) -> HandsResult<Option<HandBox>>;
    /// Insert the authoritative row before any proxy, Secret, or pod exists.
    async fn insert_creating(
        &self,
        id: &str,
        size: HandSize,
        pod_name: &str,
    ) -> HandsResult<HandBox>;
    /// `creating -> warming` once the proxy and pod exist, recording the proxy.
    async fn mark_warming(&self, id: &str, proxy_id: &str) -> HandsResult<Option<HandBox>>;
    /// `warming -> ready` with the pod's IP.
    async fn mark_ready(&self, id: &str, pod_ip: &str) -> HandsResult<Option<HandBox>>;
    /// `ready -> binding` for the oldest ready hand of `size`.
    async fn claim_ready(&self, size: HandSize, claim: &LeaseClaim)
    -> HandsResult<Option<HandBox>>;
    /// `binding -> leased`, only for the winning `lease_id`.
    async fn mark_leased(
        &self,
        id: &str,
        lease_id: &str,
        lease_duration: std::time::Duration,
    ) -> HandsResult<Option<HandBox>>;
    /// Push the owner's live lease to `now + lease_duration`. Only a lease
    /// still `leased` to this thread and principal, and not yet expired, is
    /// extended: an expired lease is never revived.
    async fn extend_lease(
        &self,
        lease_id: &str,
        thread_key: &str,
        principal: &str,
        lease_duration: std::time::Duration,
    ) -> HandsResult<Option<HandBox>>;
    /// `leased -> deleting` for exactly this lease, only when it is expired.
    /// The database's clock decides expiry, the same clock `mark_leased` and
    /// `extend_lease` use, so the two can never disagree about a lease.
    async fn expire_lease(&self, id: &str, lease_id: &str) -> HandsResult<Option<HandBox>>;
    /// `expected_state -> deleting`, for exactly this lease when one is given.
    async fn retire(
        &self,
        id: &str,
        expected_state: &str,
        lease_id: Option<&str>,
    ) -> HandsResult<Option<HandBox>>;
    /// Delete the row only after its resources are gone.
    async fn delete_deleting(&self, id: &str) -> HandsResult<bool>;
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

#[async_trait]
impl HandStore for PgHandStore {
    async fn list_all(&self) -> HandsResult<Vec<HandBox>> {
        Ok(
            sqlx::query_as::<_, HandBox>("select * from hand_boxes order by created_at")
                .fetch_all(&self.pool)
                .await?,
        )
    }

    async fn find_thread_live(&self, thread_key: &str) -> HandsResult<Option<HandBox>> {
        Ok(sqlx::query_as::<_, HandBox>(
            "select * from hand_boxes where thread_key = $1 and state in ('binding', 'leased')",
        )
        .bind(thread_key)
        .fetch_optional(&self.pool)
        .await?)
    }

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

    async fn mark_warming(&self, id: &str, proxy_id: &str) -> HandsResult<Option<HandBox>> {
        Ok(sqlx::query_as::<_, HandBox>(
            r#"
            update hand_boxes
            set state = 'warming', iron_proxy_id = $2, updated_at = now()
            where id = $1 and state = 'creating'
            returning *
            "#,
        )
        .bind(id)
        .bind(proxy_id)
        .fetch_optional(&self.pool)
        .await?)
    }

    async fn mark_ready(&self, id: &str, pod_ip: &str) -> HandsResult<Option<HandBox>> {
        Ok(sqlx::query_as::<_, HandBox>(
            r#"
            update hand_boxes
            set state = 'ready', pod_ip = $2, updated_at = now()
            where id = $1 and state = 'warming'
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
        sqlx::query_as::<_, HandBox>(
            r#"
            update hand_boxes
            set state = 'binding',
                lease_id = $2,
                thread_key = $3,
                principal = $4,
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
        .await
        .map_err(|error| {
            if is_unique_violation(&error) {
                HandsError::ThreadBusy
            } else {
                error.into()
            }
        })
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
        lease_id: &str,
        thread_key: &str,
        principal: &str,
        lease_duration: std::time::Duration,
    ) -> HandsResult<Option<HandBox>> {
        Ok(sqlx::query_as::<_, HandBox>(
            r#"
            update hand_boxes
            set lease_expires_at = now() + $4,
                updated_at = now()
            where lease_id = $1
              and thread_key = $2
              and principal = $3
              and state = 'leased'
              and lease_expires_at > now()
            returning *
            "#,
        )
        .bind(lease_id)
        .bind(thread_key)
        .bind(principal)
        .bind(lease_duration)
        .fetch_optional(&self.pool)
        .await?)
    }

    async fn expire_lease(&self, id: &str, lease_id: &str) -> HandsResult<Option<HandBox>> {
        Ok(sqlx::query_as::<_, HandBox>(
            r#"
            update hand_boxes
            set state = 'deleting', updated_at = now()
            where id = $1 and lease_id = $2 and state = 'leased' and lease_expires_at <= now()
            returning *
            "#,
        )
        .bind(id)
        .bind(lease_id)
        .fetch_optional(&self.pool)
        .await?)
    }

    async fn retire(
        &self,
        id: &str,
        expected_state: &str,
        lease_id: Option<&str>,
    ) -> HandsResult<Option<HandBox>> {
        Ok(sqlx::query_as::<_, HandBox>(
            r#"
            update hand_boxes
            set state = 'deleting', updated_at = now()
            where id = $1 and state = $2 and ($3::text is null or lease_id = $3)
            returning *
            "#,
        )
        .bind(id)
        .bind(expected_state)
        .bind(lease_id)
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
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use centaur_session_sqlx::{PgSessionStore, TextSearchBackend};
    use sqlx::postgres::PgPoolOptions;
    use time::OffsetDateTime;

    use super::*;
    use crate::model::new_lease_id;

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

    async fn ready_hand(store: &PgHandStore, id: &str) -> HandBox {
        store
            .insert_creating(id, HandSize::Default, "hand-test")
            .await
            .expect("insert creating");
        store
            .mark_warming(id, &format!("prx_{id}"))
            .await
            .expect("mark warming")
            .expect("creating row");
        store
            .mark_ready(id, "10.0.0.9")
            .await
            .expect("mark ready")
            .expect("warming row")
    }

    async fn leased_hand(store: &PgHandStore, id: &str, thread: &str) -> LeaseClaim {
        ready_hand(store, id).await;
        let claim = claim(thread);
        store
            .claim_ready(HandSize::Default, &claim)
            .await
            .expect("claim")
            .expect("ready row");
        store
            .mark_leased(id, &claim.lease_id, Duration::from_secs(60))
            .await
            .expect("mark leased")
            .expect("binding row");
        claim
    }

    #[tokio::test]
    async fn the_lifecycle_moves_one_state_at_a_time() {
        let Some((store, _exclusive)) = test_store().await else {
            eprintln!("skipping: set HANDS_TEST_DATABASE_URL to a Postgres URL");
            return;
        };
        let claim = claim("test:hands:lifecycle");
        store
            .insert_creating("hnd_life", HandSize::Default, "hand-test")
            .await
            .expect("insert");
        assert!(
            store
                .mark_ready("hnd_life", "10.0.0.1")
                .await
                .unwrap()
                .is_none(),
            "creating cannot skip warming"
        );
        let warming = store
            .mark_warming("hnd_life", "prx_life")
            .await
            .unwrap()
            .expect("creating row");
        assert_eq!(warming.iron_proxy_id.as_deref(), Some("prx_life"));
        assert!(
            store
                .claim_ready(HandSize::Default, &claim)
                .await
                .unwrap()
                .is_none(),
            "a warming hand is not claimable"
        );
        store
            .mark_ready("hnd_life", "10.0.0.1")
            .await
            .unwrap()
            .expect("warming row");
        assert!(
            store
                .mark_ready("hnd_life", "10.0.0.2")
                .await
                .unwrap()
                .is_none(),
            "mark_ready is warming-only"
        );
        assert!(
            store
                .claim_ready(HandSize::Large, &claim)
                .await
                .unwrap()
                .is_none(),
            "claims match the size"
        );
        let binding = store
            .claim_ready(HandSize::Default, &claim)
            .await
            .unwrap()
            .expect("ready row");
        assert_eq!(binding.state, "binding");
        assert_eq!(binding.principal.as_deref(), Some("prn_hand_test"));
        assert!(
            store
                .mark_leased("hnd_life", "hls_wrong", Duration::from_secs(60))
                .await
                .unwrap()
                .is_none()
        );
        let leased = store
            .mark_leased("hnd_life", &claim.lease_id, Duration::from_secs(60))
            .await
            .unwrap()
            .expect("binding row");
        let ttl = leased.lease_expires_at.unwrap() - leased.leased_at.unwrap();
        assert!(ttl >= time::Duration::seconds(59) && ttl <= time::Duration::seconds(61));
        assert!(
            !store.delete_deleting("hnd_life").await.unwrap(),
            "only a deleting row is deleted"
        );
        assert!(
            store
                .retire("hnd_life", "leased", Some("hls_wrong"))
                .await
                .unwrap()
                .is_none()
        );
        let deleting = store
            .retire("hnd_life", "leased", Some(&claim.lease_id))
            .await
            .unwrap()
            .expect("leased row");
        assert_eq!(deleting.state, "deleting");
        assert!(
            store
                .retire("hnd_life", "leased", Some(&claim.lease_id))
                .await
                .unwrap()
                .is_none(),
            "a second retire loses"
        );
        assert!(store.delete_deleting("hnd_life").await.unwrap());
        assert!(store.list_all().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn one_thread_has_at_most_one_binding_or_leased_hand() {
        let Some((store, _exclusive)) = test_store().await else {
            eprintln!("skipping: set HANDS_TEST_DATABASE_URL to a Postgres URL");
            return;
        };
        for id in ["hnd_one", "hnd_two", "hnd_three"] {
            ready_hand(&store, id).await;
        }
        let thread = "test:hands:unique";
        let first = claim(thread);
        let winner = store
            .claim_ready(HandSize::Default, &first)
            .await
            .unwrap()
            .expect("a hand");
        assert!(matches!(
            store.claim_ready(HandSize::Default, &claim(thread)).await,
            Err(HandsError::ThreadBusy)
        ));
        store
            .mark_leased(&winner.id, &first.lease_id, Duration::from_secs(60))
            .await
            .unwrap()
            .expect("binding row");
        assert!(matches!(
            store.claim_ready(HandSize::Default, &claim(thread)).await,
            Err(HandsError::ThreadBusy)
        ));
        assert_eq!(
            store.find_thread_live(thread).await.unwrap().unwrap().id,
            winner.id
        );
        assert!(
            store
                .claim_ready(HandSize::Default, &claim("test:hands:other"))
                .await
                .unwrap()
                .is_some(),
            "another thread is not blocked"
        );
        store
            .retire(&winner.id, "leased", Some(&first.lease_id))
            .await
            .unwrap()
            .expect("leased row");
        store.delete_deleting(&winner.id).await.unwrap();
        assert!(
            store
                .claim_ready(HandSize::Default, &claim(thread))
                .await
                .unwrap()
                .is_some(),
            "a deleted hand frees the thread"
        );
    }

    #[tokio::test]
    async fn only_the_owner_extends_and_only_an_expired_lease_expires() {
        let Some((store, _exclusive)) = test_store().await else {
            eprintln!("skipping: set HANDS_TEST_DATABASE_URL to a Postgres URL");
            return;
        };
        let thread = "test:hands:expiry";
        let claim = leased_hand(&store, "hnd_expiry", thread).await;
        let extend = |lease: &str, thread: &str, principal: &str| {
            let store = store.clone();
            let (lease, thread, principal) =
                (lease.to_owned(), thread.to_owned(), principal.to_owned());
            async move {
                store
                    .extend_lease(&lease, &thread, &principal, Duration::from_secs(600))
                    .await
                    .unwrap()
            }
        };
        assert!(extend("hls_wrong", thread, "prn_hand_test").await.is_none());
        assert!(
            extend(&claim.lease_id, "other", "prn_hand_test")
                .await
                .is_none()
        );
        assert!(extend(&claim.lease_id, thread, "prn_other").await.is_none());
        let extended = extend(&claim.lease_id, thread, "prn_hand_test")
            .await
            .expect("the owner extends");
        assert!(
            extended.lease_expires_at.unwrap()
                > OffsetDateTime::now_utc() + time::Duration::seconds(500)
        );
        assert!(
            store
                .expire_lease("hnd_expiry", &claim.lease_id)
                .await
                .unwrap()
                .is_none(),
            "a live lease does not expire"
        );
        sqlx::query("update hand_boxes set lease_expires_at = now() - interval '1 second'")
            .execute(store.pool())
            .await
            .unwrap();
        assert!(
            extend(&claim.lease_id, thread, "prn_hand_test")
                .await
                .is_none(),
            "an expired lease is never revived"
        );
        assert!(
            store
                .expire_lease("hnd_expiry", "hls_wrong")
                .await
                .unwrap()
                .is_none()
        );
        let expired = store
            .expire_lease("hnd_expiry", &claim.lease_id)
            .await
            .unwrap()
            .expect("expired row");
        assert_eq!(expired.state, "deleting");
        store.delete_deleting("hnd_expiry").await.unwrap();
    }
}
