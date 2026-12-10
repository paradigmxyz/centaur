use async_trait::async_trait;
use std::collections::BTreeMap;

use crate::{
    ObservedSandbox, SandboxHandle, SandboxId, SandboxIo, SandboxResult, SandboxSpec, SandboxStatus,
};

#[async_trait]
/// Backend-neutral lifecycle and byte-I/O operations for one sandbox runtime.
///
/// This trait intentionally models only the isolated workload primitive. Higher
/// layers decide why the sandbox exists and how stdin/stdout bytes should be
/// framed.
pub trait SandboxBackend: Send + Sync {
    /// Stable backend name used in handles, observations, and diagnostics.
    fn name(&self) -> &'static str;

    /// Create a sandbox from the supplied workload spec and return its handle.
    async fn create(&self, spec: SandboxSpec) -> SandboxResult<SandboxHandle>;

    /// Open owned stdin/stdout/stderr handles for a running sandbox.
    async fn open_io(&self, id: &SandboxId) -> SandboxResult<SandboxIo>;

    /// Read the sandbox workload's recorded stdout history since `since`.
    ///
    /// Live io streams only deliver output from attach time forward; output
    /// emitted while no reader was attached (for example across a control
    /// plane restart) is otherwise lost. Backends whose runtime records the
    /// workload's stdout (such as Kubernetes pod logs) can replay it here so
    /// orphaned executions can be adopted instead of failed.
    async fn read_output_since(
        &self,
        _id: &SandboxId,
        _since: Option<std::time::SystemTime>,
    ) -> SandboxResult<Vec<String>> {
        Err(crate::SandboxError::Unsupported {
            backend: self.name(),
            operation: "read_output_since",
        })
    }

    /// Return the network address (`<host>`, with IPv6 literals bracketed)
    /// where a running sandbox's workload accepts TCP connections.
    ///
    /// Backends that do not expose workload networking return
    /// [`crate::SandboxError::Unsupported`]. Callers add the port.
    async fn workload_address(&self, _id: &SandboxId) -> SandboxResult<String> {
        Err(crate::SandboxError::Unsupported {
            backend: self.name(),
            operation: "workload_address",
        })
    }

    /// Return the portable, cheap lifecycle status for a sandbox.
    async fn status(&self, id: &SandboxId) -> SandboxResult<SandboxStatus>;

    /// Return the full observed runtime snapshot for one sandbox.
    ///
    /// Unlike [`SandboxBackend::status`], this can include backend-owned
    /// diagnostic context used by reconcilers.
    async fn observe(&self, id: &SandboxId) -> SandboxResult<ObservedSandbox>;

    /// List all sandbox observations owned by this backend/control plane.
    async fn list_observed(&self) -> SandboxResult<Vec<ObservedSandbox>>;

    /// Stop the sandbox and clean up backend-owned runtime resources.
    async fn stop(&self, id: &SandboxId) -> SandboxResult<()>;

    /// Rebind a running sandbox's managed iron-proxy to a different
    /// iron-control principal, together with the requesting user's principal
    /// for the current turn (`None` clears a previous requester binding).
    async fn assign_iron_control_proxy_principal(
        &self,
        _id: &SandboxId,
        _principal_id: &str,
        _requester_principal_id: Option<&str>,
        _labels: &BTreeMap<String, String>,
    ) -> SandboxResult<()> {
        Err(crate::SandboxError::Unsupported {
            backend: self.name(),
            operation: "assign_iron_control_proxy_principal",
        })
    }

    /// Ensure a running sandbox's managed iron-proxy resources are present and
    /// usable for the supplied iron-control principal and requester without
    /// otherwise changing the sandbox lifecycle.
    async fn ensure_iron_control_proxy_resources(
        &self,
        _id: &SandboxId,
        _principal_id: &str,
        _requester_principal_id: Option<&str>,
        _labels: &BTreeMap<String, String>,
        _refresh_config: bool,
    ) -> SandboxResult<()> {
        Ok(())
    }

    /// Open the observability network path for a running sandbox that was
    /// created without it, without restarting the workload. Warm sandboxes
    /// boot without observability so one pool serves sessions with and
    /// without it.
    async fn enable_observability(&self, _id: &SandboxId) -> SandboxResult<()> {
        Err(crate::SandboxError::Unsupported {
            backend: self.name(),
            operation: "enable_observability",
        })
    }

    /// Suspend the sandbox while preserving any backend-supported runtime state.
    async fn pause(&self, id: &SandboxId) -> SandboxResult<()>;

    /// Resume a previously suspended sandbox and wait until it can serve I/O.
    async fn resume(&self, id: &SandboxId) -> SandboxResult<()>;

    /// Delete iron-proxy resources that outlived their sandbox.
    ///
    /// A failed create, resume, or unwind can leave the proxy's pod, service,
    /// and network policies behind, and once the Sandbox CR is gone nothing
    /// keyed on an observed sandbox can reach them. Backends that manage no
    /// proxy resources report none. Returns the number of resources deleted
    /// per class.
    async fn reap_orphan_iron_proxy_resources(
        &self,
        _grace: std::time::Duration,
    ) -> SandboxResult<BTreeMap<String, u32>> {
        Ok(BTreeMap::new())
    }
}
