//! Warm pool, lease store, and Kubernetes driver for Centaur hands.
//!
//! A hand is a single-use pod with a `hand` container and a per-hand
//! `iron-proxy` sidecar. The pool keeps a few unbound hands ready and leases
//! one to a thread, binding its proxy once to the thread's principal. The
//! thread keeps the hand across turns while it is used; an unused lease
//! expires and the hand is deleted, never reused. Credentials stay in the
//! proxy: a lease carries only the principal's replace placeholders.

mod k8s;
mod model;
mod pool;
mod store;

pub use k8s::{
    HandInfra, HandK8sConfig, HandObservation, HandProxy, HandResources, KubernetesHandInfra,
};
pub use model::{
    HandBox, HandLease, HandSize, LeaseClaim, LeaseExpiry, LeaseRequest, new_hand_id, new_lease_id,
    pod_name_for_hand, secret_name_for_hand,
};
pub use pool::{HandPool, HandPoolConfig};
pub use store::{HandStore, HandsError, HandsResult, PgHandStore};
