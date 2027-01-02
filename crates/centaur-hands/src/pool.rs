use std::{collections::BTreeSet, sync::Arc, time::Duration};

use time::OffsetDateTime;
use tokio::time::{Instant, MissedTickBehavior, interval, sleep};
use tracing::{info, warn};

use crate::{
    k8s::{HandInfra, HandObservation},
    model::{HandBox, HandLease, LeaseClaim, LeaseExpiry, LeaseRequest, new_hand_id, new_lease_id},
    store::{HandStore, HandsError, HandsResult},
};

const READY_POLL_INTERVAL: Duration = Duration::from_millis(200);
/// A checkout that keeps losing races to other checkouts gives up after this
/// many rounds rather than spin.
const MAX_ACQUIRE_ATTEMPTS: usize = 4;

/// Pool target, lifetimes, and sweep cadence. Deployments set the pool size, the
/// lease, and the cap ([`HandPoolConfig::new`]); the timings are fixed, and
/// only tests change them.
#[derive(Clone, Debug)]
pub struct HandPoolConfig {
    /// Ready hands the replenisher keeps.
    pub pool_size: usize,
    pub replenish_interval: Duration,
    pub sweep_interval: Duration,
    /// How long a lease lives without use. Every checkout and touch pushes the
    /// expiry to `now + lease_duration`; an unused lease expires and the
    /// sweeper deletes its hand.
    pub lease_duration: Duration,
    pub cold_create_timeout: Duration,
    /// How long a `binding` row may stay unleased before the sweeper retires
    /// it. A binding row is never returned to a caller.
    pub bind_timeout: Duration,
    pub warming_timeout: Duration,
    pub orphan_grace: Duration,
    /// Total creating + warming + ready + binding + leased hands. 0 means no
    /// cap. This is a soft cap: capacity is checked before a cold create, so
    /// concurrent checkouts can briefly overshoot it. Kubernetes remains the
    /// hard boundary.
    pub max_hands: usize,
}

impl HandPoolConfig {
    #[must_use]
    pub fn new(pool_size: usize, lease_duration: Duration, max_hands: usize) -> Self {
        Self {
            pool_size,
            replenish_interval: Duration::from_secs(5),
            sweep_interval: Duration::from_secs(15),
            lease_duration,
            cold_create_timeout: Duration::from_secs(60),
            bind_timeout: Duration::from_secs(60),
            warming_timeout: Duration::from_secs(300),
            orphan_grace: Duration::from_secs(120),
            max_hands,
        }
    }
}

/// Warm-pool replenishment, lease transitions, and orphan cleanup.
pub struct HandPool {
    store: Arc<dyn HandStore>,
    infra: Arc<dyn HandInfra>,
    config: HandPoolConfig,
}

/// What the thread's current `binding` or `leased` row means for a checkout.
enum ThreadHand {
    /// The thread's own live hand.
    Lease(Box<HandLease>),
    /// The thread has no usable hand (any stale one was retired): acquire one.
    Free,
    /// Another checkout is binding the thread's hand: wait for it.
    Wait,
}

impl HandPool {
    #[must_use]
    pub fn new(
        store: Arc<dyn HandStore>,
        infra: Arc<dyn HandInfra>,
        config: HandPoolConfig,
    ) -> Self {
        Self {
            store,
            infra,
            config,
        }
    }

    /// Start the replenisher and the lease/orphan sweeper.
    pub fn spawn_background(self: Arc<Self>) {
        let replenisher = self.clone();
        tokio::spawn(async move {
            let mut tick = interval(replenisher.config.replenish_interval);
            tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                if let Err(error) = replenisher.replenish_once().await {
                    warn!(%error, "hand pool replenishment failed");
                }
            }
        });

