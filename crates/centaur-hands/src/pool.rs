use std::{collections::BTreeMap, sync::Arc, time::Duration};

use time::OffsetDateTime;
use tokio::time::{Instant, MissedTickBehavior, interval, sleep};
use tracing::{info, warn};

use crate::{
    k8s::{HandInfra, HandObservation},
    model::{
        HandBox, HandLease, HandSize, LeaseClaim, LeaseExpiry, LeaseRequest, new_hand_id,
        new_lease_id,
    },
    store::{HandStore, HandsError, HandsResult},
};

const READY_POLL_INTERVAL: Duration = Duration::from_millis(200);
/// A cold-create claim loop that keeps losing races is bounded so a request
/// cannot spin forever.
const MAX_ACQUIRE_ATTEMPTS: usize = 4;

/// Pool targets, lifetimes, and sweep cadence.
#[derive(Clone, Debug)]
pub struct HandPoolConfig {
    pub pool_sizes: BTreeMap<HandSize, usize>,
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

/// Warm-pool replenishment, lease transitions, and orphan cleanup.
pub struct HandPool {
    store: Arc<dyn HandStore>,
    infra: Arc<dyn HandInfra>,
    config: HandPoolConfig,
}

enum ThreadHand {
    Lease(Box<HandLease>),
    Retired,
    Absent,
    Wait,
}

enum WaitOutcome {
    Lease(Box<HandLease>),
    Retired,
    Absent,
    TimedOut,
}

/// The result of waiting for a cold hand to become ready. A row that left
/// `warming` without this waiter winning the readiness transition is not an
/// error: another actor may have marked it ready and claimed it first.
enum Readiness {
    Ready(Box<HandBox>),
    NoLongerClaimable,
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

    /// Start the per-size replenisher and the lease/orphan sweeper.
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

