//! Warm pool, lease store, and Kubernetes driver for Centaur hands.
//!
//! A hand is a single-use pod running a single `hand` container whose
//! built-in loopback proxy routes outbound traffic through the shared
//! multi-tenant `iron-proxy` using the principal-only egress token forwarded on
//! tool calls.
//! The pool keeps a few unbound hands ready and leases one to a thread. The
//! thread keeps the hand across turns while it is used; an unused lease
//! expires and the hand is deleted, never reused. Credentials stay in the
//! shared proxy; the hand container gets its environment only from its pod spec.

mod k8s;
mod model;
mod pool;
mod store;

pub use k8s::{HandInfra, HandK8sConfig, HandObservation, KubernetesHandInfra};
pub use model::{HandBox, HandLease, LeaseClaim, LeaseExpiry, LeaseRequest};
pub use pool::{HandPool, HandPoolConfig};
pub use store::{HandStore, HandsError, HandsResult, PgHandStore};