        tokio::spawn(async move {
            if let Err(error) = self.retire_legacy_sidecar_hands().await {
                warn!(%error, "startup retirement of legacy sidecar hands failed");
            }
            let mut tick = interval(self.config.sweep_interval);
            tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                if let Err(error) = self.sweep_once().await {
                    warn!(%error, "hand pool sweep failed");
                }
            }
        });
    }

    /// Retire any pre-upgrade sidecar hand rows (`iron_proxy_id IS NOT NULL`)
    /// and delete their pods and Secrets so `claim_ready` never hands out a
    /// pre-upgrade hand stuck on the bootstrap principal.
    pub async fn retire_legacy_sidecar_hands(&self) -> HandsResult<usize> {
        let retired = self.store.retire_legacy_sidecar_hands().await?;
        let count = retired.len();
        for hand in &retired {
            info!(
                hand_id = %hand.id,
                iron_proxy_id = ?hand.iron_proxy_id,
                "retiring legacy sidecar hand"
            );
            self.finish_delete(hand).await;
        }
        Ok(count)
    }

    /// Lease a hand to the thread named by the request. A lease belongs to one
    /// `(thread_key, principal)` for the hand's whole life: a checkout from any
    /// turn of the thread returns the thread's live hand and extends it, while
    /// a hand bound to another principal is retired and replaced. A hand is
    /// never rebound.
    pub async fn lease(&self, request: LeaseRequest<'_>) -> HandsResult<HandLease> {
        for _ in 0..MAX_ACQUIRE_ATTEMPTS {
            if let Some(lease) = self.wait_for_thread(&request).await? {
                return Ok(lease);
            }
            let claim = LeaseClaim {
                lease_id: new_lease_id(),
                thread_key: request.thread_key.to_owned(),
                principal: request.principal.to_owned(),
            };
            match self.store.claim_ready(&claim).await {
                Ok(Some(binding)) => return self.bind_claimed(binding, &claim).await,
                Ok(None) => {}
                // Another checkout won the thread's claim: its hand is ours.
                Err(HandsError::ThreadBusy) => continue,
                Err(error) => return Err(error),
            }
            // The pool is empty: create a hand, and claim from the pool again
            // once it is ready (it, or another that became ready first).
            if !self.has_capacity().await? {
                return Err(HandsError::Capacity);
            }
            let warming = self.create_warming().await?;
            self.wait_until_ready(&warming).await?;
        }
        Err(HandsError::NotReady(
            "gave up acquiring a hand after repeated claim races".to_owned(),
        ))
    }

    /// Extend a live lease that is in use. Only the owning thread and
    /// principal may touch it; an expired or unknown lease is `NotFound`, and
    /// is never revived.
    pub async fn touch(
        &self,
        lease_id: &str,
        thread_key: &str,
        principal: &str,
    ) -> HandsResult<LeaseExpiry> {
        let extended = self
            .store
            .extend_lease(lease_id, thread_key, principal, self.config.lease_duration)
            .await?
            .ok_or(HandsError::NotFound)?;
        let expires_at = extended.lease_expires_at.ok_or(HandsError::NotFound)?;
        Ok(LeaseExpiry {
            expires_at,
            egress_token: None,
        })
    }

    /// Bring the pool back to its target and promote warming hands whose pods
    /// became ready.
    pub async fn replenish_once(&self) -> HandsResult<()> {
        let rows = self.store.list_all().await?;
        self.reconcile_warming(&rows, None).await?;
        let total = rows.iter().filter(|hand| hand.state != "deleting").count();
        let room = match self.config.max_hands {
            0 => usize::MAX,
            cap => cap.saturating_sub(total),
        };
        // Hands still being created count: a slow create is never doubled.
        let pooled = rows
            .iter()
            .filter(|hand| matches!(hand.state.as_str(), "creating" | "warming" | "ready"))
            .count();
        for _ in 0..self.config.pool_size.saturating_sub(pooled).min(room) {
            if let Err(error) = self.create_warming().await {
                warn!(%error, "failed to add a warming hand");
                break;
            }
        }
        Ok(())
    }

    /// Reconcile every durable state, retry deletes, and sweep orphaned
    /// resources. `Unknown` observations are skipped until a later sweep; only
    /// confirmed `Gone` leads to destruction.
    pub async fn sweep_once(&self) -> HandsResult<()> {
        self.retire_legacy_sidecar_hands().await?;
        let now = OffsetDateTime::now_utc();
        let rows = self.store.list_all().await?;
        self.reconcile_warming(&rows, Some(now - self.config.warming_timeout))
            .await?;
        for hand in &rows {
            match hand.state.as_str() {
                "creating" if hand.updated_at < now - self.config.warming_timeout => {
                    warn!(hand_id = %hand.id, "deleting a hand stuck creating");
                    self.retire(hand, "creating").await?;
                }
                "ready" => {
                    if self.infra.observe_hand(&hand.id).await == HandObservation::Gone {
                        warn!(hand_id = %hand.id, "ready hand pod disappeared");
                        self.retire(hand, "ready").await?;
                    }
                }
                "binding" if hand.updated_at < now - self.config.bind_timeout => {
                    warn!(hand_id = %hand.id, "deleting a stale binding hand");
                    self.retire(hand, "binding").await?;
                }
                "leased" => {
                    let lease_id = hand.lease_id.as_deref().unwrap_or_default();
                    // The database's clock decides whether the lease expired.
                    if let Some(row) = self.store.expire_lease(&hand.id, lease_id).await? {
                        info!(hand_id = %hand.id, lease_id, "deleting expired hand lease");
                        self.finish_delete(&row).await;
                    } else if self.infra.observe_hand(&hand.id).await == HandObservation::Gone {
                        warn!(hand_id = %hand.id, lease_id, "leased hand pod disappeared");
                        self.retire(hand, "leased").await?;
                    }
                }
                "deleting" => self.finish_delete(hand).await,
                _ => {}
            }
        }

        let live: BTreeSet<String> = self
            .store
            .list_all()
            .await?
            .into_iter()
            .map(|hand| hand.id)
            .collect();
        if let Err(error) = self
            .infra
            .sweep_orphans(&live, self.config.orphan_grace)
            .await
        {
            warn!(%error, "failed to sweep orphaned hand resources");
        }
        Ok(())
    }

    /// Promote warming hands whose pods became ready and retire those whose
    /// pods are gone. With `stuck_before`, a hand still confirmed `Pending`
    /// since before then is retired too; an `Unknown` observation never is.
    async fn reconcile_warming(
        &self,
        rows: &[HandBox],
        stuck_before: Option<OffsetDateTime>,
    ) -> HandsResult<()> {
        for hand in rows.iter().filter(|hand| hand.state == "warming") {
            match self.infra.observe_hand(&hand.id).await {
                HandObservation::Ready { pod_ip } => {
                    if let Some(ready) = self.store.mark_ready(&hand.id, &pod_ip).await? {
                        info!(hand_id = %ready.id, "hand became ready");
                    }
                }
                HandObservation::Gone => {
                    warn!(hand_id = %hand.id, "warming hand pod disappeared");
                    self.retire(hand, "warming").await?;
                }
                HandObservation::Pending => {
                    if stuck_before.is_some_and(|before| hand.updated_at < before) {
                        warn!(hand_id = %hand.id, "deleting a hand stuck warming");
                        self.retire(hand, "warming").await?;
                    }
                }
                HandObservation::Unknown(error) => {
                    warn!(hand_id = %hand.id, %error, "failed to observe warming hand");
                }
            }
        }
        Ok(())
    }

    async fn reconcile_thread_hand(
        &self,
        hand: HandBox,
        request: &LeaseRequest<'_>,
    ) -> HandsResult<ThreadHand> {
        if hand.iron_proxy_id.is_some() {
            info!(hand_id = %hand.id, "retiring legacy sidecar thread hand");
            self.retire(&hand, &hand.state).await?;
            return Ok(ThreadHand::Free);
        }
        if hand.state == "binding" {
            let stale = hand.updated_at < OffsetDateTime::now_utc() - self.config.bind_timeout;
            if stale {
                warn!(hand_id = %hand.id, "deleting a stale binding hand");
                self.retire(&hand, "binding").await?;
                return Ok(ThreadHand::Free);
            }
            return Ok(ThreadHand::Wait);
        }
        // A hand bound to another principal (the thread's principal changed)
        // is never rebound: retire it and acquire a fresh one.
        if !hand.belongs_to(request.thread_key, request.principal) {
            self.retire(&hand, "leased").await?;
            return Ok(ThreadHand::Free);
        }
        let lease_id = hand.lease_id.as_deref().unwrap_or_default();
        match self.infra.observe_hand(&hand.id).await {
            HandObservation::Ready { .. } => {
                // The thread's own live hand: reuse it, and count the checkout
                // as use. Losing the extension means the lease expired by the
                // database's clock; retire it and acquire a fresh hand.
                match self
                    .store
                    .extend_lease(
                        lease_id,
                        request.thread_key,
                        request.principal,
                        self.config.lease_duration,
                    )
                    .await?
                {
                    Some(extended) => self
                        .render(&extended)
                        .await
                        .map(|lease| ThreadHand::Lease(Box::new(lease))),
                    None => {
                        if let Some(row) = self.store.expire_lease(&hand.id, lease_id).await? {
                            self.finish_delete(&row).await;
                        }
                        Ok(ThreadHand::Free)
                    }
                }
            }
            HandObservation::Pending => Err(HandsError::NotReady(format!(
                "hand {} is not ready yet",
                hand.id
            ))),
            HandObservation::Gone => {
                self.retire(&hand, "leased").await?;
                Ok(ThreadHand::Free)
            }
            HandObservation::Unknown(error) => Err(HandsError::NotReady(format!(
                "cannot observe hand {} right now: {error}",
                hand.id
            ))),
        }
    }

    /// The thread's live hand, waiting (bounded) while another checkout binds
    /// it. `None` means the thread has no usable hand and the caller should
    /// acquire one.
    async fn wait_for_thread(&self, request: &LeaseRequest<'_>) -> HandsResult<Option<HandLease>> {
        let deadline = Instant::now() + self.config.cold_create_timeout;
        loop {
            let Some(hand) = self.store.find_thread_live(request.thread_key).await? else {
                return Ok(None);
            };
            match self.reconcile_thread_hand(hand, request).await? {
                ThreadHand::Lease(lease) => return Ok(Some(*lease)),
                ThreadHand::Free => return Ok(None),
                ThreadHand::Wait => {}
            }
            if Instant::now() >= deadline {
                return Err(HandsError::NotReady(
                    "timed out waiting for this thread's hand".to_owned(),
                ));
            }
            sleep(READY_POLL_INTERVAL).await;
        }
    }

    async fn create_warming(&self) -> HandsResult<HandBox> {
        let id = new_hand_id();
        // The row exists before the Secret or pod. Everything without a row is
        // therefore an orphan.
        let creating = self.store.insert_creating(&id).await?;
        if let Err(error) = self.infra.create_hand(&id).await {
            self.retire(&creating, "creating").await?;
            return Err(error);
        }
        // A sweep that already retired the row owns its resources now.
        self.store.mark_warming(&id).await?.ok_or_else(|| {
            HandsError::Backend("hand row left creating while its pod was starting".to_owned())
        })
    }

    /// Wait (bounded) for a cold-created hand's pod to be ready, and mark it
    /// ready. Whoever marks it first (this or the replenisher) is fine.
    async fn wait_until_ready(&self, hand: &HandBox) -> HandsResult<()> {
        let deadline = Instant::now() + self.config.cold_create_timeout;
        loop {
            match self.infra.observe_hand(&hand.id).await {
                HandObservation::Ready { pod_ip } => {
                    self.store.mark_ready(&hand.id, &pod_ip).await?;
                    return Ok(());
                }
                HandObservation::Gone => {
                    return Err(HandsError::NotReady(format!(
                        "hand {} pod disappeared before it became ready",
                        hand.id
                    )));
                }
                HandObservation::Pending if Instant::now() < deadline => {
                    sleep(READY_POLL_INTERVAL).await;
                }
                HandObservation::Pending => {
                    return Err(HandsError::NotReady(format!(
                        "hand {} did not become ready in time",
                        hand.id
                    )));
                }
                HandObservation::Unknown(error) => {
                    return Err(HandsError::NotReady(format!(
                        "hand {} readiness is unknown right now: {error}",
                        hand.id
                    )));
                }
            }
        }
    }

    async fn bind_claimed(&self, hand: HandBox, claim: &LeaseClaim) -> HandsResult<HandLease> {
        if let Err(error) = self.infra.mark_pod_leased(&hand.id).await {
            self.retire(&hand, "binding").await?;
            return Err(error);
        }
        let Some(leased) = self
            .store
            .mark_leased(&hand.id, &claim.lease_id, self.config.lease_duration)
            .await?
        else {
            return Err(HandsError::NotReady(format!(
                "hand {} stopped being our binding before it was leased",
                hand.id
            )));
        };
        self.render(&leased).await
    }

    async fn render(&self, hand: &HandBox) -> HandsResult<HandLease> {
        let lease_id = hand.lease_id.clone().ok_or(HandsError::NotFound)?;
        let pod_ip = hand
            .pod_ip
            .as_deref()
            .ok_or_else(|| HandsError::NotReady(format!("hand {} has no pod IP", hand.id)))?;
        let expires_at = hand.lease_expires_at.ok_or(HandsError::NotFound)?;
        let principal = hand.principal.as_deref().ok_or(HandsError::NotFound)?;
        let token = self.infra.read_token(&hand.id).await?;
        let host = if pod_ip.contains(':') {
            format!("[{pod_ip}]")
        } else {
            pod_ip.to_owned()
        };
        Ok(HandLease {
            lease_id,
            hand_id: hand.id.clone(),
            principal: principal.to_owned(),
            url: format!("http://{host}:7070"),
            token,
            egress_token: None,
            expires_at,
        })
    }

    /// A soft cap: check-then-act, not a reservation. Concurrent checkouts can
    /// overshoot `max_hands` by the number of in-flight creates; the sweeper
    /// and the next replenish settle back under it.
    async fn has_capacity(&self) -> HandsResult<bool> {
        if self.config.max_hands == 0 {
            return Ok(true);
        }
        let rows = self.store.list_all().await?;
        let total = rows.iter().filter(|hand| hand.state != "deleting").count();
        Ok(total < self.config.max_hands)
    }

    /// `expected_state -> deleting` for this hand (and its lease, if it has
    /// one), then delete its resources if this call won the transition.
    async fn retire(&self, hand: &HandBox, expected_state: &str) -> HandsResult<()> {
        if let Some(row) = self
            .store
            .retire(&hand.id, expected_state, hand.lease_id.as_deref())
            .await?
        {
            self.finish_delete(&row).await;
        }
        Ok(())
    }

    /// Delete a `deleting` row's resources and then the row. A failed resource
    /// deletion keeps the row so the sweeper retries it.
    async fn finish_delete(&self, hand: &HandBox) {
        if let Err(error) = self.infra.delete_hand(&hand.id).await {
            warn!(hand_id = %hand.id, %error, "failed to delete hand resources; will retry");
            return;
        }
        if let Err(error) = self.store.delete_deleting(&hand.id).await {
            warn!(hand_id = %hand.id, %error, "failed to delete hand row; will retry");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, BTreeSet},
        sync::{Arc, Mutex},
    };

    use async_trait::async_trait;

    use super::*;

    /// A store with the same conditional semantics as `PgHandStore`: every
    /// transition checks the expected state (and lease), and at most one
    /// binding or leased row exists per thread.
    #[derive(Default)]
    struct FakeStore {
        hands: Mutex<Vec<HandBox>>,
        /// A winner delivered instead of claiming a ready row, to simulate
        /// losing the per-thread unique race.
        race_winner: Mutex<Option<HandBox>>,
    }

    impl FakeStore {
        fn with_ready(count: usize) -> Self {
            let mut hands = Vec::new();
            for index in 0..count {
                hands.push(hand(
                    &format!("hnd_ready{index}"),
                    "ready",
                    Some(&format!("10.0.0.{}", index + 2)),
                ));
            }
            Self {
                hands: Mutex::new(hands),
                ..Self::default()
            }
        }

        fn insert_raw(&self, hand: HandBox) {
            self.hands().push(hand);
        }

        fn hands(&self) -> std::sync::MutexGuard<'_, Vec<HandBox>> {
            self.hands.lock().expect("fake store lock")
        }

        fn count(&self, states: &[&str]) -> usize {
            self.hands()
                .iter()
                .filter(|hand| states.contains(&hand.state.as_str()))
                .count()
        }

        /// Apply `change` to the row with `id` in `state` (and `lease_id`),
        /// returning the updated row; `None` when no row matches.
        fn transition(
            &self,
            id: &str,
            state: &str,
            lease_id: Option<&str>,
            change: impl FnOnce(&mut HandBox),
        ) -> Option<HandBox> {
            let mut hands = self.hands();
            let hand = hands.iter_mut().find(|hand| {
                hand.id == id
                    && hand.state == state
                    && lease_id.is_none_or(|lease_id| hand.lease_id.as_deref() == Some(lease_id))
            })?;
            change(hand);
            hand.updated_at = OffsetDateTime::now_utc();
            Some(hand.clone())
        }
    }

    fn hand(id: &str, state: &str, pod_ip: Option<&str>) -> HandBox {
        let now = OffsetDateTime::now_utc();
        HandBox {
            id: id.to_owned(),
            state: state.to_owned(),
            pod_ip: pod_ip.map(ToOwned::to_owned),
            iron_proxy_id: None,
            lease_id: matches!(state, "binding" | "leased").then(|| format!("hls_{id}")),
            thread_key: matches!(state, "binding" | "leased").then(|| "thread:old".to_owned()),
            principal: matches!(state, "binding" | "leased").then(|| "prn_old".to_owned()),
            lease_expires_at: (state == "leased").then_some(now + time::Duration::seconds(60)),
            created_at: now,
            updated_at: now,
        }
    }

    #[async_trait]
    impl HandStore for FakeStore {
        async fn list_all(&self) -> HandsResult<Vec<HandBox>> {
            Ok(self.hands().clone())
        }

        async fn find_thread_live(&self, thread_key: &str) -> HandsResult<Option<HandBox>> {
            Ok(self
                .hands()
                .iter()
                .find(|hand| {
                    hand.thread_key.as_deref() == Some(thread_key)
                        && (hand.state == "binding" || hand.state == "leased")
                })
                .cloned())
        }

        async fn insert_creating(&self, id: &str) -> HandsResult<HandBox> {
            let hand = hand(id, "creating", None);
            self.hands().push(hand.clone());
            Ok(hand)
        }

        async fn mark_warming(&self, id: &str) -> HandsResult<Option<HandBox>> {
            Ok(self.transition(id, "creating", None, |hand| {
                hand.state = "warming".to_owned();
            }))
        }

        async fn mark_ready(&self, id: &str, pod_ip: &str) -> HandsResult<Option<HandBox>> {
            Ok(self.transition(id, "warming", None, |hand| {
                hand.state = "ready".to_owned();
                hand.pod_ip = Some(pod_ip.to_owned());
            }))
        }

        async fn claim_ready(&self, claim: &LeaseClaim) -> HandsResult<Option<HandBox>> {
            if let Some(winner) = self.race_winner.lock().expect("race lock").take() {
                let mut hands = self.hands();
                if !hands.iter().any(|hand| hand.id == winner.id) {
                    hands.push(winner);
                }
                return Err(HandsError::ThreadBusy);
            }
            let mut hands = self.hands();
            if hands.iter().any(|hand| {
                hand.thread_key.as_deref() == Some(claim.thread_key.as_str())
                    && (hand.state == "binding" || hand.state == "leased")
            }) {
                return Err(HandsError::ThreadBusy);
            }
            let Some(hand) = hands
                .iter_mut()
                .find(|hand| hand.state == "ready" && hand.iron_proxy_id.is_none())
            else {
                return Ok(None);
            };
            hand.state = "binding".to_owned();
            hand.lease_id = Some(claim.lease_id.clone());
            hand.thread_key = Some(claim.thread_key.clone());
            hand.principal = Some(claim.principal.clone());
            hand.updated_at = OffsetDateTime::now_utc();
            Ok(Some(hand.clone()))
        }

        async fn mark_leased(
            &self,
            id: &str,
            lease_id: &str,
            lease_duration: std::time::Duration,
        ) -> HandsResult<Option<HandBox>> {
            Ok(self.transition(id, "binding", Some(lease_id), |hand| {
                let now = OffsetDateTime::now_utc();
                hand.state = "leased".to_owned();
                hand.lease_expires_at = Some(now + lease_duration);
            }))
        }

        async fn extend_lease(
            &self,
            lease_id: &str,
            thread_key: &str,
            principal: &str,
            lease_duration: std::time::Duration,
        ) -> HandsResult<Option<HandBox>> {
            let now = OffsetDateTime::now_utc();
            let mut hands = self.hands();
            let Some(hand) = hands.iter_mut().find(|hand| {
                hand.state == "leased"
                    && hand.lease_id.as_deref() == Some(lease_id)
                    && hand.belongs_to(thread_key, principal)
                    && hand
                        .lease_expires_at
                        .is_some_and(|expires_at| expires_at > now)
            }) else {
                return Ok(None);
            };
            hand.lease_expires_at = Some(now + lease_duration);
            Ok(Some(hand.clone()))
        }

        async fn expire_lease(&self, id: &str, lease_id: &str) -> HandsResult<Option<HandBox>> {
            let now = OffsetDateTime::now_utc();
            let expired = self.hands().iter().any(|hand| {
                hand.id == id
                    && hand
                        .lease_expires_at
                        .is_some_and(|expires_at| expires_at <= now)
            });
            if !expired {
                return Ok(None);
            }
            Ok(self.transition(id, "leased", Some(lease_id), |hand| {
                hand.state = "deleting".to_owned();
            }))
        }

        async fn retire(
            &self,
            id: &str,
            expected_state: &str,
            lease_id: Option<&str>,
        ) -> HandsResult<Option<HandBox>> {
            Ok(self.transition(id, expected_state, lease_id, |hand| {
                hand.state = "deleting".to_owned();
            }))
        }

        async fn retire_legacy_sidecar_hands(&self) -> HandsResult<Vec<HandBox>> {
            let now = OffsetDateTime::now_utc();
            let mut hands = self.hands();
            let mut retired = Vec::new();
            for hand in hands.iter_mut() {
                if hand.iron_proxy_id.is_some() && hand.state != "deleting" {
                    hand.state = "deleting".to_owned();
                    hand.updated_at = now;
                    retired.push(hand.clone());
                }
            }
            Ok(retired)
        }

        async fn delete_deleting(&self, id: &str) -> HandsResult<bool> {
            let mut hands = self.hands();
            let before = hands.len();
            hands.retain(|hand| !(hand.id == id && hand.state == "deleting"));
            Ok(hands.len() < before)
        }
    }

    #[derive(Default)]
    struct FakeInfra {
        state: Mutex<FakeInfraState>,
    }

    #[derive(Default)]
    struct FakeInfraState {
        created: Vec<String>,
        delete_attempts: Vec<String>,
        deleted: Vec<String>,
        delete_failures: BTreeMap<String, usize>,
        leased_pods: Vec<String>,
        fail_bind: BTreeSet<String>,
        observation: BTreeMap<String, HandObservation>,
        missing_tokens: BTreeSet<String>,
    }

    impl FakeInfra {
        fn state(&self) -> std::sync::MutexGuard<'_, FakeInfraState> {
            self.state.lock().expect("fake infra lock")
        }

        fn observe(&self, id: &str, observation: HandObservation) {
            self.state().observation.insert(id.to_owned(), observation);
        }

        fn fail_bind(&self, id: &str) {
            self.state().fail_bind.insert(id.to_owned());
        }

        fn fail_delete(&self, id: &str, times: usize) {
            self.state().delete_failures.insert(id.to_owned(), times);
        }

        fn lose_token(&self, id: &str) {
            self.state().missing_tokens.insert(id.to_owned());
        }
    }

    #[async_trait]
    impl HandInfra for FakeInfra {
        async fn create_hand(&self, id: &str) -> HandsResult<()> {
            self.state().created.push(id.to_owned());
            Ok(())
        }

        async fn observe_hand(&self, id: &str) -> HandObservation {
            self.state()
                .observation
                .get(id)
                .cloned()
                .unwrap_or(HandObservation::Ready {
                    pod_ip: "10.0.0.50".to_owned(),
                })
        }

        async fn mark_pod_leased(&self, id: &str) -> HandsResult<()> {
            if self.state().fail_bind.contains(id) {
                return Err(HandsError::Backend(
                    "pod annotation patch failed".to_owned(),
                ));
            }
            self.state().leased_pods.push(id.to_owned());
            Ok(())
        }

        async fn read_token(&self, id: &str) -> HandsResult<String> {
            if self.state().missing_tokens.contains(id) {
                return Err(HandsError::Backend(format!("hand {id} Secret is gone")));
            }
            Ok(format!("hand-token-{id}"))
        }

        async fn delete_hand(&self, id: &str) -> HandsResult<()> {
            let mut state = self.state();
            state.delete_attempts.push(id.to_owned());
            if let Some(remaining) = state.delete_failures.get_mut(id)
                && *remaining > 0
            {
                *remaining -= 1;
                return Err(HandsError::Backend("delete is still failing".to_owned()));
            }
            state.deleted.push(id.to_owned());
            Ok(())
        }

        async fn sweep_orphans(
            &self,
            _live: &BTreeSet<String>,
            _grace: Duration,
        ) -> HandsResult<()> {
            Ok(())
        }
    }

    struct TestPool {
        pool: Arc<HandPool>,
        store: Arc<FakeStore>,
        infra: Arc<FakeInfra>,
    }

    impl std::ops::Deref for TestPool {
        type Target = HandPool;

        fn deref(&self) -> &Self::Target {
            &self.pool
        }
    }

    impl TestPool {
        fn store_hands(&self) -> std::sync::MutexGuard<'_, Vec<HandBox>> {
            self.store.hands()
        }
        fn infra_created(&self) -> Vec<String> {
            self.infra.state().created.clone()
        }
        fn infra_deleted(&self) -> Vec<String> {
            self.infra.state().deleted.clone()
        }
        fn infra_leased_pods(&self) -> Vec<String> {
            self.infra.state().leased_pods.clone()
        }
    }

    fn pool(store: FakeStore, infra: FakeInfra, max_hands: usize) -> TestPool {
        let store = Arc::new(store);
        let infra = Arc::new(infra);
        TestPool {
            pool: Arc::new(HandPool::new(
                store.clone(),
                infra.clone(),
                HandPoolConfig {
                    pool_size: 2,
                    replenish_interval: Duration::from_secs(60),
                    sweep_interval: Duration::from_secs(60),
                    lease_duration: Duration::from_secs(300),
                    cold_create_timeout: Duration::from_secs(2),
                    bind_timeout: Duration::from_secs(2),
                    warming_timeout: Duration::from_secs(300),
                    orphan_grace: Duration::from_secs(60),
                    max_hands,
                },
            )),
            store,
            infra,
        }
    }

    fn request<'a>(thread: &'a str, principal: &'a str) -> LeaseRequest<'a> {
        LeaseRequest {
            thread_key: thread,
            principal,
        }
    }

    #[tokio::test]
    async fn the_threads_hand_is_reused_across_turns_and_extended() {
        let store = FakeStore::with_ready(2);
        let infra = FakeInfra::default();
        let pool = pool(store, infra, 10);
        let first = pool
            .lease(request("thread:a", "prn_channel"))
            .await
            .expect("first lease");
        {
            // Age the lease so the next checkout's extension is visible.
            let mut hands = pool.store_hands();
            let hand = hands
                .iter_mut()
                .find(|hand| hand.id == first.hand_id)
                .expect("leased row");
            hand.lease_expires_at = Some(OffsetDateTime::now_utc() + time::Duration::seconds(5));
        }
        let again = pool
            .lease(request("thread:a", "prn_channel"))
            .await
            .expect("a later turn's checkout");
        assert_eq!(again.lease_id, first.lease_id);
        assert_eq!(again.hand_id, first.hand_id);
        assert_eq!(again.principal, "prn_channel");
        assert!(
            again.expires_at > OffsetDateTime::now_utc() + time::Duration::seconds(60),
            "a checkout counts as use and extends the lease"
        );
        assert_eq!(
            pool.infra_leased_pods(),
            vec![first.hand_id.clone()],
            "a hand pod is marked leased once"
        );
        assert!(pool.infra_deleted().is_empty());
    }

    #[tokio::test]
    async fn a_different_principal_retires_the_old_hand_and_returns_a_new_one() {
        let store = FakeStore::with_ready(2);
        let infra = FakeInfra::default();
        let pool = pool(store, infra, 10);
        let first = pool
            .lease(request("thread:a", "prn_channel"))
            .await
            .expect("first lease");
        let second = pool
            .lease(request("thread:a", "prn_other"))
            .await
            .expect("second lease");
        assert_ne!(second.hand_id, first.hand_id);
        assert_ne!(second.lease_id, first.lease_id);
        assert_eq!(second.principal, "prn_other");
        assert!(
            pool.infra_deleted()
                .iter()
                .any(|deleted| deleted == &first.hand_id)
        );
        assert_eq!(pool.store_hands().len(), 1);
        assert_eq!(pool.infra_leased_pods().len(), 2, "never a rebind");
    }

    #[tokio::test]
    async fn bind_failure_transitions_the_hand_to_deleting() {
        let store = FakeStore::with_ready(1);
        let infra = FakeInfra::default();
        infra.fail_bind("hnd_ready0");
        let pool = pool(store, infra, 10);
        assert!(
            pool.lease(request("thread:a", "prn_channel"))
                .await
                .is_err()
        );
        assert!(pool.infra_deleted().iter().any(|id| id == "hnd_ready0"));
        assert!(pool.store_hands().is_empty());
    }

    #[tokio::test]
    async fn unique_race_loser_waits_for_the_winner_and_leaves_its_pod_alone() {
        let store = FakeStore::with_ready(1);
        let mut winner = hand("hnd_winner", "leased", Some("10.0.0.20"));
        winner.thread_key = Some("thread:a".to_owned());
        winner.principal = Some("prn_channel".to_owned());
        winner.lease_id = Some("hls_winner".to_owned());
        *store.race_winner.lock().expect("race lock") = Some(winner);
        let infra = FakeInfra::default();
        let pool = pool(store, infra, 10);
        let lease = pool
            .lease(request("thread:a", "prn_channel"))
            .await
            .expect("winner's lease");
        assert_eq!(lease.hand_id, "hnd_winner");
        assert!(pool.infra_deleted().is_empty());
        assert!(
            pool.store_hands()
                .iter()
                .any(|hand| hand.id == "hnd_winner" && hand.state == "leased")
        );
    }

    #[tokio::test]
    async fn lease_at_capacity_is_rejected_without_creating() {
        let store = FakeStore::default();
        let infra = FakeInfra::default();
        let pool = pool(store, infra, 1);
        let first = pool
            .lease(request("thread:a", "prn_a"))
            .await
            .expect("first fits");
        assert!(!first.hand_id.is_empty());
        assert!(matches!(
            pool.lease(request("thread:b", "prn_b")).await,
            Err(HandsError::Capacity)
        ));
    }

    #[tokio::test]
    async fn lease_replaces_a_live_lease_whose_hand_vanished() {
        let store = FakeStore::with_ready(2);
        let infra = FakeInfra::default();
        let pool = pool(store, infra, 10);
        let first = pool
            .lease(request("thread:a", "prn_channel"))
            .await
            .expect("first lease");
        pool.infra.observe(&first.hand_id, HandObservation::Gone);
        let replacement = pool
            .lease(request("thread:a", "prn_channel"))
            .await
            .expect("replacement lease");
        assert_ne!(replacement.hand_id, first.hand_id);
        assert!(
            pool.infra_deleted()
                .iter()
                .any(|deleted| deleted == &first.hand_id)
        );
        assert_eq!(
            pool.store_hands()
                .iter()
                .filter(|hand| hand.state != "deleting")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn lease_does_not_destroy_a_live_lease_whose_secret_cannot_be_read() {
        let store = FakeStore::with_ready(1);
        let infra = FakeInfra::default();
        let pool = pool(store, infra, 10);
        let first = pool
            .lease(request("thread:a", "prn_channel"))
            .await
            .expect("first lease");
        pool.infra.lose_token(&first.hand_id);
        assert!(
            pool.lease(request("thread:a", "prn_channel"))
                .await
                .is_err()
        );
        assert!(pool.infra_deleted().is_empty());
        assert_eq!(
            pool.store_hands()
                .iter()
                .filter(|hand| hand.state != "deleting")
                .count(),
            1
        );
    }

    /// One sweep reconciles every state from durable rows. Only a confirmed
    /// `Gone`, an expired lease, or a stale state retires a hand; an
    /// `Unknown` observation never does, and a failed delete is retried.
    #[tokio::test]
    async fn one_sweep_reconciles_every_state() {
        let store = FakeStore::default();
        let old = OffsetDateTime::now_utc() - time::Duration::seconds(600);
        let row = |id: &str, state: &str| {
            let mut row = hand(id, state, Some("10.0.0.8"));
            row.updated_at = old;
            row
        };
        let mut expired = row("hnd_expired", "leased");
        expired.lease_expires_at = Some(OffsetDateTime::now_utc() - time::Duration::seconds(1));
        for hand in [
            row("hnd_binding", "binding"),
            row("hnd_gone", "ready"),
            expired,
            row("hnd_pending", "warming"),
            row("hnd_unknown", "warming"),
            row("hnd_live_unknown", "leased"),
            row("hnd_deleting", "deleting"),
        ] {
            store.insert_raw(hand);
        }
        let infra = FakeInfra::default();
        infra.observe("hnd_gone", HandObservation::Gone);
        infra.observe("hnd_pending", HandObservation::Pending);
        for id in ["hnd_unknown", "hnd_live_unknown"] {
            infra.observe(id, HandObservation::Unknown("API timeout".to_owned()));
        }
        infra.fail_delete("hnd_deleting", 1);
        let pool = pool(store, infra, 10);
        let remaining = |pool: &TestPool| {
            let mut ids: Vec<_> = pool
                .store_hands()
                .iter()
                .map(|hand| hand.id.clone())
                .collect();
            ids.sort();
            ids
        };

        pool.sweep_once().await.expect("first sweep");
        assert_eq!(
            remaining(&pool),
            ["hnd_deleting", "hnd_live_unknown", "hnd_unknown"]
        );
        pool.sweep_once().await.expect("second sweep");
        assert_eq!(remaining(&pool), ["hnd_live_unknown", "hnd_unknown"]);
        for id in [
            "hnd_binding",
            "hnd_gone",
            "hnd_expired",
            "hnd_pending",
            "hnd_deleting",
        ] {
            assert!(
                pool.infra_deleted().iter().any(|deleted| deleted == id),
                "{id}"
            );
        }
    }

    /// A checkout or a cold create that cannot observe its hand gives up with
    /// `NotReady` and destroys nothing.
    #[tokio::test]
    async fn an_unknown_observation_never_destroys_on_request() {
        let pool = pool(FakeStore::with_ready(1), FakeInfra::default(), 10);
        let lease = pool
            .lease(request("thread:a", "prn_channel"))
            .await
            .expect("lease");
        let unknown = || HandObservation::Unknown("API timeout".to_owned());
        pool.infra.observe(&lease.hand_id, unknown());
        assert!(matches!(
            pool.lease(request("thread:a", "prn_channel")).await,
            Err(HandsError::NotReady(_))
        ));
        let warming = pool.pool.create_warming().await.expect("create warming");
        pool.infra.observe(&warming.id, unknown());
        assert!(matches!(
            pool.pool.wait_until_ready(&warming).await,
            Err(HandsError::NotReady(_))
        ));
        assert!(pool.infra_deleted().is_empty());
        assert_eq!(pool.store_hands().len(), 2);
    }

    /// The replenisher fills the pool to its target, counting hands still
    /// being created, so a slow create never makes the pool overshoot.
    #[tokio::test]
    async fn the_replenisher_fills_the_pool_counting_hands_being_created() {
        let store = FakeStore::default();
        store.insert_raw(hand("hnd_slow", "creating", None));
        let pool = pool(store, FakeInfra::default(), 10);
        pool.replenish_once().await.expect("replenish");
        assert_eq!(pool.infra_created().len(), 1, "one more, not two");
        let pooled = ["creating", "warming", "ready"];
        assert_eq!(pool.store.count(&pooled), 2);
    }

    #[tokio::test]
    async fn legacy_sidecar_hands_are_never_claimed_and_retired_on_startup() {
        let store = FakeStore::default();
        let mut legacy_ready = hand("hnd_legacy_ready", "ready", Some("10.0.0.10"));
        legacy_ready.iron_proxy_id = Some("prx_legacy_1".to_owned());
        let mut legacy_leased = hand("hnd_legacy_leased", "leased", Some("10.0.0.11"));
        legacy_leased.iron_proxy_id = Some("prx_legacy_2".to_owned());
        let modern_ready = hand("hnd_modern", "ready", Some("10.0.0.12"));

        store.insert_raw(legacy_ready);
        store.insert_raw(legacy_leased);
        store.insert_raw(modern_ready);

        let pool = pool(store, FakeInfra::default(), 10);

        // Even before startup cleanup runs, claim_ready skips legacy sidecar rows.
        let leased = pool
            .lease(request("thread:new", "prn_channel"))
            .await
            .expect("lease modern hand");
        assert_eq!(leased.hand_id, "hnd_modern");

        // Startup cleanup retires all legacy rows and deletes their pods/Secrets.
        let retired = pool
            .retire_legacy_sidecar_hands()
            .await
            .expect("retire legacy");
        assert_eq!(retired, 2);

        let mut deleted = pool.infra_deleted();
        deleted.sort();
        assert_eq!(deleted, vec!["hnd_legacy_leased", "hnd_legacy_ready"]);

        let remaining: Vec<String> = pool
            .store_hands()
            .iter()
            .map(|row| row.id.clone())
            .collect();
        assert_eq!(remaining, vec!["hnd_modern"]);
    }
}