    /// Lease a hand to the thread named by the request. A lease belongs to one
    /// `(thread_key, principal)` for the hand's whole life: a checkout from any
    /// turn of the thread returns the thread's live hand and extends it, while
    /// a hand bound to another principal is retired and replaced. A hand is
    /// never rebound.
    pub async fn lease(&self, request: LeaseRequest<'_>) -> HandsResult<HandLease> {
        let size = request.size.unwrap_or(HandSize::Default);
        for _ in 0..MAX_ACQUIRE_ATTEMPTS {
            if let Some(hand) = self.store.find_thread_live(request.thread_key).await? {
                match self.reconcile_thread_hand(hand, &request).await? {
                    ThreadHand::Lease(lease) => return Ok(*lease),
                    ThreadHand::Retired | ThreadHand::Absent => {}
                    ThreadHand::Wait => match self.wait_for_thread(&request).await? {
                        WaitOutcome::Lease(lease) => return Ok(*lease),
                        WaitOutcome::Retired | WaitOutcome::Absent => {}
                        WaitOutcome::TimedOut => {
                            return Err(HandsError::NotReady(
                                "timed out waiting for this thread's hand".to_owned(),
                            ));
                        }
                    },
                }
            }

            let claim = LeaseClaim {
                lease_id: new_lease_id(),
                thread_key: request.thread_key.to_owned(),
                principal: request.principal.to_owned(),
            };
            match self.store.claim_ready(size, &claim).await {
                Ok(Some(binding)) => return self.bind_claimed(binding, &claim).await,
                Ok(None) => {}
                Err(HandsError::ThreadBusy) => match self.wait_for_thread(&request).await? {
                    WaitOutcome::Lease(lease) => return Ok(*lease),
                    WaitOutcome::Retired | WaitOutcome::Absent => continue,
                    WaitOutcome::TimedOut => {
                        return Err(HandsError::NotReady(
                            "timed out waiting for this thread's hand".to_owned(),
                        ));
                    }
                },
                Err(error) => return Err(error),
            }

            if !self.has_capacity().await? {
                return Err(HandsError::Capacity);
            }
            let warming = self.create_warming(size).await?;
            // A wait failure is not proof the pod is gone. Leave the row for
            // the sweeper: only a confirmed Gone observation may destroy it.
            let ready = match self.wait_until_ready(&warming).await? {
                Readiness::Ready(ready) => *ready,
                Readiness::NoLongerClaimable => continue,
            };
            match self.store.claim_specific(&ready.id, &claim).await {
                Ok(Some(binding)) => return self.bind_claimed(binding, &claim).await,
                // Another checkout claimed this hand first. Never destroy it;
                // fall back to the pool (and possibly one more cold create).
                Ok(None) => continue,
                Err(HandsError::ThreadBusy) => match self.wait_for_thread(&request).await? {
                    WaitOutcome::Lease(lease) => return Ok(*lease),
                    WaitOutcome::Retired | WaitOutcome::Absent => continue,
                    WaitOutcome::TimedOut => {
                        return Err(HandsError::NotReady(
                            "timed out waiting for this thread's hand".to_owned(),
                        ));
                    }
                },
                Err(error) => return Err(error),
            }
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
        let Some(hand) = self.store.find_by_lease(lease_id).await? else {
            return Err(HandsError::NotFound);
        };
        if !hand.belongs_to(thread_key, principal) {
            return Err(HandsError::NotFound);
        }
        let extended = self
            .store
            .extend_lease(&hand.id, lease_id, self.config.lease_duration)
            .await?
            .ok_or(HandsError::NotFound)?;
        let expires_at = extended.lease_expires_at.ok_or(HandsError::NotFound)?;
        Ok(LeaseExpiry { expires_at })
    }

    /// Release a lease. Only the owning thread and principal may release it.
    /// The row is durably `deleting` when this returns; the remaining resource
    /// deletion may continue in the background and is retried by the sweeper.
    pub async fn release(
        &self,
        lease_id: &str,
        thread_key: &str,
        principal: &str,
    ) -> HandsResult<()> {
        let Some(hand) = self.store.find_by_lease(lease_id).await? else {
            return Err(HandsError::NotFound);
        };
        if !hand.belongs_to(thread_key, principal) {
            return Err(HandsError::NotFound);
        }
        if hand.is_deleting() {
            return Ok(());
        }
        let Some(claim_id) = hand.lease_id.as_deref() else {
            return Err(HandsError::NotFound);
        };
        let retired = if hand.is_leased() {
            self.store.retire_leased(&hand.id, claim_id).await?
        } else if hand.is_binding() {
            self.store.retire_binding(&hand.id, claim_id).await?
        } else {
            return Err(HandsError::NotFound);
        };
        if let Some(row) = retired {
            // The row is durably `deleting`, so the API can answer 202 now.
            // Resource deletion continues in the background; the sweeper
            // retries the row until every resource is gone.
            self.spawn_delete(row);
            return Ok(());
        }
        match self.store.find_by_lease(lease_id).await? {
            None => Ok(()),
            Some(row) if row.is_deleting() => Ok(()),
            Some(_) => Err(HandsError::NotFound),
        }
    }

    /// Bring each size pool back to its target and reconcile warming hands
    /// whose pods became ready or vanished.
    pub async fn replenish_once(&self) -> HandsResult<()> {
        for hand in self.store.list_warming().await? {
            match self.infra.observe_hand(&hand.id, &hand.pod_name).await {
                HandObservation::Ready { pod_ip } => {
                    if let Some(ready) = self.store.mark_ready(&hand.id, &pod_ip).await? {
                        info!(hand_id = %ready.id, size = %ready.size, "hand became ready");
                    }
                }
                HandObservation::Gone => {
                    warn!(hand_id = %hand.id, "warming hand pod disappeared");
                    self.retire_unleased(&hand, "warming").await;
                }
                HandObservation::Pending => {}
                HandObservation::Unknown(error) => {
                    warn!(hand_id = %hand.id, %error, "failed to observe warming hand");
                }
            }
        }

        for size in HandSize::ALL {
            let target = self.config.pool_sizes.get(&size).copied().unwrap_or(0);
            if target == 0 {
                continue;
            }
            let active = self.store.count_pool(size).await?;
            let mut needed = target.saturating_sub(active);
            if self.config.max_hands != 0 {
                let total = self.store.total_hands().await?;
                needed = needed.min(self.config.max_hands.saturating_sub(total));
            }
            for _ in 0..needed {
                if let Err(error) = self.create_warming(size).await {
                    warn!(%size, %error, "failed to add a warming hand");
                    break;
                }
            }
        }
        Ok(())
    }

    /// Reconcile every durable state, retry deletes, and sweep orphaned
    /// resources. `Unknown` observations are skipped until a later sweep; only
    /// confirmed `Gone` leads to destruction.
    pub async fn sweep_once(&self) -> HandsResult<()> {
        let now = OffsetDateTime::now_utc();

        for hand in self
            .store
            .list_stuck_creating(now - self.config.warming_timeout)
            .await?
        {
            warn!(hand_id = %hand.id, "deleting a hand stuck creating");
            self.retire_unleased(&hand, "creating").await;
        }

        let warming_before = now - self.config.warming_timeout;
        for hand in self.store.list_warming().await? {
            match self.infra.observe_hand(&hand.id, &hand.pod_name).await {
                HandObservation::Ready { pod_ip } => {
                    if let Some(ready) = self.store.mark_ready(&hand.id, &pod_ip).await? {
                        info!(hand_id = %ready.id, size = %ready.size, "hand became ready");
                    }
                }
                HandObservation::Gone => {
                    warn!(hand_id = %hand.id, "warming hand pod disappeared");
                    self.retire_unleased(&hand, "warming").await;
                }
                HandObservation::Pending => {
                    // Only a confirmed Pending observation may age out. An
                    // unknown observation must wait for a later sweep even if
                    // the row is already past its warming deadline.
                    if hand.updated_at < warming_before {
                        warn!(hand_id = %hand.id, "deleting a hand stuck warming");
                        self.retire_unleased(&hand, "warming").await;
                    }
                }
                HandObservation::Unknown(error) => {
                    warn!(hand_id = %hand.id, %error, "failed to observe warming hand");
                }
            }
        }

        for hand in self.store.list_ready().await? {
            if matches!(
                self.infra.observe_hand(&hand.id, &hand.pod_name).await,
                HandObservation::Gone
            ) {
                warn!(hand_id = %hand.id, "ready hand pod disappeared");
                self.retire_unleased(&hand, "ready").await;
            }
        }

        let bind_before = now - self.config.bind_timeout;
        for hand in self.store.list_binding().await? {
            let stale = hand
                .binding_at
                .is_none_or(|binding_at| binding_at < bind_before);
            if !stale {
                continue;
            }
            let Some(lease_id) = hand.lease_id.as_deref() else {
                continue;
            };
            warn!(hand_id = %hand.id, "deleting a stale binding hand");
            if let Some(row) = self.store.retire_binding(&hand.id, lease_id).await? {
                self.finish_delete(&row).await;
            }
        }

        for hand in self.store.list_leased().await? {
            let Some(lease_id) = hand.lease_id.as_deref() else {
                continue;
            };
            if !hand.is_live_lease(now) {
                info!(hand_id = %hand.id, lease_id, "deleting expired hand lease");
                if let Some(row) = self.store.expire_lease(&hand.id, lease_id).await? {
                    self.finish_delete(&row).await;
                }
                continue;
            }
            if matches!(
                self.infra.observe_hand(&hand.id, &hand.pod_name).await,
                HandObservation::Gone
            ) {
                warn!(hand_id = %hand.id, lease_id, "leased hand pod disappeared");
                if let Some(row) = self.store.retire_leased(&hand.id, lease_id).await? {
                    self.finish_delete(&row).await;
                }
            }
        }

        for hand in self.store.list_deleting().await? {
            self.finish_delete(&hand).await;
        }

        let live = self.store.live_ids().await?;
        match self
            .infra
            .sweep_orphans(&live, self.config.orphan_grace)
            .await
        {
            Ok(0) => {}
            Ok(deleted) => info!(deleted, "swept orphaned hand pods"),
            Err(error) => warn!(%error, "failed to sweep orphaned hand resources"),
        }
        Ok(())
    }

    async fn reconcile_thread_hand(
        &self,
        hand: HandBox,
        request: &LeaseRequest<'_>,
    ) -> HandsResult<ThreadHand> {
        if hand.is_binding() {
            let stale = hand.binding_at.is_none_or(|binding_at| {
                binding_at < OffsetDateTime::now_utc() - self.config.bind_timeout
            });
            if stale && let Some(lease_id) = hand.lease_id.as_deref() {
                warn!(hand_id = %hand.id, "deleting a stale binding hand");
                if let Some(row) = self.store.retire_binding(&hand.id, lease_id).await? {
                    self.finish_delete(&row).await;
                }
                return Ok(ThreadHand::Absent);
            }
            return Ok(ThreadHand::Wait);
        }
        if !hand.is_leased() {
            return Ok(ThreadHand::Absent);
        }
        let Some(lease_id) = hand.lease_id.as_deref() else {
            return Ok(ThreadHand::Absent);
        };
        let now = OffsetDateTime::now_utc();
        if !hand.is_live_lease(now) {
            if let Some(row) = self.store.expire_lease(&hand.id, lease_id).await? {
                self.finish_delete(&row).await;
            }
            return Ok(ThreadHand::Wait);
        }
        // A hand bound to another principal (the thread's principal changed)
        // is never rebound: retire it and acquire a fresh one.
        if !hand.belongs_to(request.thread_key, request.principal) {
            if let Some(row) = self.store.retire_leased(&hand.id, lease_id).await? {
                self.finish_delete(&row).await;
                return Ok(ThreadHand::Retired);
            }
            return Ok(ThreadHand::Wait);
        }
        match self.infra.observe_hand(&hand.id, &hand.pod_name).await {
            HandObservation::Ready { .. } => {
                // The thread's own live hand: reuse it, and count the checkout
                // as use. Losing the extension means the lease expired by the
                // database's clock in between; retire it and start over.
                let Some(extended) = self
                    .store
                    .extend_lease(&hand.id, lease_id, self.config.lease_duration)
                    .await?
                else {
                    if let Some(row) = self.store.expire_lease(&hand.id, lease_id).await? {
                        self.finish_delete(&row).await;
                    }
                    return Ok(ThreadHand::Wait);
                };
                self.render(&extended)
                    .await
                    .map(|lease| ThreadHand::Lease(Box::new(lease)))
            }
            HandObservation::Pending => Err(HandsError::NotReady(format!(
                "hand {} is not ready yet",
                hand.id
            ))),
            HandObservation::Gone => {
                if let Some(row) = self.store.retire_leased(&hand.id, lease_id).await? {
                    self.finish_delete(&row).await;
                }
                Ok(ThreadHand::Absent)
            }
            HandObservation::Unknown(error) => Err(HandsError::NotReady(format!(
                "cannot observe hand {} right now: {error}",
                hand.id
            ))),
        }
    }

    async fn wait_for_thread(&self, request: &LeaseRequest<'_>) -> HandsResult<WaitOutcome> {
        let deadline = Instant::now() + self.config.cold_create_timeout;
        loop {
            if let Some(hand) = self.store.find_thread_live(request.thread_key).await? {
                match self.reconcile_thread_hand(hand, request).await? {
                    ThreadHand::Lease(lease) => return Ok(WaitOutcome::Lease(lease)),
                    ThreadHand::Retired => return Ok(WaitOutcome::Retired),
                    ThreadHand::Absent => return Ok(WaitOutcome::Absent),
                    ThreadHand::Wait => {}
                }
            } else {
                return Ok(WaitOutcome::Absent);
            }
            if Instant::now() >= deadline {
                return Ok(WaitOutcome::TimedOut);
            }
            sleep(READY_POLL_INTERVAL).await;
        }
    }

    async fn create_warming(&self, size: HandSize) -> HandsResult<HandBox> {
        let id = new_hand_id();
        let pod_name = crate::model::pod_name_for_hand(&id);
        // The row exists before the proxy, Secret, or pod. Everything without a
        // row is therefore an orphan.
        let creating = self.store.insert_creating(&id, size, &pod_name).await?;
        let proxy = match self.infra.create_proxy(&id, size).await {
            Ok(proxy) => proxy,
            Err(error) => {
                self.retire_unleased(&creating, "creating").await;
                return Err(error);
            }
        };
        let Some(row) = self.store.record_proxy(&id, &proxy.id).await? else {
            // The row left `creating` before we recorded the proxy. Do not
            // touch external resources; without a row owning this id the
            // orphan sweeper removes them after the grace period.
            return Err(HandsError::Backend(
                "hand row left creating before its proxy was recorded".to_owned(),
            ));
        };
        let resources = match self.infra.create_hand_pod(&id, size, &proxy).await {
            Ok(resources) => resources,
            Err(error) => {
                self.retire_unleased(&row, "creating").await;
                return Err(error);
            }
        };
        let Some(warming) = self
            .store
            .mark_warming(&id, resources.pod_ip.as_deref())
            .await?
        else {
            // A sweep or another actor won the transition. Do not touch the
            // resources; whoever owns the row is responsible for them.
            return Err(HandsError::Backend(
                "hand row left creating while its pod was starting".to_owned(),
            ));
        };
        Ok(warming)
    }

    async fn wait_until_ready(&self, hand: &HandBox) -> HandsResult<Readiness> {
        let deadline = Instant::now() + self.config.cold_create_timeout;
        loop {
            match self.infra.observe_hand(&hand.id, &hand.pod_name).await {
                HandObservation::Ready { pod_ip } => {
                    return match self.store.mark_ready(&hand.id, &pod_ip).await? {
                        Some(ready) => Ok(Readiness::Ready(Box::new(ready))),
                        // Another actor marked it ready and claimed it between
                        // our observation and transition. Leave its resources
                        // alone and go back to the pool.
                        None => Ok(Readiness::NoLongerClaimable),
                    };
                }
                HandObservation::Gone => {
                    return Err(HandsError::NotReady(format!(
                        "hand {} pod disappeared before it became ready",
                        hand.id
                    )));
                }
                HandObservation::Pending => {
                    if Instant::now() >= deadline {
                        return Err(HandsError::NotReady(format!(
                            "hand {} did not become ready in time",
                            hand.id
                        )));
                    }
                    sleep(READY_POLL_INTERVAL).await;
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
        if let Err(error) = self.infra.bind_principal(&hand, &claim.principal).await {
            if let Some(row) = self.store.fail_binding(&hand.id, &claim.lease_id).await? {
                self.finish_delete(&row).await;
            }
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
        let env = self.infra.placeholders(principal).await?;
        let host = if pod_ip.contains(':') {
            format!("[{pod_ip}]")
        } else {
            pod_ip.to_owned()
        };
        Ok(HandLease {
            lease_id,
            hand_id: hand.id.clone(),
            size: hand.size(),
            principal: principal.to_owned(),
            url: format!("ws://{host}:7070"),
            token,
            env,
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
        Ok(self.store.total_hands().await? < self.config.max_hands)
    }

    async fn retire_unleased(&self, hand: &HandBox, expected_state: &str) {
        match self.store.retire_unleased(&hand.id, expected_state).await {
            Ok(Some(row)) => self.finish_delete(&row).await,
            Ok(None) => {}
            Err(error) => warn!(hand_id = %hand.id, %error, "failed to retire hand"),
        }
    }

    /// Delete a `deleting` row's resources and then the row. A failed resource
    /// deletion keeps the row so the sweeper retries it.
    async fn finish_delete(&self, hand: &HandBox) {
        finish_delete_with(self.store.as_ref(), self.infra.as_ref(), hand).await;
    }

    /// Start cleanup for a row that is already durably `deleting`.
    fn spawn_delete(&self, hand: HandBox) {
        let store = Arc::clone(&self.store);
        let infra = Arc::clone(&self.infra);
        tokio::spawn(async move {
            finish_delete_with(store.as_ref(), infra.as_ref(), &hand).await;
        });
    }
}

async fn finish_delete_with(store: &dyn HandStore, infra: &dyn HandInfra, hand: &HandBox) {
    if let Err(error) = infra
        .delete_hand(&hand.id, hand.iron_proxy_id.as_deref())
        .await
    {
        warn!(hand_id = %hand.id, %error, "failed to delete hand resources; will retry");
        return;
    }
    if let Err(error) = store.delete_deleting(&hand.id).await {
        warn!(hand_id = %hand.id, %error, "failed to delete hand row; will retry");
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, BTreeSet},
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
    };

    use async_trait::async_trait;

    use super::*;

    #[derive(Default)]
    struct FakeStore {
        hands: Mutex<Vec<HandBox>>,
        /// A winner delivered instead of claiming a ready row, to simulate
        /// losing the per-thread unique race.
        race_winner: Mutex<Option<HandBox>>,
        /// Lose the next specific claim and add a replacement ready hand.
        lose_specific: AtomicBool,
        /// Simulate another actor marking the next cold hand ready and claiming
        /// it before this waiter's mark_ready.
        lose_ready_mark: AtomicBool,
    }

    impl FakeStore {
        fn with_ready(count: usize, size: HandSize) -> Self {
            let mut hands = Vec::new();
            for index in 0..count {
                hands.push(hand(
                    &format!("hnd_ready{index}"),
                    size,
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
    }

    fn hand(id: &str, size: HandSize, state: &str, pod_ip: Option<&str>) -> HandBox {
        let now = OffsetDateTime::now_utc();
        HandBox {
            id: id.to_owned(),
            size: size.as_str().to_owned(),
            state: state.to_owned(),
            pod_name: crate::model::pod_name_for_hand(id),
            pod_ip: pod_ip.map(ToOwned::to_owned),
            iron_proxy_id: Some(format!("prx_{id}")),
            lease_id: matches!(state, "binding" | "leased").then(|| format!("hls_{id}")),
            thread_key: matches!(state, "binding" | "leased").then(|| "thread:old".to_owned()),
            principal: matches!(state, "binding" | "leased").then(|| "prn_old".to_owned()),
            binding_at: matches!(state, "binding" | "leased").then_some(now),
            leased_at: (state == "leased").then_some(now),
            lease_expires_at: (state == "leased").then_some(now + time::Duration::seconds(60)),
            created_at: now,
            updated_at: now,
        }
    }

    fn claim_row(hand: &mut HandBox, claim: &LeaseClaim) {
        hand.state = "binding".to_owned();
        hand.lease_id = Some(claim.lease_id.clone());
        hand.thread_key = Some(claim.thread_key.clone());
        hand.principal = Some(claim.principal.clone());
        hand.binding_at = Some(OffsetDateTime::now_utc());
        hand.leased_at = None;
        hand.lease_expires_at = None;
        hand.pod_ip.get_or_insert_with(|| "10.0.0.99".to_owned());
    }

    fn thread_busy(hands: &[HandBox], thread_key: &str) -> bool {
        hands.iter().any(|hand| {
            hand.thread_key.as_deref() == Some(thread_key)
                && (hand.is_binding() || hand.is_leased())
        })
    }

    #[async_trait]
    impl HandStore for FakeStore {
        async fn insert_creating(
            &self,
            id: &str,
            size: HandSize,
            pod_name: &str,
        ) -> HandsResult<HandBox> {
            let mut hand = hand(id, size, "creating", None);
            hand.pod_name = pod_name.to_owned();
            hand.iron_proxy_id = None;
            self.hands().push(hand.clone());
            Ok(hand)
        }

        async fn record_proxy(&self, id: &str, proxy_id: &str) -> HandsResult<Option<HandBox>> {
            let mut hands = self.hands();
            let Some(hand) = hands
                .iter_mut()
                .find(|hand| hand.id == id && hand.state == "creating")
            else {
                return Ok(None);
            };
            hand.iron_proxy_id = Some(proxy_id.to_owned());
            Ok(Some(hand.clone()))
        }

        async fn mark_warming(
            &self,
            id: &str,
            pod_ip: Option<&str>,
        ) -> HandsResult<Option<HandBox>> {
            let mut hands = self.hands();
            let Some(hand) = hands
                .iter_mut()
                .find(|hand| hand.id == id && hand.state == "creating")
            else {
                return Ok(None);
            };
            hand.state = "warming".to_owned();
            if pod_ip.is_some() {
                hand.pod_ip = pod_ip.map(ToOwned::to_owned);
            }
            Ok(Some(hand.clone()))
        }

        async fn mark_ready(&self, id: &str, pod_ip: &str) -> HandsResult<Option<HandBox>> {
            let mut hands = self.hands();
            if self.lose_ready_mark.swap(false, Ordering::SeqCst) {
                if let Some(hand) = hands.iter_mut().find(|hand| hand.id == id) {
                    let now = OffsetDateTime::now_utc();
                    hand.state = "leased".to_owned();
                    hand.pod_ip = Some(pod_ip.to_owned());
                    hand.thread_key = Some("thread:winner".to_owned());
                    hand.lease_id = Some("hls_winner".to_owned());
                    hand.leased_at = Some(now);
                    hand.lease_expires_at = Some(now + time::Duration::seconds(60));
                }
                hands.push(hand(
                    "hnd_replacement",
                    HandSize::Default,
                    "ready",
                    Some("10.0.0.77"),
                ));
                return Ok(None);
            }
            let Some(hand) = hands
                .iter_mut()
                .find(|hand| hand.id == id && matches!(hand.state.as_str(), "warming" | "ready"))
            else {
                return Ok(None);
            };
            if hand.state == "warming" {
                hand.state = "ready".to_owned();
                hand.pod_ip = Some(pod_ip.to_owned());
            }
            Ok(Some(hand.clone()))
        }

        async fn claim_ready(
            &self,
            size: HandSize,
            claim: &LeaseClaim,
        ) -> HandsResult<Option<HandBox>> {
            if let Some(winner) = self.race_winner.lock().expect("race lock").take() {
                let mut hands = self.hands();
                if !hands.iter().any(|hand| hand.id == winner.id) {
                    hands.push(winner);
                }
                return Err(HandsError::ThreadBusy);
            }
            let mut hands = self.hands();
            if thread_busy(&hands, &claim.thread_key) {
                return Err(HandsError::ThreadBusy);
            }
            let Some(hand) = hands
                .iter_mut()
                .find(|hand| hand.is_ready() && hand.size() == size)
            else {
                return Ok(None);
            };
            claim_row(hand, claim);
            Ok(Some(hand.clone()))
        }

        async fn claim_specific(
            &self,
            id: &str,
            claim: &LeaseClaim,
        ) -> HandsResult<Option<HandBox>> {
            if self.lose_specific.swap(false, Ordering::SeqCst) {
                {
                    let mut hands = self.hands();
                    if let Some(hand) = hands.iter_mut().find(|hand| hand.id == id) {
                        hand.state = "leased".to_owned();
                        hand.thread_key = Some("thread:winner".to_owned());
                        hand.lease_id = Some("hls_winner".to_owned());
                        hand.leased_at = Some(OffsetDateTime::now_utc());
                        hand.lease_expires_at =
                            Some(OffsetDateTime::now_utc() + time::Duration::seconds(60));
                    }
                    let replacement = hand(
                        "hnd_replacement",
                        HandSize::Default,
                        "ready",
                        Some("10.0.0.77"),
                    );
                    hands.push(replacement);
                }
                return Ok(None);
            }
            let mut hands = self.hands();
            if thread_busy(&hands, &claim.thread_key) {
                return Err(HandsError::ThreadBusy);
            }
            let Some(hand) = hands
                .iter_mut()
                .find(|hand| hand.id == id && hand.is_ready())
            else {
                return Ok(None);
            };
            claim_row(hand, claim);
            Ok(Some(hand.clone()))
        }

        async fn extend_lease(
            &self,
            id: &str,
            lease_id: &str,
            lease_duration: std::time::Duration,
        ) -> HandsResult<Option<HandBox>> {
            let now = OffsetDateTime::now_utc();
            let mut hands = self.hands();
            let Some(hand) = hands.iter_mut().find(|hand| {
                hand.id == id
                    && hand.is_leased()
                    && hand.lease_id.as_deref() == Some(lease_id)
                    && hand
                        .lease_expires_at
                        .is_some_and(|expires_at| expires_at > now)
            }) else {
                return Ok(None);
            };
            hand.lease_expires_at = Some(now + lease_duration);
            Ok(Some(hand.clone()))
        }

        async fn mark_leased(
            &self,
            id: &str,
            lease_id: &str,
            lease_duration: Duration,
        ) -> HandsResult<Option<HandBox>> {
            let mut hands = self.hands();
            let Some(hand) = hands.iter_mut().find(|hand| {
                hand.id == id && hand.is_binding() && hand.lease_id.as_deref() == Some(lease_id)
            }) else {
                return Ok(None);
            };
            hand.state = "leased".to_owned();
            let leased_at = OffsetDateTime::now_utc();
            hand.leased_at = Some(leased_at);
            hand.lease_expires_at = Some(
                leased_at
                    + time::Duration::try_from(lease_duration)
                        .expect("a lease duration fits in time::Duration"),
            );
            Ok(Some(hand.clone()))
        }

        async fn fail_binding(&self, id: &str, lease_id: &str) -> HandsResult<Option<HandBox>> {
            self.retire_binding(id, lease_id).await
        }

        async fn find_thread_live(&self, thread_key: &str) -> HandsResult<Option<HandBox>> {
            Ok(self
                .hands()
                .iter()
                .find(|hand| {
                    hand.thread_key.as_deref() == Some(thread_key)
                        && (hand.is_binding() || hand.is_leased())
                })
                .cloned())
        }

        async fn find_by_lease(&self, lease_id: &str) -> HandsResult<Option<HandBox>> {
            Ok(self
                .hands()
                .iter()
                .find(|hand| hand.lease_id.as_deref() == Some(lease_id))
                .cloned())
        }

        async fn expire_lease(&self, id: &str, lease_id: &str) -> HandsResult<Option<HandBox>> {
            let now = OffsetDateTime::now_utc();
            let mut hands = self.hands();
            let Some(hand) = hands.iter_mut().find(|hand| {
                hand.id == id
                    && hand.lease_id.as_deref() == Some(lease_id)
                    && hand.is_leased()
                    && hand
                        .lease_expires_at
                        .is_some_and(|expires_at| expires_at <= now)
            }) else {
                return Ok(None);
            };
            hand.state = "deleting".to_owned();
            Ok(Some(hand.clone()))
        }

        async fn retire_leased(&self, id: &str, lease_id: &str) -> HandsResult<Option<HandBox>> {
            let mut hands = self.hands();
            let Some(hand) = hands.iter_mut().find(|hand| {
                hand.id == id && hand.lease_id.as_deref() == Some(lease_id) && hand.is_leased()
            }) else {
                return Ok(None);
            };
            hand.state = "deleting".to_owned();
            Ok(Some(hand.clone()))
        }

        async fn retire_binding(&self, id: &str, lease_id: &str) -> HandsResult<Option<HandBox>> {
            let mut hands = self.hands();
            let Some(hand) = hands.iter_mut().find(|hand| {
                hand.id == id && hand.lease_id.as_deref() == Some(lease_id) && hand.is_binding()
            }) else {
                return Ok(None);
            };
            hand.state = "deleting".to_owned();
            Ok(Some(hand.clone()))
        }

        async fn retire_unleased(
            &self,
            id: &str,
            expected_state: &str,
        ) -> HandsResult<Option<HandBox>> {
            let mut hands = self.hands();
            let Some(hand) = hands
                .iter_mut()
                .find(|hand| hand.id == id && hand.state == expected_state)
            else {
                return Ok(None);
            };
            hand.state = "deleting".to_owned();
            Ok(Some(hand.clone()))
        }

        async fn delete_deleting(&self, id: &str) -> HandsResult<bool> {
            let mut hands = self.hands();
            let before = hands.len();
            hands.retain(|hand| !(hand.id == id && hand.is_deleting()));
            Ok(hands.len() != before)
        }

        async fn total_hands(&self) -> HandsResult<usize> {
            Ok(self
                .hands()
                .iter()
                .filter(|hand| hand.state != "deleting")
                .count())
        }

        async fn count_pool(&self, size: HandSize) -> HandsResult<usize> {
            Ok(self
                .hands()
                .iter()
                .filter(|hand| hand.size() == size && (hand.is_ready() || hand.is_warming()))
                .count())
        }

        async fn list_stuck_creating(
            &self,
            older_than: OffsetDateTime,
        ) -> HandsResult<Vec<HandBox>> {
            Ok(self
                .hands()
                .iter()
                .filter(|hand| hand.state == "creating" && hand.updated_at < older_than)
                .cloned()
                .collect())
        }

        async fn list_warming(&self) -> HandsResult<Vec<HandBox>> {
            Ok(self
                .hands()
                .iter()
                .filter(|hand| hand.is_warming())
                .cloned()
                .collect())
        }

        async fn list_ready(&self) -> HandsResult<Vec<HandBox>> {
            Ok(self
                .hands()
                .iter()
                .filter(|hand| hand.is_ready())
                .cloned()
                .collect())
        }

        async fn list_binding(&self) -> HandsResult<Vec<HandBox>> {
            Ok(self
                .hands()
                .iter()
                .filter(|hand| hand.is_binding())
                .cloned()
                .collect())
        }

        async fn list_leased(&self) -> HandsResult<Vec<HandBox>> {
            Ok(self
                .hands()
                .iter()
                .filter(|hand| hand.is_leased())
                .cloned()
                .collect())
        }

        async fn list_deleting(&self) -> HandsResult<Vec<HandBox>> {
            Ok(self
                .hands()
                .iter()
                .filter(|hand| hand.is_deleting())
                .cloned()
                .collect())
        }

        async fn live_ids(&self) -> HandsResult<BTreeSet<String>> {
            Ok(self.hands().iter().map(|hand| hand.id.clone()).collect())
        }
    }

    #[derive(Default)]
    struct FakeInfra {
        state: Mutex<FakeInfraState>,
    }

    #[derive(Default)]
    struct FakeInfraState {
        proxies: Vec<(String, HandSize)>,
        pods: Vec<String>,
        delete_attempts: Vec<String>,
        deleted: Vec<String>,
        delete_failures: BTreeMap<String, usize>,
        delete_delay: Duration,
        bound: Vec<(String, String)>,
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

        fn delay_delete(&self, delay: Duration) {
            self.state().delete_delay = delay;
        }

        fn lose_token(&self, id: &str) {
            self.state().missing_tokens.insert(id.to_owned());
        }
    }

    #[async_trait]
    impl HandInfra for FakeInfra {
        async fn create_proxy(&self, id: &str, size: HandSize) -> HandsResult<crate::HandProxy> {
            self.state().proxies.push((id.to_owned(), size));
            Ok(crate::HandProxy {
                id: format!("prx_{id}"),
                token: format!("proxy-token-{id}"),
            })
        }

        async fn create_hand_pod(
            &self,
            id: &str,
            _size: HandSize,
            proxy: &crate::HandProxy,
        ) -> HandsResult<crate::HandResources> {
            self.state().pods.push(id.to_owned());
            Ok(crate::HandResources {
                pod_name: crate::model::pod_name_for_hand(id),
                pod_ip: Some("10.0.0.50".to_owned()),
                iron_proxy_id: proxy.id.clone(),
            })
        }

        async fn observe_hand(&self, id: &str, _pod_name: &str) -> HandObservation {
            self.state()
                .observation
                .get(id)
                .cloned()
                .unwrap_or(HandObservation::Ready {
                    pod_ip: "10.0.0.50".to_owned(),
                })
        }

        async fn bind_principal(&self, hand: &HandBox, principal: &str) -> HandsResult<()> {
            if self.state().fail_bind.contains(&hand.id) {
                return Err(HandsError::Backend("proxy did not acknowledge".to_owned()));
            }
            self.state()
                .bound
                .push((hand.id.clone(), principal.to_owned()));
            Ok(())
        }

        async fn placeholders(&self, principal: &str) -> HandsResult<BTreeMap<String, String>> {
            Ok(BTreeMap::from([(
                "GITHUB_TOKEN".to_owned(),
                format!("placeholder-{principal}"),
            )]))
        }

        async fn read_token(&self, id: &str) -> HandsResult<String> {
            if self.state().missing_tokens.contains(id) {
                return Err(HandsError::Backend(format!("hand {id} Secret is gone")));
            }
            Ok(format!("hand-token-{id}"))
        }

        async fn delete_hand(&self, id: &str, _proxy_id: Option<&str>) -> HandsResult<()> {
            let delay = self.state().delete_delay;
            if !delay.is_zero() {
                sleep(delay).await;
            }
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
        ) -> HandsResult<u32> {
            Ok(0)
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
        fn infra_created(&self) -> Vec<(String, HandSize)> {
            self.infra.state().proxies.clone()
        }
        fn infra_deleted(&self) -> Vec<String> {
            self.infra.state().deleted.clone()
        }
        fn infra_bound(&self) -> Vec<(String, String)> {
            self.infra.state().bound.clone()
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
                    pool_sizes: BTreeMap::from([(HandSize::Default, 2), (HandSize::Large, 0)]),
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
            size: None,
        }
    }

    #[tokio::test]
    async fn the_threads_hand_is_reused_across_turns_and_extended() {
        let store = FakeStore::with_ready(2, HandSize::Default);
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
            pool.infra_bound(),
            vec![(first.hand_id.clone(), "prn_channel".to_owned())],
            "a hand is bound once, to the principal only"
        );
        assert!(pool.infra_deleted().is_empty());
    }

    #[tokio::test]
    async fn a_different_principal_retires_the_old_hand_and_returns_a_new_one() {
        let store = FakeStore::with_ready(2, HandSize::Default);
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
        assert_eq!(pool.infra_bound().len(), 2, "never a rebind");
    }

    #[tokio::test]
    async fn touch_extends_only_the_owners_live_lease() {
        let store = FakeStore::with_ready(1, HandSize::Default);
        let infra = FakeInfra::default();
        let pool = pool(store, infra, 10);
        let lease = pool
            .lease(request("thread:a", "prn_channel"))
            .await
            .expect("lease");
        {
            let mut hands = pool.store_hands();
            hands[0].lease_expires_at =
                Some(OffsetDateTime::now_utc() + time::Duration::seconds(5));
        }
        let touched = pool
            .touch(&lease.lease_id, "thread:a", "prn_channel")
            .await
            .expect("touch");
        assert!(touched.expires_at > OffsetDateTime::now_utc() + time::Duration::seconds(60));
        for (thread, principal) in [("thread:b", "prn_channel"), ("thread:a", "prn_other")] {
            assert!(matches!(
                pool.touch(&lease.lease_id, thread, principal).await,
                Err(HandsError::NotFound)
            ));
        }
        assert!(matches!(
            pool.touch("hls_unknown", "thread:a", "prn_channel").await,
            Err(HandsError::NotFound)
        ));
        {
            let mut hands = pool.store_hands();
            hands[0].lease_expires_at =
                Some(OffsetDateTime::now_utc() - time::Duration::seconds(1));
        }
        assert!(
            matches!(
                pool.touch(&lease.lease_id, "thread:a", "prn_channel").await,
                Err(HandsError::NotFound)
            ),
            "an expired lease is never revived"
        );
    }

    #[tokio::test]
    async fn bind_failure_transitions_the_hand_to_deleting() {
        let store = FakeStore::with_ready(1, HandSize::Default);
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
    async fn stale_binding_rows_are_swept_to_deleting() {
        let store = FakeStore::default();
        let mut binding = hand("hnd_stale", HandSize::Default, "binding", Some("10.0.0.8"));
        binding.thread_key = Some("thread:a".to_owned());
        binding.lease_id = Some("hls_stale".to_owned());
        binding.binding_at = Some(OffsetDateTime::now_utc() - time::Duration::seconds(60));
        store.insert_raw(binding);
        let infra = FakeInfra::default();
        let pool = pool(store, infra, 10);
        pool.sweep_once().await.expect("sweep");
        assert!(pool.infra_deleted().iter().any(|id| id == "hnd_stale"));
        assert!(pool.store_hands().is_empty());
    }

    #[tokio::test]
    async fn unique_race_loser_waits_for_the_winner_and_leaves_its_pod_alone() {
        let store = FakeStore::with_ready(1, HandSize::Default);
        let mut winner = hand("hnd_winner", HandSize::Default, "leased", Some("10.0.0.20"));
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
                .any(|hand| hand.id == "hnd_winner" && hand.is_leased())
        );
    }

    #[tokio::test]
    async fn cold_create_claim_lost_retries_from_the_pool_and_destroys_nothing() {
        let store = FakeStore::default();
        store.lose_specific.store(true, Ordering::SeqCst);
        let infra = FakeInfra::default();
        let pool = pool(store, infra, 10);
        let lease = pool
            .lease(request("thread:a", "prn_channel"))
            .await
            .expect("replacement lease");
        assert_eq!(lease.hand_id, "hnd_replacement");
        assert!(
            pool.infra_deleted().is_empty(),
            "the lost cold hand is kept"
        );
        assert!(
            pool.store_hands()
                .iter()
                .any(|hand| hand.is_leased() && hand.thread_key.as_deref() == Some("thread:winner"))
        );
    }

    #[tokio::test]
    async fn unknown_observation_never_destroys_on_request_or_sweep() {
        let store = FakeStore::with_ready(1, HandSize::Default);
        let infra = FakeInfra::default();
        let pool = pool(store, infra, 10);
        let lease = pool
            .lease(request("thread:a", "prn_channel"))
            .await
            .expect("lease");
        pool.infra.observe(
            &lease.hand_id,
            HandObservation::Unknown("API timeout".to_owned()),
        );
        assert!(matches!(
            pool.lease(request("thread:a", "prn_channel")).await,
            Err(HandsError::NotReady(_))
        ));
        pool.sweep_once().await.expect("sweep");
        assert!(pool.infra_deleted().is_empty());
        assert_eq!(pool.store_hands().len(), 1);
    }

    #[tokio::test]
    async fn unknown_readiness_does_not_destroy_a_warming_hand() {
        let store = FakeStore::default();
        let infra = FakeInfra::default();
        let pool = pool(store, infra, 10);
        let warming = pool
            .pool
            .create_warming(HandSize::Default)
            .await
            .expect("create warming");
        pool.infra.observe(
            &warming.id,
            HandObservation::Unknown("API timeout".to_owned()),
        );
        assert!(matches!(
            pool.pool.wait_until_ready(&warming).await,
            Err(HandsError::NotReady(_))
        ));
        assert!(pool.infra_deleted().is_empty());
        assert!(
            pool.store_hands()
                .iter()
                .any(|hand| hand.id == warming.id && hand.is_warming())
        );
    }

    #[tokio::test]
    async fn ready_row_whose_pod_is_gone_is_reconciled() {
        let store = FakeStore::with_ready(1, HandSize::Default);
        let infra = FakeInfra::default();
        infra.observe("hnd_ready0", HandObservation::Gone);
        let pool = pool(store, infra, 10);
        pool.sweep_once().await.expect("sweep");
        assert!(pool.infra_deleted().iter().any(|id| id == "hnd_ready0"));
        assert!(pool.store_hands().is_empty());
    }

    #[tokio::test]
    async fn deleting_rows_are_retried_until_resources_are_gone() {
        let store = FakeStore::default();
        let mut deleting = hand(
            "hnd_deleting",
            HandSize::Default,
            "deleting",
            Some("10.0.0.8"),
        );
        deleting.iron_proxy_id = Some("prx_hnd_deleting".to_owned());
        store.insert_raw(deleting);
        let infra = FakeInfra::default();
        infra.fail_delete("hnd_deleting", 1);
        let pool = pool(store, infra, 10);
        pool.sweep_once().await.expect("first sweep");
        assert_eq!(pool.store_hands().len(), 1);
        pool.sweep_once().await.expect("second sweep");
        assert!(pool.store_hands().is_empty());
        assert!(
            pool.infra
                .state()
                .delete_attempts
                .iter()
                .filter(|id| id.as_str() == "hnd_deleting")
                .count()
                >= 2
        );
    }

    #[tokio::test]
    async fn release_returns_once_the_row_is_durably_deleting() {
        let store = FakeStore::with_ready(1, HandSize::Default);
        let infra = FakeInfra::default();
        let pool = pool(store, infra, 10);
        let lease = pool
            .lease(request("thread:a", "prn_channel"))
            .await
            .expect("lease");
        pool.release(&lease.lease_id, "thread:a", "prn_channel")
            .await
            .expect("release");
        assert!(
            pool.store_hands()
                .iter()
                .any(|hand| hand.id == lease.hand_id && hand.is_deleting()),
            "release returns once the row is durably deleting"
        );
        // Cleanup runs in the background; the sweeper is the durable retry.
        pool.sweep_once().await.expect("sweep");
        assert!(pool.store_hands().is_empty());
        assert!(
            pool.infra_deleted()
                .iter()
                .any(|deleted| deleted == &lease.hand_id)
        );
        assert!(matches!(
            pool.release(&lease.lease_id, "thread:a", "prn_channel")
                .await,
            Err(HandsError::NotFound)
        ));
    }

    #[tokio::test]
    async fn release_returns_before_slow_resource_deletion_finishes() {
        let store = FakeStore::with_ready(1, HandSize::Default);
        let infra = FakeInfra::default();
        let pool = pool(store, infra, 10);
        let lease = pool
            .lease(request("thread:a", "prn_channel"))
            .await
            .expect("lease");
        pool.infra.delay_delete(Duration::from_secs(5));
        tokio::time::timeout(
            Duration::from_millis(500),
            pool.release(&lease.lease_id, "thread:a", "prn_channel"),
        )
        .await
        .expect("release must not await external cleanup")
        .expect("release");
        assert!(
            pool.store_hands()
                .iter()
                .any(|hand| hand.id == lease.hand_id && hand.is_deleting())
        );
    }

    #[tokio::test]
    async fn release_by_another_thread_does_not_delete_the_hand() {
        let store = FakeStore::with_ready(1, HandSize::Default);
        let infra = FakeInfra::default();
        let pool = pool(store, infra, 10);
        let lease = pool
            .lease(request("thread:a", "prn_channel"))
            .await
            .expect("lease");
        assert!(matches!(
            pool.release(&lease.lease_id, "thread:b", "prn_channel")
                .await,
            Err(HandsError::NotFound)
        ));
        assert!(matches!(
            pool.release(&lease.lease_id, "thread:a", "prn_other").await,
            Err(HandsError::NotFound)
        ));
        assert!(pool.infra_deleted().is_empty());
        assert_eq!(pool.store.total_hands().await.unwrap(), 1);
    }

    #[tokio::test]
    async fn replenisher_fills_each_size_to_target_and_respects_the_cap() {
        let store = FakeStore::default();
        let infra = FakeInfra::default();
        let pool = pool(store, infra, 15);
        pool.replenish_once().await.expect("replenish");
        assert_eq!(pool.store.count_pool(HandSize::Default).await.unwrap(), 2);
        assert_eq!(pool.store.count_pool(HandSize::Large).await.unwrap(), 0);
        assert_eq!(pool.infra_created().len(), 2);
    }

    #[tokio::test]
    async fn sweeper_deletes_expired_leases() {
        let store = FakeStore::with_ready(1, HandSize::Default);
        let infra = FakeInfra::default();
        let pool = pool(store, infra, 10);
        let lease = pool
            .lease(request("thread:a", "prn_channel"))
            .await
            .expect("lease");
        {
            let mut hands = pool.store_hands();
            hands[0].lease_expires_at =
                Some(OffsetDateTime::now_utc() - time::Duration::seconds(1));
        }
        pool.sweep_once().await.expect("sweep");
        assert!(pool.store_hands().is_empty());
        assert!(
            pool.infra_deleted()
                .iter()
                .any(|deleted| deleted == &lease.hand_id)
        );
        let replacement = pool
            .lease(request("thread:a", "prn_channel"))
            .await
            .expect("a lease after the expired one was swept");
        assert_ne!(replacement.hand_id, lease.hand_id);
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
    async fn readiness_is_idempotent_when_the_replenisher_marks_the_hand_first() {
        let store = FakeStore::default();
        let infra = FakeInfra::default();
        let pool = pool(store, infra, 10);
        let warming = pool
            .pool
            .create_warming(HandSize::Default)
            .await
            .expect("create warming");
        let ready = pool
            .store
            .mark_ready(&warming.id, "10.0.0.50")
            .await
            .expect("replenisher mark ready")
            .expect("replenisher sees the row");
        assert!(ready.is_ready());
        let waited = pool
            .pool
            .wait_until_ready(&warming)
            .await
            .expect("idempotent readiness");
        let Readiness::Ready(waited) = waited else {
            panic!("the replenisher left the row claimable");
        };
        assert_eq!(waited.id, warming.id);
        assert!(waited.is_ready());
        assert!(pool.infra_deleted().is_empty());
    }

    #[tokio::test]
    async fn cold_claim_lost_before_readiness_retries_the_pool() {
        let store = FakeStore::default();
        store.lose_ready_mark.store(true, Ordering::SeqCst);
        let infra = FakeInfra::default();
        let pool = pool(store, infra, 10);
        let lease = pool
            .lease(request("thread:a", "prn_channel"))
            .await
            .expect("replacement lease after losing readiness");
        assert_eq!(lease.hand_id, "hnd_replacement");
        assert!(
            pool.infra_deleted().is_empty(),
            "a hand claimed by another actor is never destroyed"
        );
        assert!(
            pool.store_hands()
                .iter()
                .any(|hand| hand.thread_key.as_deref() == Some("thread:winner"))
        );
    }

    #[tokio::test]
    async fn over_age_warming_hand_with_unknown_observation_is_not_retired() {
        let store = FakeStore::default();
        let mut stale = hand("hnd_stale", HandSize::Default, "warming", None);
        stale.updated_at = OffsetDateTime::now_utc() - time::Duration::seconds(600);
        store.insert_raw(stale);
        let infra = FakeInfra::default();
        infra.observe(
            "hnd_stale",
            HandObservation::Unknown("API timeout".to_owned()),
        );
        let pool = pool(store, infra, 10);
        pool.sweep_once().await.expect("sweep");
        assert!(pool.infra_deleted().is_empty());
        assert!(
            pool.store_hands()
                .iter()
                .any(|hand| hand.id == "hnd_stale" && hand.is_warming())
        );
    }

    #[tokio::test]
    async fn over_age_warming_hand_with_pending_observation_is_retired() {
        let store = FakeStore::default();
        let mut stale = hand("hnd_stale", HandSize::Default, "warming", None);
        stale.updated_at = OffsetDateTime::now_utc() - time::Duration::seconds(600);
        store.insert_raw(stale);
        let infra = FakeInfra::default();
        infra.observe("hnd_stale", HandObservation::Pending);
        let pool = pool(store, infra, 10);
        pool.sweep_once().await.expect("sweep");
        assert!(pool.infra_deleted().iter().any(|id| id == "hnd_stale"));
        assert!(pool.store_hands().is_empty());
    }

    #[tokio::test]
    async fn lease_replaces_a_live_lease_whose_hand_vanished() {
        let store = FakeStore::with_ready(2, HandSize::Default);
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
        assert_eq!(pool.store.total_hands().await.unwrap(), 1);
    }

    #[tokio::test]
    async fn lease_does_not_destroy_a_live_lease_whose_secret_cannot_be_read() {
        let store = FakeStore::with_ready(1, HandSize::Default);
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
        assert_eq!(pool.store.total_hands().await.unwrap(), 1);
    }
}
