//! Warm pool, lease store, and Kubernetes driver for Centaur hands.
//!
//! A hand is a single-use pod with a `hand` container and a per-hand
//! `iron-proxy` sidecar. The pool keeps a few unbound hands ready and leases
//! one to a thread, binding its proxy once to the thread's principal. The
//! thread keeps the hand across turns while it is used; an unused lease
//! expires and the hand is deleted, never reused. Credentials stay in the
//! proxy; the hand container gets its environment only from its pod spec.

mod k8s;
mod model;
mod pool;
mod store;

pub use k8s::{HandInfra, HandK8sConfig, KubernetesHandInfra};
pub use model::{HandLease, HandSize, LeaseExpiry, LeaseRequest};
pub use pool::{HandPool, HandPoolConfig};
pub use store::{HandsError, PgHandStore};
