use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, SystemTime};

use centaur_iron_proxy::{ProxyFragment, SourceKind, SourcePolicy};
use centaur_sandbox_core::{
    ResourceRequirements, SandboxError, SandboxId, SandboxResult, SandboxSpec,
};
use k8s_openapi::api::apps::v1::{Deployment, DeploymentSpec};
use k8s_openapi::api::core::v1::{
    Capabilities, Container, ContainerPort, EmptyDirVolumeSource, EnvFromSource,
    EnvVar as K8sEnvVar, HTTPGetAction, KeyToPath, Pod, PodSpec, PodTemplateSpec, Probe,
    ProjectedVolumeSource, ResourceClaim as K8sResourceClaim,
    ResourceRequirements as K8sResourceRequirements, SecretEnvSource, SecretProjection,
    SecurityContext, Service, ServicePort, ServiceSpec, Volume, VolumeMount, VolumeProjection,
};
use k8s_openapi::api::networking::v1::{
    IPBlock, NetworkPolicy, NetworkPolicyEgressRule, NetworkPolicyIngressRule, NetworkPolicyPeer,
    NetworkPolicyPort, NetworkPolicySpec,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{LabelSelector, ObjectMeta};
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use kube::api::{DeleteParams, ListParams, Patch, PatchParams, PostParams};
use kube::{Api, Resource};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep};

use crate::{
    AgentSandboxBackend, MANAGED_BY_LABEL, MANAGED_BY_VALUE, OBSERVABILITY_ENABLED_LABEL,
    OtlpEgressTarget, SANDBOX_ID_LABEL, is_not_found, map_kube_error,
};

const IRON_PROXY_LABEL: &str = "centaur.ai/iron-proxy";
const IRON_CONTROL_PROXY_ID_ANNOTATION: &str = "centaur.ai/iron-control-proxy-id";
const FIREWALL_CA_MOUNT_PATH: &str = "/firewall-certs";
pub(crate) const FIREWALL_CA_CERT_PATH: &str = "/firewall-certs/ca-cert.pem";
/// File names the sandbox and iron-proxy entrypoint expect inside their CA
/// mounts; Secret entries are projected onto these regardless of their keys.
const CA_CERT_FILE: &str = "ca-cert.pem";
const CA_KEY_FILE: &str = "ca-key.pem";
const PROXY_MANAGEMENT_PORT: u16 = 9092;
const PROXY_HEALTH_PORT: u16 = 9090;
// Managed-mode proxies carry no rendered config; these local listen/TLS
// settings (everything the control plane does not own) are passed as IRON_*
// env vars instead. The CA paths match where the entrypoint copies the
// mounted CA secret.
const PROXY_TUNNEL_PORT: u16 = 8080;
const PROXY_DNS_LISTEN: &str = ":53";
const PROXY_DNS_PROXY_IP: &str = "127.0.0.1";
const PROXY_TLS_MODE: &str = "mitm";
const PROXY_TLS_CA_CERT_PATH: &str = "/etc/iron-proxy/ca.crt";
const PROXY_TLS_CA_KEY_PATH: &str = "/etc/iron-proxy/ca.key";
const PROXY_UPSTREAM_RESPONSE_HEADER_TIMEOUT: &str = "120s";
const PROXY_UPSTREAM_DENY_CIDRS_ENV: &str = "IRON_PROXY_UPSTREAM_DENY_CIDRS";
const PROXY_LOG_LEVEL: &str = "info";
// iron-control multiplexes every Postgres upstream through a single listener,
// routing by database name; the control plane owns each upstream DSN/role/
// database. api-rs binds one local port (matching the chart's pgPort) and one
// shared client credential (random per sandbox) the sandbox presents on every
// DSN. These are the deploy-level env vars iron-proxy reads for that listener.
const PG_LISTENER_PORT: u16 = 5432;
const CENTAUR_POSTGRES_DSN_ENV: &str = "CENTAUR_POSTGRES_DSN";
const CENTAUR_CONSOLE_URL_ENV: &str = "CENTAUR_CONSOLE_URL";
const PG_LISTEN_ENV: &str = "IRON_PROXY_PG_LISTEN";
const PG_CLIENT_USER_ENV: &str = "IRON_PROXY_PG_CLIENT_USER";
const PG_CLIENT_PASSWORD_ENV: &str = "IRON_PROXY_PG_CLIENT_PASSWORD";
// Managed iron-proxy instances pick up principal/config changes on their next
// /proxy/sync poll (5s cadence upstream). Claiming a warm sandbox must not
// return before the proxy has applied the session principal's config: the
// harness fires its first LLM call within milliseconds of stdin, and an
// un-applied config sends the placeholder credential upstream (observed as
// Anthropic 401s when the first call beat the poll by ~350ms).
//
// The claim barrier asks the proxy directly: POST /v1/sync (immediate
// out-of-band sync), then poll GET /v1/status until the proxy reports the
// principal and a sync that started after the assignment committed. Proxy images without the managed-mode management API never answer
// on the management port; after PROXY_ACK_PROBE_WINDOW of failed probes the
// barrier falls back to the blind delay that covers a full poll interval plus
// apply latency (the pre-barrier behavior).
const PROXY_ACK_TIMEOUT: Duration = Duration::from_secs(10);
const PROXY_ACK_POLL_INTERVAL: Duration = Duration::from_millis(50);
const PROXY_ACK_PROBE_WINDOW: Duration = Duration::from_secs(2);
// A reassigned proxy already reports a config, possibly with the same
// principal (requester or label changes). The first sync completing after the
// barrier starts may have begun before the assignment committed; the second
// starts after the first finishes, so it carries the new config. A cold proxy
// is registered with its principal before the pod exists, so any sync counts.
const REASSIGN_FRESH_SYNCS: usize = 2;
const COLD_CREATE_FRESH_SYNCS: usize = 0;
const PROXY_REASSIGN_FALLBACK_DELAY: Duration = Duration::from_secs(6);

#[derive(Clone, Debug)]
pub struct IronProxyConfig {
    pub image: String,
    pub image_pull_policy: Option<String>,
    pub fragments: Vec<ProxyFragment>,
    pub source_policy: SourcePolicy,
    pub ca_cert_secret_name: String,
    /// Entry in `ca_cert_secret_name` holding the PEM CA certificate.
    pub ca_cert_secret_key: String,
    pub ca_key_secret_name: String,
    /// Entry in `ca_key_secret_name` holding the PEM CA private key.
    pub ca_key_secret_key: String,
    pub env_from_secret_names: Vec<String>,
    pub extra_env: BTreeMap<String, String>,
    pub upstream_deny_cidrs: Vec<String>,
    /// SSH listener settings for paired proxies; `None` leaves SSH off.
    pub ssh: Option<crate::ssh::SshProxyConfig>,
    /// Address ranges of an external core database (for example RDS or Cloud
    /// SQL). Proxies may reach them on `database_port`; the public-upstream rule
    /// excludes private ranges, where managed databases usually live.
    pub database_cidrs: Vec<String>,
    /// Pod labels of an in-cluster core database (the bundled Postgres or, for
    /// example, a CloudNativePG cluster). Proxies may reach these pods on
    /// `database_port`, in `database_namespace` or, when unset, the sandbox
    /// namespace. Empty allows no in-cluster database egress.
    pub database_pod_labels: BTreeMap<String, String>,
    pub database_namespace: Option<String>,
    pub database_port: u16,
    pub op_connect_app_name: String,
    pub op_connect_port: u16,
    pub api_pod_labels: BTreeMap<String, String>,
    pub control_plane_pod_labels: BTreeMap<String, String>,
    pub proxy_sync_pod_labels: BTreeMap<String, String>,
    /// In-cluster company-context API that proxies may reach on behalf of
    /// sandboxes, and the labels of its pods. Unset allows no such egress.
    pub company_context_url: Option<String>,
    pub company_context_pod_labels: BTreeMap<String, String>,
    /// In-cluster chart-renderer API that proxies may reach on behalf of
    /// sandboxes, and the labels of its pods. Unset allows no such egress.
    pub chart_renderer_url: Option<String>,
    pub chart_renderer_pod_labels: BTreeMap<String, String>,
    pub resources: Option<ResourceRequirements>,
}

impl IronProxyConfig {
    pub fn new(
        image: impl Into<String>,
        ca_cert_secret_name: impl Into<String>,
        ca_key_secret_name: impl Into<String>,
    ) -> Self {
        Self {
            image: image.into(),
            image_pull_policy: None,
            fragments: Vec::new(),
            source_policy: SourcePolicy::default(),
            ca_cert_secret_name: ca_cert_secret_name.into(),
            ca_cert_secret_key: CA_CERT_FILE.to_owned(),
            ca_key_secret_name: ca_key_secret_name.into(),
            ca_key_secret_key: CA_KEY_FILE.to_owned(),
            env_from_secret_names: Vec::new(),
            extra_env: BTreeMap::new(),
            upstream_deny_cidrs: Vec::new(),
            ssh: None,
            database_cidrs: Vec::new(),
            database_pod_labels: BTreeMap::new(),
            database_namespace: None,
            database_port: 5432,
            op_connect_app_name: "onepassword-connect".to_owned(),
            op_connect_port: 8080,
            api_pod_labels: BTreeMap::from([(
                "app.kubernetes.io/component".to_owned(),
                "api".to_owned(),
            )]),
            control_plane_pod_labels: BTreeMap::from([(
                "app.kubernetes.io/component".to_owned(),
                "console".to_owned(),
            )]),
            proxy_sync_pod_labels: BTreeMap::from([(
                "app.kubernetes.io/component".to_owned(),
                "proxy-sync".to_owned(),
            )]),
            company_context_url: None,
            company_context_pod_labels: BTreeMap::from([(
                "app.kubernetes.io/component".to_owned(),
                "company-context".to_owned(),
            )]),
            chart_renderer_url: None,
            chart_renderer_pod_labels: BTreeMap::from([(
                "app.kubernetes.io/component".to_owned(),
                "chart-renderer".to_owned(),
            )]),
            resources: None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ResolvedIronProxy {
    ssh: Option<crate::ssh::Identity>,
    proxy_host: String,
    proxy_port: u16,
    console_url: String,
    // iron-control principal OID this sandbox's proxy binds to.
    principal_id: String,
    // Requesting user's principal OID bound to the proxy for the current turn,
    // when the turn has one.
    requester_principal_id: Option<String>,
    // Labels applied to the iron-control proxy row and used by proxy-specific
    // config rendering in the control plane.
    labels: BTreeMap<String, String>,
    // The single Postgres listener the proxy multiplexes all upstreams through,
    // derived from the principal's effective config. `None` when the principal
    // resolves to no Postgres upstreams. The upstream DSN/role/database are
    // control-plane-owned; api-rs assigns the local listen/client knobs
    // (IRON_PROXY_PG_* + the per-upstream sandbox DSN env vars).
    pg: Option<ResolvedPg>,
    // Replace-secret placeholders the operator granted the principal
    // (`proxy_value` -> same), set as sandbox env so tools send the value the
    // proxy swaps. Infra placeholders are set separately from the known set.
    replace_placeholders: BTreeMap<String, String>,
    // Bearer key for the proxy's management API (/v1/status, /v1/sync),
    // random per proxy pod. The claim barrier reads it back off the live pod
    // env, so it survives api-rs restarts and respects env overrides.
    management_api_key: String,
    observability_enabled: bool,
}

struct ResolvedIronProxyRuntime {
    pg: Option<ResolvedPg>,
    replace_placeholders: BTreeMap<String, String>,
    observability_enabled: bool,
}

/// The single Postgres listener the proxy multiplexes every upstream through.
/// iron-control owns each upstream DSN/role/database and routes by database
/// name; api-rs only assigns the local listen port and the shared client
/// credential the sandbox presents (random per sandbox).
#[derive(Clone, Debug, Eq, PartialEq)]
struct ResolvedPg {
    /// Local listen address the proxy binds (e.g. ``0.0.0.0:5432``).
    listen: String,
    /// Listen port, exposed on the proxy Service and allowed sandbox→proxy.
    port: u16,
    /// Shared client user the sandbox connects as (random per sandbox).
    user: String,
    /// Shared client password (random per sandbox); set on both the proxy
    /// (CLIENT_PASSWORD) and every sandbox DSN so the two agree.
    password: String,
}

/// Env injected into a managed proxy pod so iron-proxy pulls its config from
/// iron-control instead of any local file.
struct ProxySyncEnv {
    proxy_id: String,
    control_url: String,
    token: String,
}

struct ControlPlaneEgressTarget {
    peer: NetworkPolicyPeer,
    port: u16,
}

impl AgentSandboxBackend {
    pub(crate) async fn resolve_iron_proxy(
        &self,
        id: &SandboxId,
        spec: &SandboxSpec,
    ) -> SandboxResult<Option<ResolvedIronProxy>> {
        if self.config.iron_proxy.is_none() {
            return Ok(None);
        }
        // iron-control is the only mode: the proxy pulls its entire effective
        // config from proxy-sync over `/proxy/sync`, so no config is rendered
        // locally — the remaining local settings are passed as IRON_* env vars
        // on the pod. The sandbox must carry the principal its proxy binds to.
        let principal_id = spec.iron_control_principal.clone().ok_or_else(|| {
            SandboxError::InvalidSpec(
                "iron-proxy sandbox spec is missing its iron-control principal".to_owned(),
            )
        })?;
        let pg = self.resolved_pg();
        let replace_placeholders = self.effective_replace_placeholders(&principal_id).await?;
        let labels = spec.iron_control_proxy_labels.clone();

        Ok(Some(self.resolved_iron_proxy_for_principal(
            id,
            principal_id,
            spec.iron_control_requester_principal.clone(),
            labels,
            ResolvedIronProxyRuntime {
                pg,
                replace_placeholders,
                observability_enabled: spec.capabilities.observability_enabled,
            },
        )?))
    }

    /// Read the principal's effective config from iron-control for the
    /// replace-secret placeholders set as sandbox env (so tools send the value
    /// the proxy swaps for the real secret). The Postgres DSN catalog is
    /// provided as one fixed local DSN instead — see [`Self::resolved_pg`].
    async fn effective_replace_placeholders(
        &self,
        principal: &str,
    ) -> SandboxResult<BTreeMap<String, String>> {
        let iron_control = &self.config.iron_control;
        let effective = iron_control
            .client
            .effective_config(principal)
            .await
            .map_err(|err| SandboxError::backend_source("iron-control effective_config", err))?;

        Ok(effective
            .secrets
            .iter()
            .filter_map(|secret| secret.replace.as_ref())
            .map(|replace| replace.proxy_value.trim().to_owned())
            .filter(|value| !value.is_empty() && !value.contains('='))
            .map(|value| (value.clone(), value))
            .collect())
    }

    /// Build the single local Postgres listener every managed iron-proxy
    /// exposes. The sandbox always receives one database-less base DSN; tools
    /// choose the database name, and iron-control decides which upstream
    /// credential/role backs that database for the currently assigned
    /// principal.
    fn resolved_pg(&self) -> Option<ResolvedPg> {
        self.config.iron_proxy.as_ref()?;
        Some(ResolvedPg {
            listen: format!("0.0.0.0:{PG_LISTENER_PORT}"),
            port: PG_LISTENER_PORT,
            user: format!("pg-user-{}", uuid::Uuid::new_v4().simple()),
            password: format!("pg-{}", uuid::Uuid::new_v4().simple()),
        })
    }

    /// Resolve the proxy for a resume, where only the sandbox id is known.
    /// Rebinds to the principal stamped on the sandbox at create (read back off
    /// its annotation, so it survives pause and api-rs restarts). Returns `None`
    /// when the sandbox has no proxy or carries no principal annotation.
    pub(crate) async fn resolve_iron_proxy_for_resume(
        &self,
        id: &SandboxId,
    ) -> SandboxResult<Option<ResolvedIronProxy>> {
        if self.config.iron_proxy.is_none() {
            return Ok(None);
        }
        let sandbox = self
            .sandboxes()
            .get(id.as_str())
            .await
            .map_err(|err| map_kube_error("get sandbox for resume", err))?;
        let annotations = sandbox.metadata.annotations.as_ref();
        let principal_id = annotations
            .and_then(|annotations| annotations.get(crate::IRON_CONTROL_PRINCIPAL_ANNOTATION))
            .cloned();
        let Some(principal_id) = principal_id else {
            return Ok(None);
        };
        // Carry the last turn's requester across the pause so the recreated
        // proxy row does not silently drop it before the post-resume ensure
        // call re-asserts the current turn's binding.
        let requester_principal_id = annotations
            .and_then(|annotations| annotations.get(crate::IRON_CONTROL_REQUESTER_ANNOTATION))
            .cloned();
        let pg = self.resolved_pg_for_recreation(Some(&sandbox));
        let replace_placeholders = self.effective_replace_placeholders(&principal_id).await?;
        let observability_enabled = sandbox_observability_enabled(&sandbox);
        Ok(Some(self.resolved_iron_proxy_for_principal(
            id,
            principal_id,
            requester_principal_id,
            BTreeMap::new(),
            ResolvedIronProxyRuntime {
                pg,
                replace_placeholders,
                observability_enabled,
            },
        )?))
    }

    fn resolved_iron_proxy_for_principal(
        &self,
        id: &SandboxId,
        principal_id: String,
        requester_principal_id: Option<String>,
        labels: BTreeMap<String, String>,
        runtime: ResolvedIronProxyRuntime,
    ) -> SandboxResult<ResolvedIronProxy> {
        let ssh = self
            .config
            .iron_proxy
            .as_ref()
            .and_then(|c| c.ssh.as_ref())
            .map(|ssh| crate::ssh::Identity::derive(ssh, &iron_proxy_service_name(id)))
            .transpose()?;
        Ok(ResolvedIronProxy {
            ssh,
            proxy_host: iron_proxy_service_name(id),
            proxy_port: PROXY_TUNNEL_PORT,
            console_url: self.config.iron_control.console_url.clone(),
            principal_id,
            requester_principal_id,
            labels,
            pg: runtime.pg,
            replace_placeholders: runtime.replace_placeholders,
            management_api_key: new_proxy_management_api_key(),
            observability_enabled: runtime.observability_enabled,
        })
    }

    pub(crate) async fn create_iron_proxy_resources(
        &self,
        id: &SandboxId,
        resolved: Option<&ResolvedIronProxy>,
    ) -> SandboxResult<()> {
        self.start_iron_proxy_resources(id, resolved).await?;
        self.wait_for_iron_proxy(id, resolved).await
    }

    /// Create the proxy's service, egress policies, and pod without waiting
    /// for the pod to boot, so callers can overlap that boot with other work.
    /// Pair with [`Self::wait_for_iron_proxy`].
    pub(crate) async fn start_iron_proxy_resources(
        &self,
        id: &SandboxId,
        resolved: Option<&ResolvedIronProxy>,
    ) -> SandboxResult<()> {
        let (Some(resolved), Some(iron_proxy)) = (resolved, self.config.iron_proxy.as_ref()) else {
            return Ok(());
        };
        self.delete_iron_proxy_resources(id).await?;
        let sync = self.register_sync_proxy(id, resolved).await?;
        self.services()
            .create(
                &PostParams::default(),
                &build_iron_proxy_service(id, resolved),
            )
            .await
            .map_err(|err| map_kube_error("create iron-proxy service", err))?;
        let control_target = control_plane_egress_target(
            &resolved.console_url,
            &self.config.namespace,
            iron_proxy.control_plane_pod_labels.clone(),
        );
        let proxy_sync_target = control_plane_egress_target(
            &sync.control_url,
            &self.config.namespace,
            iron_proxy.proxy_sync_pod_labels.clone(),
        );
        let mut control_targets = vec![control_target, proxy_sync_target];
        if let Some(url) = &iron_proxy.company_context_url {
            control_targets.push(control_plane_egress_target(
                url,
                &self.config.namespace,
                iron_proxy.company_context_pod_labels.clone(),
            ));
        }
        if let Some(url) = &iron_proxy.chart_renderer_url {
            control_targets.push(control_plane_egress_target(
                url,
                &self.config.namespace,
                iron_proxy.chart_renderer_pod_labels.clone(),
            ));
        }
        for policy in build_iron_proxy_network_policies(
            id,
            resolved,
            iron_proxy,
            &control_targets,
            self.config.otlp_egress.as_ref(),
        ) {
            self.network_policies()
                .create(&PostParams::default(), &policy)
                .await
                .map_err(|err| map_kube_error("create iron-proxy network policy", err))?;
        }
        self.deployments()
            .create(
                &PostParams::default(),
                &build_iron_proxy_deployment(
                    id,
                    iron_proxy,
                    resolved,
                    &sync,
                    ProxyPodScheduling {
                        annotations: &self.config.pod_annotations,
                        node_selector: &self.config.node_selector,
                        tolerations: &self.config.tolerations,
                        runtime_class_name: self.config.runtime_class_name.as_deref(),
                        priority_class_name: self.config.priority_class_name.as_deref(),
                    },
                ),
            )
            .await
            .map_err(|err| map_kube_error("create iron-proxy deployment", err))?;
        Ok(())
    }

    /// Wait until a proxy started by [`Self::start_iron_proxy_resources`] is
    /// running and serving the resolved principal's config.
    pub(crate) async fn wait_for_iron_proxy(
        &self,
        id: &SandboxId,
        resolved: Option<&ResolvedIronProxy>,
    ) -> SandboxResult<()> {
        let (Some(resolved), Some(_)) = (resolved, self.config.iron_proxy.as_ref()) else {
            return Ok(());
        };
        self.wait_until_proxy_running(id).await?;
        self.wait_for_cold_proxy_principal_applied(id, &resolved.principal_id)
            .await;
        Ok(())
    }

    /// Register a per-sandbox proxy in iron-control and return the env (URL +
    /// `iprx_` token) to inject. The proxy OID is recorded so it can be
    /// deregistered on stop.
    async fn register_sync_proxy(
        &self,
        id: &SandboxId,
        resolved: &ResolvedIronProxy,
    ) -> SandboxResult<ProxySyncEnv> {
        let iron_control = &self.config.iron_control;
        let proxy = iron_control
            .client
            .create_proxy(
                id.as_str(),
                &resolved.principal_id,
                resolved.requester_principal_id.clone(),
                resolved.labels.clone(),
            )
            .await
            .map_err(|err| SandboxError::backend_source("iron-control create proxy", err))?;
        let token = proxy
            .token
            .ok_or_else(|| SandboxError::backend("iron-control create proxy returned no token"))?;
        self.proxy_ids
            .lock()
            .await
            .insert(id.as_str().to_owned(), proxy.id.clone());
        Ok(ProxySyncEnv {
            proxy_id: proxy.id,
            control_url: iron_control.control_url.clone(),
            token,
        })
    }

    /// Bind the per-sandbox proxy resources (deployment, service, network
    /// policies) to the Sandbox CR with ownerReferences so Kubernetes
    /// garbage-collects them (cascading Deployment -> ReplicaSet -> Pod) when
    /// the sandbox is deleted out-of-band (operator cleanup, a future
    /// shutdownPolicy). They are created before the Sandbox CR exists (the
    /// egress policies must precede the pod), so this runs as a separate patch
    /// once the CR is available.
    pub(crate) async fn adopt_iron_proxy_resources(
        &self,
        id: &SandboxId,
        sandbox: &crate::crd::Sandbox,
    ) -> SandboxResult<()> {
        let Some(owner_reference) = sandbox_owner_reference(sandbox) else {
            // Without a name or uid nothing can be bound, and the resources
            // stay cleanable by stop() only, so the gap must be visible.
            tracing::warn!(
                sandbox_id = id.as_str(),
                "sandbox CR carries no name or uid; leaving iron-proxy resources unowned"
            );
            return Ok(());
        };
        let params = PatchParams::default();
        let patch = Patch::Merge(json!({
            "metadata": { "ownerReferences": [owner_reference] },
        }));
        let mut failures = Vec::new();
        let deployment_name = iron_proxy_deployment_name(id);
        if let Err(err) = self
            .deployments()
            .patch(&deployment_name, &params, &patch)
            .await
            && !is_not_found(&err)
        {
            failures.push(format!(
                "deployment {deployment_name}: {}",
                map_kube_error("adopt iron-proxy deployment", err)
            ));
        }
        let service_name = iron_proxy_service_name(id);
        if let Err(err) = self.services().patch(&service_name, &params, &patch).await
            && !is_not_found(&err)
        {
            failures.push(format!(
                "service {service_name}: {}",
                map_kube_error("adopt iron-proxy service", err)
            ));
        }
        for name in iron_proxy_policy_names(id) {
            if let Err(err) = self.network_policies().patch(&name, &params, &patch).await
                && !is_not_found(&err)
            {
                failures.push(format!(
                    "network policy {name}: {}",
                    map_kube_error("adopt iron-proxy network policy", err)
                ));
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(SandboxError::backend(format!(
                "failed to adopt iron-proxy resources for {}: {}",
                id.as_str(),
                failures.join("; ")
            )))
        }
    }

    pub(crate) async fn delete_iron_proxy_resources(&self, id: &SandboxId) -> SandboxResult<()> {
        // Deliberately not gated on iron_proxy being configured: the resources
        // may exist from a previous configuration, and deleting absent ones is
        // a no-op.
        //
        // Deregister the iron-control proxy first (best-effort): once the pod is
        // gone the token is useless, and a stale proxy row just fails to sync.
        if let Some(proxy_id) = self.proxy_ids.lock().await.remove(id.as_str()) {
            let _ = self
                .config
                .iron_control
                .client
                .delete_proxy(&proxy_id)
                .await;
        }
        let mut failures = Vec::new();
        let deployment_name = iron_proxy_deployment_name(id);
        if let Err(err) = self
            .deployments()
            .delete(&deployment_name, &DeleteParams::default())
            .await
            && !is_not_found(&err)
        {
            failures.push(format!(
                "deployment {deployment_name}: {}",
                map_kube_error("delete iron-proxy deployment", err)
            ));
        }
        if let Err(err) = self.delete_iron_proxy_pods_for_sandbox(id).await {
            failures.push(format!("pods: {err}"));
        }
        let service_name = iron_proxy_service_name(id);
        if let Err(err) = self
            .services()
            .delete(&service_name, &DeleteParams::default())
            .await
            && !is_not_found(&err)
        {
            failures.push(format!(
                "service {service_name}: {}",
                map_kube_error("delete iron-proxy service", err)
            ));
        }
        for name in iron_proxy_policy_names(id) {
            if let Err(err) = self
                .network_policies()
                .delete(&name, &DeleteParams::default())
                .await
                && !is_not_found(&err)
            {
                failures.push(format!(
                    "network policy {name}: {}",
                    map_kube_error("delete iron-proxy network policy", err)
                ));
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(SandboxError::backend(format!(
                "failed to delete iron-proxy resources for {}: {}",
                id.as_str(),
                failures.join("; ")
            )))
        }
    }

    /// Delete iron-proxy resources that outlived their sandbox. A create,
    /// resume, or unwind that fails (or dies mid-flight) can leave them
    /// behind, and with the Sandbox CR gone no observed sandbox can ever
    /// reach them again. The sweep keys off the labels every proxy resource
    /// carries instead of an in-memory sandbox id. Returns how many of each
    /// class were deleted.
    pub(crate) async fn sweep_orphan_iron_proxy_resources(
        &self,
        grace: Duration,
    ) -> SandboxResult<BTreeMap<String, u32>> {
        let live_sandboxes = self
            .sandboxes()
            .list(&ListParams::default())
            .await
            .map_err(|err| map_kube_error("list sandboxes for orphan sweep", err))?
            .items
            .iter()
            .filter_map(|sandbox| sandbox.metadata.name.clone())
            .collect::<BTreeSet<String>>();
        let now = SystemTime::now();
        let mut reaped = BTreeMap::new();
        let proxy_selector = format!("{IRON_PROXY_LABEL}=true");
        let deployments = self
            .deployments()
            .list(&ListParams::default().labels(&proxy_selector))
            .await
            .map_err(|err| map_kube_error("list deployments for orphan sweep", err))?;
        let mut count = 0u32;
        for deployment in deployments.items {
            let metadata = &deployment.metadata;
            if !is_orphan_proxy_resource(metadata, &live_sandboxes, now, grace) {
                continue;
            }
            let name = metadata.name.clone().unwrap_or_default();
            match self
                .deployments()
                .delete(&name, &DeleteParams::default())
                .await
            {
                Ok(_) => {
                    count += 1;
                    tracing::info!(name, "deleted orphaned iron-proxy deployment");
                }
                Err(err) if is_not_found(&err) => {}
                Err(err) => {
                    tracing::warn!(
                        name,
                        error = %map_kube_error("delete orphaned deployment", err),
                        "failed to delete orphaned iron-proxy deployment"
                    );
                }
            }
        }
        reaped.insert("deployment".to_owned(), count);
        let pods = self
            .pods()
            .list(&ListParams::default().labels(&proxy_selector))
            .await
            .map_err(|err| map_kube_error("list pods for orphan sweep", err))?;
        let mut count = 0u32;
        for pod in pods.items {
            let metadata = &pod.metadata;
            if !is_orphan_proxy_resource(metadata, &live_sandboxes, now, grace) {
                continue;
            }
            let name = metadata.name.clone().unwrap_or_default();
            match self.pods().delete(&name, &DeleteParams::default()).await {
                Ok(_) => {
                    count += 1;
                    tracing::info!(name, "deleted orphaned iron-proxy pod");
                }
                Err(err) if is_not_found(&err) => {}
                Err(err) => {
                    tracing::warn!(
                        name,
                        error = %map_kube_error("delete orphaned pod", err),
                        "failed to delete orphaned iron-proxy pod"
                    );
                }
            }
        }
        reaped.insert("pod".to_owned(), count);
        let services = self
            .services()
            .list(&ListParams::default().labels(&proxy_selector))
            .await
            .map_err(|err| map_kube_error("list services for orphan sweep", err))?;
        let mut count = 0u32;
        for service in services.items {
            let metadata = &service.metadata;
            if !is_orphan_proxy_resource(metadata, &live_sandboxes, now, grace) {
                continue;
            }
            let name = metadata.name.clone().unwrap_or_default();
            match self
                .services()
                .delete(&name, &DeleteParams::default())
                .await
            {
                Ok(_) => {
                    count += 1;
                    tracing::info!(name, "deleted orphaned iron-proxy service");
                }
                Err(err) if is_not_found(&err) => {}
                Err(err) => {
                    tracing::warn!(
                        name,
                        error = %map_kube_error("delete orphaned service", err),
                        "failed to delete orphaned iron-proxy service"
                    );
                }
            }
        }
        reaped.insert("service".to_owned(), count);
        // The sandbox egress policy carries only the managed-by and
        // sandbox-id labels, so select on managed-by to reach both policies.
        let policies = self
            .network_policies()
            .list(&ListParams::default().labels(&format!("{MANAGED_BY_LABEL}={MANAGED_BY_VALUE}")))
            .await
            .map_err(|err| map_kube_error("list network policies for orphan sweep", err))?;
        let mut count = 0u32;
        for policy in policies.items {
            let metadata = &policy.metadata;
            if !is_orphan_proxy_resource(metadata, &live_sandboxes, now, grace) {
                continue;
            }
            let name = metadata.name.clone().unwrap_or_default();
            match self
                .network_policies()
                .delete(&name, &DeleteParams::default())
                .await
            {
                Ok(_) => {
                    count += 1;
                    tracing::info!(name, "deleted orphaned iron-proxy network policy");
                }
                Err(err) if is_not_found(&err) => {}
                Err(err) => {
                    tracing::warn!(
                        name,
                        error = %map_kube_error("delete orphaned network policy", err),
                        "failed to delete orphaned iron-proxy network policy"
                    );
                }
            }
        }
        reaped.insert("network_policy".to_owned(), count);
        Ok(reaped)
    }

    pub(crate) async fn assign_proxy_principal(
        &self,
        id: &SandboxId,
        principal_id: &str,
        requester_principal_id: Option<&str>,
        labels: &BTreeMap<String, String>,
    ) -> SandboxResult<()> {
        let iron_control = &self.config.iron_control;
        let mut proxy_id = self.proxy_id_for_sandbox(id).await?;
        if proxy_id.is_none() || !self.has_usable_iron_proxy_resources(id).await? {
            tracing::warn!(
                sandbox_id = id.as_str(),
                principal_id,
                "iron-proxy resources are missing or not running; recreating before assignment"
            );
            proxy_id = Some(
                self.recreate_iron_proxy_resources_for_principal(
                    id,
                    principal_id,
                    requester_principal_id,
                    labels,
                )
                .await?,
            );
        }
        let proxy_id = proxy_id.ok_or_else(|| {
            SandboxError::backend(format!(
                "iron-control proxy id for sandbox {} was not found after repair",
                id.as_str()
            ))
        })?;
        let proxy = iron_control
            .client
            .assign_proxy_principal(&proxy_id, principal_id, requester_principal_id, labels)
            .await
            .map_err(|err| SandboxError::backend_source("iron-control assign proxy", err))?;
        self.proxy_ids
            .lock()
            .await
            .insert(id.as_str().to_owned(), proxy.id);
        self.patch_iron_control_principal_annotation(id, principal_id, requester_principal_id)
            .await?;
        self.wait_for_proxy_principal_applied(id, principal_id)
            .await;
        Ok(())
    }

    pub(crate) async fn ensure_proxy_resources_for_principal(
        &self,
        id: &SandboxId,
        principal_id: &str,
        requester_principal_id: Option<&str>,
        labels: &BTreeMap<String, String>,
    ) -> SandboxResult<()> {
        if self.config.iron_proxy.is_none() {
            return Ok(());
        }
        if let Some(proxy_id) = self.live_iron_proxy_id(id).await? {
            let sandbox = self
                .sandboxes()
                .get(id.as_str())
                .await
                .map_err(|err| map_kube_error("get sandbox for proxy principal check", err))?;
            if proxy_binding_matches(
                sandbox.metadata.annotations.as_ref(),
                principal_id,
                requester_principal_id,
                labels,
            ) {
                return Ok(());
            }

            if labels.is_empty() {
                self.mark_proxy_binding_pending(id).await?;
            }
            let iron_control = &self.config.iron_control;
            iron_control
                .client
                .assign_proxy_principal(&proxy_id, principal_id, requester_principal_id, labels)
                .await
                .map_err(|err| SandboxError::backend_source("iron-control assign proxy", err))?;
            self.patch_iron_control_principal_annotation(id, principal_id, requester_principal_id)
                .await?;
            self.wait_for_proxy_principal_applied(id, principal_id)
                .await;
            return Ok(());
        }

        tracing::warn!(
            sandbox_id = id.as_str(),
            principal_id,
            "iron-proxy resources are missing or not running; recreating before reuse"
        );
        if labels.is_empty() {
            self.mark_proxy_binding_pending(id).await?;
        }
        self.recreate_iron_proxy_resources_for_principal(
            id,
            principal_id,
            requester_principal_id,
            labels,
        )
        .await?;
        self.patch_iron_control_principal_annotation(id, principal_id, requester_principal_id)
            .await?;
        Ok(())
    }

    async fn recreate_iron_proxy_resources_for_principal(
        &self,
        id: &SandboxId,
        principal_id: &str,
        requester_principal_id: Option<&str>,
        labels: &BTreeMap<String, String>,
    ) -> SandboxResult<String> {
        if self.config.iron_proxy.is_none() {
            return Err(SandboxError::Unsupported {
                backend: crate::BACKEND_NAME,
                operation: "assign_iron_control_proxy_principal",
            });
        }
        let sandbox = match self.sandboxes().get(id.as_str()).await {
            Ok(sandbox) => Some(sandbox),
            Err(err) if is_not_found(&err) => None,
            Err(err) => return Err(map_kube_error("get sandbox for iron-proxy repair", err)),
        };
        let pg = self.resolved_pg_for_recreation(sandbox.as_ref());
        let principal_id = principal_id.to_owned();
        let replace_placeholders = self.effective_replace_placeholders(&principal_id).await?;
        let observability_enabled = sandbox
            .as_ref()
            .map(sandbox_observability_enabled)
            .unwrap_or_else(|| {
                tracing::warn!(
                    sandbox_id = id.as_str(),
                    "sandbox CR missing during proxy repair; failing closed for observability network policy"
                );
                false
            });
        let resolved = self.resolved_iron_proxy_for_principal(
            id,
            principal_id,
            requester_principal_id.map(ToOwned::to_owned),
            labels.clone(),
            ResolvedIronProxyRuntime {
                pg,
                replace_placeholders,
                observability_enabled,
            },
        )?;
        self.create_iron_proxy_resources(id, Some(&resolved))
            .await?;
        if let Some(sandbox) = sandbox
            && let Err(error) = self.adopt_iron_proxy_resources(id, &sandbox).await
        {
            tracing::warn!(
                sandbox_id = id.as_str(),
                %error,
                "failed to set ownerReferences on recreated iron-proxy resources"
            );
        }
        self.proxy_ids
            .lock()
            .await
            .get(id.as_str())
            .cloned()
            .ok_or_else(|| {
                SandboxError::backend(format!(
                    "iron-control proxy id for sandbox {} was not recorded after repair",
                    id.as_str()
                ))
            })
    }

    /// Reuse the Postgres client credential already stored on an existing
    /// sandbox: recreating only its proxy does not update the sandbox pod spec.
    fn resolved_pg_for_recreation(
        &self,
        sandbox: Option<&crate::crd::Sandbox>,
    ) -> Option<ResolvedPg> {
        let fallback = self.resolved_pg()?;
        sandbox
            .and_then(|sandbox| {
                pg_from_sandbox_env(
                    sandbox,
                    &self.config.container_name,
                    &fallback.listen,
                    fallback.port,
                )
            })
            .or(Some(fallback))
    }

    /// Barrier between reassigning the proxy principal in iron-control and
    /// returning the claimed sandbox: the caller writes stdin (and the harness
    /// fires its first credentialed call) immediately after, so the proxy must
    /// be serving the claimed principal's config by then, not the warm
    /// bootstrap principal's empty one. Pokes the proxy to sync now and waits
    /// until it reports the principal applied; proxy images without the
    /// managed-mode management API fall back to a fixed delay. Never fails the
    /// claim: managed proxies fail closed until synced, so the worst case is a
    /// brief 503 window rather than a failed execution.
    async fn wait_for_proxy_principal_applied(&self, id: &SandboxId, principal_id: &str) {
        let started = Instant::now();
        match self
            .proxy_principal_ack(id, principal_id, REASSIGN_FRESH_SYNCS, "claim barrier")
            .await
        {
            Ok(ProxyAck::Applied) => {
                tracing::info!(
                    sandbox_id = id.as_str(),
                    principal_id,
                    barrier = "claim barrier",
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "iron-proxy acknowledged the claimed principal's config"
                );
            }
            Ok(ProxyAck::ManagementUnavailable) => {
                tracing::info!(
                    sandbox_id = id.as_str(),
                    "iron-proxy management API is unavailable (image without \
                     managed status support?); using the fixed reassign delay"
                );
                sleep(proxy_fallback_delay_remaining(started.elapsed())).await;
            }
            Ok(ProxyAck::TimedOut) => {
                // The ack timeout already waited longer than the fixed
                // fallback delay, so do not add another sleep here.
                tracing::warn!(
                    sandbox_id = id.as_str(),
                    principal_id,
                    "iron-proxy did not acknowledge the claimed principal's \
                     config before the deadline; proceeding (managed proxies \
                     fail closed until synced)"
                );
            }
            Err(error) => {
                tracing::warn!(
                    sandbox_id = id.as_str(),
                    %error,
                    "failed to check the iron-proxy management API for the \
                     claim barrier; using the fixed reassign delay"
                );
                sleep(proxy_fallback_delay_remaining(started.elapsed())).await;
            }
        }
    }

    /// Cold-created sandboxes do not go through the warm-pool claim barrier,
    /// but the harness can make credentialed calls immediately after create
    /// returns. Ask the proxy to report the requested principal's config before
    /// create returns. If the management API cannot prove readiness,
    /// fall back to the fixed delay instead of failing the sandbox create.
    async fn wait_for_cold_proxy_principal_applied(&self, id: &SandboxId, principal_id: &str) {
        let started = Instant::now();
        match self
            .proxy_principal_ack(
                id,
                principal_id,
                COLD_CREATE_FRESH_SYNCS,
                "cold create barrier",
            )
            .await
        {
            Ok(ProxyAck::Applied) => {
                tracing::info!(
                    sandbox_id = id.as_str(),
                    principal_id,
                    barrier = "cold create barrier",
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "iron-proxy acknowledged the claimed principal's config"
                );
            }
            Ok(ProxyAck::ManagementUnavailable) => {
                tracing::info!(
                    sandbox_id = id.as_str(),
                    "iron-proxy management API is unavailable (image without \
                     managed status support?); using the fixed cold-create delay"
                );
                sleep(proxy_fallback_delay_remaining(started.elapsed())).await;
            }
            Ok(ProxyAck::TimedOut) => {
                // The ack timeout already waited longer than the fixed
                // fallback delay, so do not add another sleep here.
                tracing::warn!(
                    sandbox_id = id.as_str(),
                    principal_id,
                    "iron-proxy did not acknowledge the cold-created principal's \
                     config before the deadline; proceeding (managed proxies \
                     fail closed until synced)"
                );
            }
            Err(error) => {
                tracing::warn!(
                    sandbox_id = id.as_str(),
                    %error,
                    "failed to check the iron-proxy management API for the \
                     cold create barrier; using the fixed cold-create delay"
                );
                sleep(proxy_fallback_delay_remaining(started.elapsed())).await;
            }
        }
    }

    async fn proxy_principal_ack(
        &self,
        id: &SandboxId,
        principal_id: &str,
        fresh_syncs: usize,
        barrier: &'static str,
    ) -> SandboxResult<ProxyAck> {
        let endpoint = match self.proxy_management_endpoint(id).await {
            Ok(Some(endpoint)) => endpoint,
            Ok(None) => {
                return Err(SandboxError::NotReady(format!(
                    "no running iron-proxy pod found for the {barrier}"
                )));
            }
            Err(error) => return Err(error),
        };
        let Ok(client) = reqwest::Client::builder()
            // Pod-IP call inside the cluster: never route via env-configured
            // HTTP proxies.
            .no_proxy()
            .connect_timeout(Duration::from_secs(1))
            .timeout(Duration::from_secs(2))
            .build()
        else {
            return Err(SandboxError::backend(
                "failed to build iron-proxy management client",
            ));
        };
        Ok(wait_for_proxy_ack(
            &client,
            &endpoint,
            principal_id,
            fresh_syncs,
            PROXY_ACK_TIMEOUT,
            PROXY_ACK_PROBE_WINDOW,
            PROXY_ACK_POLL_INTERVAL,
        )
        .await)
    }

    /// Locate the management API of the sandbox's running proxy pod. The
    /// address (pod IP + IRON_MANAGEMENT_LISTEN port) and bearer key are read
    /// back off the pod itself so the barrier always speaks to what the pod
    /// was actually given.
    async fn proxy_management_endpoint(
        &self,
        id: &SandboxId,
    ) -> SandboxResult<Option<ProxyManagementEndpoint>> {
        let params = ListParams::default().labels(&format!(
            "{IRON_PROXY_LABEL}=true,{SANDBOX_ID_LABEL}={}",
            id.as_str()
        ));
        let pods = self
            .pods()
            .list(&params)
            .await
            .map_err(|err| map_kube_error("list iron-proxy pods", err))?;
        let expected_proxy_id = self.proxy_ids.lock().await.get(id.as_str()).cloned();
        Ok(pods
            .items
            .iter()
            .find(|pod| {
                expected_proxy_id.as_deref().is_none_or(|expected| {
                    proxy_id_from_metadata(&pod.metadata).as_deref() == Some(expected)
                }) && pod_running(pod)
            })
            .and_then(proxy_management_endpoint_from_pod)
            .or_else(|| {
                pods.items
                    .iter()
                    .find_map(proxy_management_endpoint_from_pod)
            }))
    }

    async fn proxy_id_for_sandbox(&self, id: &SandboxId) -> SandboxResult<Option<String>> {
        if let Some(proxy_id) = self.proxy_ids.lock().await.get(id.as_str()).cloned() {
            return Ok(Some(proxy_id));
        }
        match self
            .deployments()
            .get(&iron_proxy_deployment_name(id))
            .await
        {
            Ok(deployment) => {
                if let Some(proxy_id) = proxy_id_from_metadata(&deployment.metadata) {
                    self.proxy_ids
                        .lock()
                        .await
                        .insert(id.as_str().to_owned(), proxy_id.clone());
                    return Ok(Some(proxy_id));
                }
            }
            Err(err) if is_not_found(&err) => {}
            Err(err) => return Err(map_kube_error("get iron-proxy deployment", err)),
        }
        let params = ListParams::default().labels(&format!(
            "{IRON_PROXY_LABEL}=true,{SANDBOX_ID_LABEL}={}",
            id.as_str()
        ));
        let pods = self
            .pods()
            .list(&params)
            .await
            .map_err(|err| map_kube_error("list iron-proxy pods", err))?;
        for pod in pods.items {
            if let Some(proxy_id) = proxy_id_from_metadata(&pod.metadata) {
                self.proxy_ids
                    .lock()
                    .await
                    .insert(id.as_str().to_owned(), proxy_id.clone());
                return Ok(Some(proxy_id));
            }
        }
        Ok(None)
    }

    /// The id of the proxy now serving the sandbox, read from the cluster
    /// rather than this replica's cache, which goes stale once another replica
    /// recreates the proxy, so a rebind always reaches the live proxy. The
    /// Deployment records the id; its running, ready, not terminating pod is
    /// the fallback. Waits for a replacement pod when the Deployment is
    /// recovering one. Refreshes the cache. `None` means the proxy needs repair.
    async fn live_iron_proxy_id(&self, id: &SandboxId) -> SandboxResult<Option<String>> {
        if !self.has_usable_iron_proxy_resources(id).await? {
            return Ok(None);
        }
        let recorded = match self
            .deployments()
            .get(&iron_proxy_deployment_name(id))
            .await
        {
            Ok(deployment) => proxy_id_from_metadata(&deployment.metadata),
            Err(err) if is_not_found(&err) => None,
            Err(err) => return Err(map_kube_error("get iron-proxy deployment", err)),
        };
        let proxy_id = match recorded {
            Some(proxy_id) => proxy_id,
            None => {
                let params = ListParams::default().labels(&format!(
                    "{IRON_PROXY_LABEL}=true,{SANDBOX_ID_LABEL}={}",
                    id.as_str()
                ));
                let pods = self
                    .pods()
                    .list(&params)
                    .await
                    .map_err(|err| map_kube_error("list iron-proxy pods", err))?;
                let Some(proxy_id) = live_proxy_id(&pods.items) else {
                    return Ok(None);
                };
                proxy_id
            }
        };
        self.proxy_ids
            .lock()
            .await
            .insert(id.as_str().to_owned(), proxy_id.clone());
        Ok(Some(proxy_id))
    }

    async fn has_usable_iron_proxy_resources(&self, id: &SandboxId) -> SandboxResult<bool> {
        let deployment = match self
            .deployments()
            .get(&iron_proxy_deployment_name(id))
            .await
        {
            Ok(deployment) => deployment,
            Err(err) if is_not_found(&err) => return Ok(false),
            Err(err) => return Err(map_kube_error("get iron-proxy deployment", err)),
        };
        if deployment.spec.replicas.unwrap_or(1) <= 0 {
            return Ok(false);
        }
        match self.services().get(&iron_proxy_service_name(id)).await {
            Ok(_) => {}
            Err(err) if is_not_found(&err) => return Ok(false),
            Err(err) => return Err(map_kube_error("get iron-proxy service", err)),
        }
        let ready_replicas = deployment
            .status
            .as_ref()
            .and_then(|status| status.ready_replicas)
            .unwrap_or(0);
        if ready_replicas <= 0 {
            // The Deployment exists and owns recovery (e.g. a node drain just
            // evicted its pod). Wait for a replacement pod to become ready
            // instead of tearing down and recreating the Deployment, while
            // avoiding blocking when a pod is already ready (e.g. during an
            // observability label rollout on a warm claim).
            self.wait_until_proxy_running(id).await?;
        }
        Ok(true)
    }

    /// Label a running sandbox's proxy Deployment and pods for observability.
    /// Patching the live pod applies the observability egress policy
    /// immediately; patching the Deployment's pod template ensures replacement
    /// pods after a node drain keep the label too. Missing resources are left
    /// to proxy repair, which rebuilds them from the sandbox's recorded label.
    pub(crate) async fn label_iron_proxy_for_observability(
        &self,
        id: &SandboxId,
    ) -> SandboxResult<()> {
        if self.config.iron_proxy.is_none() {
            return Ok(());
        }
        let deployment_name = iron_proxy_deployment_name(id);
        let deployment_patch = Patch::Merge(json!({
            "metadata": { "labels": { OBSERVABILITY_ENABLED_LABEL: "true" } },
            "spec": {
                "template": {
                    "metadata": { "labels": { OBSERVABILITY_ENABLED_LABEL: "true" } },
                },
            },
        }));
        match self
            .deployments()
            .patch(&deployment_name, &PatchParams::default(), &deployment_patch)
            .await
        {
            Ok(_) => {}
            Err(err) if is_not_found(&err) => {}
            Err(err) => {
                return Err(map_kube_error(
                    "label iron-proxy deployment for observability",
                    err,
                ));
            }
        }
        let params = ListParams::default().labels(&format!(
            "{IRON_PROXY_LABEL}=true,{SANDBOX_ID_LABEL}={}",
            id.as_str()
        ));
        let pods = self
            .pods()
            .list(&params)
            .await
            .map_err(|err| map_kube_error("list iron-proxy pods", err))?;
        let label_patch = Patch::Merge(json!({
            "metadata": { "labels": { OBSERVABILITY_ENABLED_LABEL: "true" } },
        }));
        for name in pods.items.into_iter().filter_map(|pod| pod.metadata.name) {
            match self
                .pods()
                .patch(&name, &PatchParams::default(), &label_patch)
                .await
            {
                Ok(_) => {}
                Err(err) if is_not_found(&err) => {}
                Err(err) => {
                    return Err(map_kube_error(
                        "label iron-proxy pod for observability",
                        err,
                    ));
                }
            }
        }
        Ok(())
    }

    async fn patch_iron_control_principal_annotation(
        &self,
        id: &SandboxId,
        principal_id: &str,
        requester_principal_id: Option<&str>,
    ) -> SandboxResult<()> {
        // A merge-patch null removes the requester annotation, so "no
        // requester" and "absent annotation" stay indistinguishable for the
        // binding comparison. It also clears any pending-rebind marker.
        let patch = Patch::Merge(json!({
            "metadata": {
                "annotations": {
                    crate::IRON_CONTROL_PRINCIPAL_ANNOTATION: principal_id,
                    crate::IRON_CONTROL_REQUESTER_ANNOTATION: requester_principal_id,
                    crate::IRON_CONTROL_BINDING_PENDING_ANNOTATION: null,
                },
            },
        }));
        self.sandboxes()
            .patch(id.as_str(), &PatchParams::default(), &patch)
            .await
            .map(|_| ())
            .map_err(|err| map_kube_error("patch sandbox iron-control principal", err))
    }

    /// Marks a proxy rebind as in flight before it touches the proxy. If the
    /// rebind then fails before its annotations are written, the marker stays
    /// and the next ensure reassigns instead of trusting stale annotations.
    /// Only label-less bindings need it: a binding with labels always
    /// reassigns, so it never trusts the annotations.
    async fn mark_proxy_binding_pending(&self, id: &SandboxId) -> SandboxResult<()> {
        let patch = Patch::Merge(json!({
            "metadata": {
                "annotations": {
                    crate::IRON_CONTROL_BINDING_PENDING_ANNOTATION: "true",
                },
            },
        }));
        self.sandboxes()
            .patch(id.as_str(), &PatchParams::default(), &patch)
            .await
            .map(|_| ())
            .map_err(|err| map_kube_error("mark sandbox proxy rebind pending", err))
    }

    fn deployments(&self) -> Api<Deployment> {
        Api::namespaced(self.client.clone(), &self.config.namespace)
    }

    fn services(&self) -> Api<Service> {
        Api::namespaced(self.client.clone(), &self.config.namespace)
    }

    fn network_policies(&self) -> Api<NetworkPolicy> {
        Api::namespaced(self.client.clone(), &self.config.namespace)
    }

    async fn delete_iron_proxy_pods_for_sandbox(&self, id: &SandboxId) -> SandboxResult<()> {
        let params = ListParams::default().labels(&format!(
            "{IRON_PROXY_LABEL}=true,{SANDBOX_ID_LABEL}={}",
            id.as_str()
        ));
        let pods = self
            .pods()
            .list(&params)
            .await
            .map_err(|err| map_kube_error("list iron-proxy pods", err))?;
        let mut failures = Vec::new();
        for pod in pods.items {
            let Some(name) = pod.metadata.name else {
                continue;
            };
            if let Err(err) = self.pods().delete(&name, &DeleteParams::default()).await
                && !is_not_found(&err)
            {
                failures.push(format!(
                    "{name}: {}",
                    map_kube_error("delete iron-proxy pod", err)
                ));
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(SandboxError::backend(format!(
                "failed to delete iron-proxy pods for {}: {}",
                id.as_str(),
                failures.join("; ")
            )))
        }
    }

    async fn wait_until_proxy_running(&self, id: &SandboxId) -> SandboxResult<()> {
        let deployment_name = iron_proxy_deployment_name(id);
        let deadline = Instant::now() + self.config.ready_timeout;
        loop {
            match self.deployments().get(&deployment_name).await {
                Ok(deployment) if deployment_ready(&deployment) => return Ok(()),
                Ok(deployment) if Instant::now() >= deadline => {
                    let ready = deployment
                        .status
                        .as_ref()
                        .and_then(|status| status.ready_replicas)
                        .unwrap_or(0);
                    let unavailable = deployment
                        .status
                        .as_ref()
                        .and_then(|status| status.unavailable_replicas)
                        .unwrap_or(0);
                    return Err(SandboxError::NotReady(format!(
                        "iron-proxy deployment {deployment_name} did not become ready before timeout (ready_replicas={ready}, unavailable_replicas={unavailable})"
                    )));
                }
                Ok(_) => sleep(Duration::from_millis(500)).await,
                Err(err) if is_not_found(&err) && Instant::now() < deadline => {
                    sleep(Duration::from_millis(500)).await;
                }
                Err(err) if is_not_found(&err) => {
                    return Err(SandboxError::NotReady(format!(
                        "iron-proxy deployment {deployment_name} was not created before timeout"
                    )));
                }
                Err(err) => return Err(map_kube_error("wait iron-proxy deployment", err)),
            }
        }
    }
}

/// Address + bearer key of a managed proxy's management API.
struct ProxyManagementEndpoint {
    base_url: String,
    api_key: String,
}

/// Applied control-plane state served by the proxy's `GET /v1/status`.
/// iron-proxy stamps `last_sync_at` with its own clock after applying a sync.
#[derive(serde::Deserialize)]
struct ProxyManagedStatus {
    #[serde(default)]
    principal_id: String,
    #[serde(default)]
    synced_once: bool,
    #[serde(default)]
    last_sync_at: Option<String>,
}

#[derive(Debug, Eq, PartialEq)]
enum ProxyAck {
    /// The proxy reports the expected principal's config as applied.
    Applied,
    /// The management API never answered within the probe window (proxy image
    /// without managed-mode management support, or listener disabled).
    ManagementUnavailable,
    /// The management API answered but the expected principal's config was
    /// not applied before the deadline.
    TimedOut,
}

fn proxy_fallback_delay_remaining(elapsed: Duration) -> Duration {
    PROXY_REASSIGN_FALLBACK_DELAY.saturating_sub(elapsed)
}

/// Poll the proxy's management API until it reports `principal_id`'s config
/// applied by at least `fresh_syncs` syncs completed after the first status
/// read, poking an immediate sync for each. `probe_window` bounds how long an
/// entirely-unresponsive management API is probed before concluding the image
/// predates managed status support; any successful response within the window
/// commits to waiting out the full `ack_timeout`.
async fn wait_for_proxy_ack(
    client: &reqwest::Client,
    endpoint: &ProxyManagementEndpoint,
    principal_id: &str,
    fresh_syncs: usize,
    ack_timeout: Duration,
    probe_window: Duration,
    poll_interval: Duration,
) -> ProxyAck {
    let started = Instant::now();
    let mut management_confirmed = false;
    // The last sync seen; `None` until the first status read.
    let mut last_sync: Option<Option<String>> = None;
    let mut syncs_seen = 0;
    let mut poke_pending = true;
    loop {
        let status = client
            .get(format!("{}/v1/status", endpoint.base_url))
            .bearer_auth(&endpoint.api_key)
            .send()
            .await;
        if let Ok(response) = status
            && response.status().is_success()
        {
            management_confirmed = true;
            if let Ok(status) = response.json::<ProxyManagedStatus>().await {
                match &last_sync {
                    None => last_sync = Some(status.last_sync_at.clone()),
                    Some(previous) if *previous != status.last_sync_at => {
                        syncs_seen += 1;
                        last_sync = Some(status.last_sync_at.clone());
                        poke_pending = true;
                    }
                    Some(_) => {}
                }
                if syncs_seen >= fresh_syncs
                    && status.synced_once
                    && status.principal_id == principal_id
                {
                    return ProxyAck::Applied;
                }
            }
        }
        // Poke an immediate out-of-band sync so the barrier does not ride the
        // proxy's poll cadence; retried until it lands (the status poll still
        // converges without it, just slower).
        if poke_pending && last_sync.is_some() {
            poke_pending = !matches!(
                client
                    .post(format!("{}/v1/sync", endpoint.base_url))
                    .bearer_auth(&endpoint.api_key)
                    .send()
                    .await,
                Ok(response) if response.status().is_success()
            );
        }
        let elapsed = started.elapsed();
        if !management_confirmed && elapsed >= probe_window {
            return ProxyAck::ManagementUnavailable;
        }
        if elapsed >= ack_timeout {
            return ProxyAck::TimedOut;
        }
        sleep(poll_interval).await;
    }
}

/// The management endpoint advertised by a running proxy pod: pod IP plus the
/// IRON_MANAGEMENT_LISTEN port and IRON_MANAGEMENT_API_KEY from the pod's
/// env (so env overrides are respected). `None` for pods that are not
/// running or predate the management env wiring.
fn proxy_management_endpoint_from_pod(pod: &Pod) -> Option<ProxyManagementEndpoint> {
    // A pod being deleted may still report Ready while its replacement starts;
    // the barrier must wait on the proxy that will serve.
    if pod.metadata.deletion_timestamp.is_some() || !pod_running(pod) {
        return None;
    }
    let pod_ip = pod.status.as_ref()?.pod_ip.as_deref()?;
    let env = pod
        .spec
        .as_ref()?
        .containers
        .iter()
        .find(|container| container.name == "iron-proxy")?
        .env
        .as_ref()?;
    let env_value = |name: &str| {
        env.iter()
            .find(|env| env.name == name)
            .and_then(|env| env.value.as_deref())
    };
    let api_key = env_value("IRON_MANAGEMENT_API_KEY")?.to_owned();
    let port = env_value("IRON_MANAGEMENT_LISTEN")
        .and_then(listen_port)
        .unwrap_or(PROXY_MANAGEMENT_PORT);
    let host = if pod_ip.contains(':') {
        format!("[{pod_ip}]")
    } else {
        pod_ip.to_owned()
    };
    Some(ProxyManagementEndpoint {
        base_url: format!("http://{host}:{port}"),
        api_key,
    })
}

/// Port of a `[host]:port` listen address (`":9092"`, `"0.0.0.0:9092"`).
fn listen_port(listen: &str) -> Option<u16> {
    listen.rsplit_once(':')?.1.parse().ok()
}

fn new_proxy_management_api_key() -> String {
    format!("mgmt-{}", uuid::Uuid::new_v4().simple())
}

pub(crate) fn apply_proxy_env(spec: &mut SandboxSpec, resolved: &ResolvedIronProxy) {
    if let Some(ssh) = &resolved.ssh {
        set_env(
            spec,
            "CENTAUR_SSH",
            &ssh.sandbox(&resolved.proxy_host).to_string(),
        );
    }
    let mut no_proxy_extra = current_env_values(spec, ["NO_PROXY", "no_proxy"]);
    // The harness exports OTLP traces (usage/cost spans) straight to the
    // collector; routing them through iron-proxy fails (plain-HTTP forwards
    // are rejected), so the endpoint host always bypasses the proxy.
    no_proxy_extra.extend(otlp_endpoint_hosts(spec));
    for (name, value) in proxy_env(&resolved.proxy_host, resolved.proxy_port, &no_proxy_extra) {
        set_env(spec, &name, &value);
    }
    // Operator-granted replace placeholders: the sandbox sends the proxy_value
    // and iron-proxy swaps in the real secret. set_missing so infra placeholders
    // (already on the spec from the known set) win.
    for (name, value) in &resolved.replace_placeholders {
        set_missing_env(spec, name, value);
    }
    // The sandbox always gets one local Postgres base DSN. Tools choose the
    // database name they connect to; iron-proxy routes that database to the
    // assigned principal's effective pg_dsn secret.
    if let Some(pg) = &resolved.pg {
        let value = format!(
            "postgresql://{}:{}@{}:{}",
            pg.user, pg.password, resolved.proxy_host, pg.port,
        );
        set_missing_env(spec, CENTAUR_POSTGRES_DSN_ENV, &value);
    }
    if !resolved.console_url.is_empty() {
        set_missing_env(spec, CENTAUR_CONSOLE_URL_ENV, &resolved.console_url);
    }
}

pub(crate) fn sandbox_ca_volume_mount_json() -> Value {
    json!({
        "name": "firewall-ca",
        "mountPath": FIREWALL_CA_MOUNT_PATH,
        "readOnly": true,
    })
}

pub(crate) fn sandbox_ca_volume_json(iron_proxy: &IronProxyConfig) -> Value {
    json!({
        "name": "firewall-ca",
        "secret": {
            "secretName": iron_proxy.ca_cert_secret_name,
            "items": [{"key": iron_proxy.ca_cert_secret_key, "path": CA_CERT_FILE}],
        },
    })
}

/// Pod-scheduling knobs copied from [`AgentSandboxConfig`] onto each proxy
/// pod so it lands under the same constraints as its sandbox.
struct ProxyPodScheduling<'a> {
    /// Operator annotations (e.g. `karpenter.sh/do-not-disrupt`) shared with
    /// the sandbox pod, so the proxy survives a node drain alongside the
    /// sandbox it serves instead of being evicted out from under it.
    annotations: &'a BTreeMap<String, String>,
    node_selector: &'a BTreeMap<String, String>,
    tolerations: &'a [k8s_openapi::api::core::v1::Toleration],
    runtime_class_name: Option<&'a str>,
    priority_class_name: Option<&'a str>,
}

fn build_iron_proxy_deployment(
    id: &SandboxId,
    iron_proxy: &IronProxyConfig,
    resolved: &ResolvedIronProxy,
    sync: &ProxySyncEnv,
    scheduling: ProxyPodScheduling<'_>,
) -> Deployment {
    // Start from the operator annotations, then insert the proxy binding
    // annotations last so they always win over any operator key collision.
    let mut pod_annotations = scheduling.annotations.clone();
    pod_annotations.insert(
        IRON_CONTROL_PROXY_ID_ANNOTATION.to_owned(),
        sync.proxy_id.clone(),
    );
    pod_annotations.insert(
        crate::IRON_CONTROL_PRINCIPAL_ANNOTATION.to_owned(),
        resolved.principal_id.clone(),
    );
    let deployment_annotations = BTreeMap::from([
        (
            IRON_CONTROL_PROXY_ID_ANNOTATION.to_owned(),
            sync.proxy_id.clone(),
        ),
        (
            crate::IRON_CONTROL_PRINCIPAL_ANNOTATION.to_owned(),
            resolved.principal_id.clone(),
        ),
    ]);
    let runtime_class = scheduling
        .runtime_class_name
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    let priority_class = scheduling
        .priority_class_name
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    // Selector omits the observability label so it stays immutable when
    // observability is granted to a warm sandbox after create.
    let selector_labels = iron_proxy_labels(id, false);
    let pod_labels = iron_proxy_labels(id, resolved.observability_enabled);
    Deployment {
        metadata: object_meta_with_annotations(
            iron_proxy_deployment_name(id),
            pod_labels.clone(),
            deployment_annotations,
        ),
        spec: DeploymentSpec {
            replicas: Some(1),
            // Keep no stale ReplicaSets around if the template is ever patched
            // (for example when enabling observability on a warm sandbox).
            revision_history_limit: Some(0),
            selector: label_selector(selector_labels),
            template: PodTemplateSpec {
                metadata: Some(ObjectMeta {
                    labels: Some(pod_labels),
                    annotations: Some(pod_annotations),
                    ..Default::default()
                }),
                spec: Some(PodSpec {
                    automount_service_account_token: Some(false),
                    // Deployment pods require Always; kubelet restarts crashed
                    // or OOM-killed containers in place, and the Deployment's
                    // ReplicaSet recreates the pod on another node if its node
                    // is drained or lost.
                    restart_policy: Some("Always".to_owned()),
                    containers: vec![iron_proxy_container(iron_proxy, resolved, sync)],
                    volumes: Some(iron_proxy_volumes(iron_proxy)),
                    // Co-locate the per-sandbox proxy with its sandbox: it scales 1:1
                    // with sandboxes and processes untrusted traffic, so it must share
                    // the same node pool / RuntimeClass (e.g. gVisor) constraints.
                    node_selector: (!scheduling.node_selector.is_empty())
                        .then(|| scheduling.node_selector.clone()),
                    tolerations: (!scheduling.tolerations.is_empty())
                        .then(|| scheduling.tolerations.to_vec()),
                    runtime_class_name: runtime_class,
                    priority_class_name: priority_class,
                    ..Default::default()
                }),
            },
            ..Default::default()
        },
        ..Default::default()
    }
}

fn iron_proxy_container(
    iron_proxy: &IronProxyConfig,
    resolved: &ResolvedIronProxy,
    sync: &ProxySyncEnv,
) -> Container {
    Container {
        name: "iron-proxy".to_owned(),
        image: Some(iron_proxy.image.clone()),
        image_pull_policy: iron_proxy.image_pull_policy.clone(),
        env: Some(iron_proxy_env_vars(iron_proxy, resolved, sync)),
        env_from: iron_proxy_env_from(iron_proxy),
        resources: iron_proxy.resources.as_ref().and_then(container_resources),
        ports: Some(container_ports(resolved)),
        // Probe every second so cold creates see readiness as soon as the
        // proxy is up (a 5s period added ~4s per create). The threshold keeps
        // the same 150s failure tolerance.
        readiness_probe: Some(health_probe(Some(1), Some(150))),
        liveness_probe: Some(health_probe(None, None)),
        security_context: Some(SecurityContext {
            allow_privilege_escalation: Some(false),
            capabilities: Some(Capabilities {
                drop: Some(vec!["ALL".to_owned()]),
                ..Default::default()
            }),
            seccomp_profile: Some(k8s_openapi::api::core::v1::SeccompProfile {
                type_: "RuntimeDefault".to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        }),
        volume_mounts: Some(vec![
            // Writable config dir for the entrypoint's CA copy; no proxy.yaml
            // is rendered in managed mode.
            volume_mount("iron-proxy-config", "/etc/iron-proxy", false),
            volume_mount("iron-proxy-certs", "/certs", false),
            volume_mount("iron-proxy-ca", "/etc/iron-proxy-ca", true),
        ]),
        // Use the image entrypoint directly: it loads the CA and, with
        // IRON_CONTROL_PLANE_URL set, runs iron-proxy with no local config.
        ..Default::default()
    }
}

fn container_resources(resources: &ResourceRequirements) -> Option<K8sResourceRequirements> {
    (!resources.is_empty()).then(|| K8sResourceRequirements {
        claims: (!resources.claims.is_empty()).then(|| {
            resources
                .claims
                .iter()
                .map(|claim| K8sResourceClaim {
                    name: claim.name.clone(),
                    request: claim.request.clone(),
                })
                .collect()
        }),
        limits: (!resources.limits.is_empty()).then(|| {
            resources
                .limits
                .iter()
                .map(|(name, quantity)| (name.clone(), Quantity(quantity.clone())))
                .collect()
        }),
        requests: (!resources.requests.is_empty()).then(|| {
            resources
                .requests
                .iter()
                .map(|(name, quantity)| (name.clone(), Quantity(quantity.clone())))
                .collect()
        }),
    })
}

fn iron_proxy_env_vars(
    iron_proxy: &IronProxyConfig,
    resolved: &ResolvedIronProxy,
    sync: &ProxySyncEnv,
) -> Vec<K8sEnvVar> {
    let mut env = BTreeMap::new();
    env.insert(
        "IRON_MANAGEMENT_API_KEY".to_owned(),
        env_var("IRON_MANAGEMENT_API_KEY", &resolved.management_api_key),
    );
    // Start the managed-mode management API (/v1/status, /v1/sync) so the
    // claim-time principal barrier can verify the applied config. Older proxy
    // images ignore this env and simply never listen; the barrier falls back
    // to a fixed delay.
    env.insert(
        "IRON_MANAGEMENT_LISTEN".to_owned(),
        env_var(
            "IRON_MANAGEMENT_LISTEN",
            &format!(":{PROXY_MANAGEMENT_PORT}"),
        ),
    );
    // iron-proxy pulls its effective config (allowlist, secrets, management)
    // from proxy-sync using this token; no local config file is rendered.
    // The binary reads the sync base URL from IRON_CONTROL_PLANE_URL
    // (distinct from api-rs's own IRON_CONTROL_URL admin-client var); a wrong
    // name makes it fall back to its built-in default endpoint.
    env.insert(
        "IRON_CONTROL_PLANE_URL".to_owned(),
        env_var("IRON_CONTROL_PLANE_URL", &sync.control_url),
    );
    env.insert(
        "IRON_PROXY_TOKEN".to_owned(),
        env_var("IRON_PROXY_TOKEN", &sync.token),
    );
    // The local listen/TLS settings the control plane does not own, passed as
    // env instead of a config file. CA paths match the entrypoint's CA copy.
    for (name, value) in [
        ("IRON_PROXY_TUNNEL_LISTEN", format!(":{PROXY_TUNNEL_PORT}")),
        (
            "IRON_PROXY_UPSTREAM_RESPONSE_HEADER_TIMEOUT",
            PROXY_UPSTREAM_RESPONSE_HEADER_TIMEOUT.to_owned(),
        ),
        ("IRON_DNS_LISTEN", PROXY_DNS_LISTEN.to_owned()),
        ("IRON_DNS_PROXY_IP", PROXY_DNS_PROXY_IP.to_owned()),
        ("IRON_TLS_MODE", PROXY_TLS_MODE.to_owned()),
        ("IRON_TLS_CA_CERT", PROXY_TLS_CA_CERT_PATH.to_owned()),
        ("IRON_TLS_CA_KEY", PROXY_TLS_CA_KEY_PATH.to_owned()),
        ("IRON_LOG_LEVEL", PROXY_LOG_LEVEL.to_owned()),
    ] {
        env.insert(name.to_owned(), env_var(name, &value));
    }
    if !iron_proxy.upstream_deny_cidrs.is_empty() {
        env.insert(
            PROXY_UPSTREAM_DENY_CIDRS_ENV.to_owned(),
            env_var(
                PROXY_UPSTREAM_DENY_CIDRS_ENV,
                &iron_proxy.upstream_deny_cidrs.join(","),
            ),
        );
    }
    for (name, value) in &iron_proxy.extra_env {
        env.insert(name.clone(), env_var(name, value));
    }
    // Single-listener Postgres local config. The control plane owns every
    // upstream DSN + role (the pg_dsn secrets) and multiplexes them through this
    // one listener; api-rs only supplies the bind address and the shared client
    // credential the sandbox presents.
    if let Some(pg) = &resolved.pg {
        for (name, value) in [
            (PG_LISTEN_ENV, pg.listen.as_str()),
            (PG_CLIENT_USER_ENV, pg.user.as_str()),
            (PG_CLIENT_PASSWORD_ENV, pg.password.as_str()),
        ] {
            env.insert(name.to_owned(), env_var(name, value));
        }
    }
    if let Some(ssh) = &resolved.ssh {
        env.insert(
            "IRON_SSH_CONFIG_JSON".into(),
            env_var(
                "IRON_SSH_CONFIG_JSON",
                &ssh.proxy(&sync.control_url).to_string(),
            ),
        );
    }
    env.into_values().collect()
}

fn iron_proxy_env_from(iron_proxy: &IronProxyConfig) -> Option<Vec<EnvFromSource>> {
    (!iron_proxy.env_from_secret_names.is_empty()).then(|| {
        iron_proxy
            .env_from_secret_names
            .iter()
            .map(|name| EnvFromSource {
                secret_ref: Some(SecretEnvSource {
                    name: name.clone(),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .collect()
    })
}

fn iron_proxy_volumes(iron_proxy: &IronProxyConfig) -> Vec<Volume> {
    vec![
        empty_dir_volume("iron-proxy-config"),
        empty_dir_volume("iron-proxy-certs"),
        Volume {
            name: "iron-proxy-ca".to_owned(),
            projected: Some(ProjectedVolumeSource {
                sources: Some(vec![
                    secret_file_projection(
                        &iron_proxy.ca_cert_secret_name,
                        &iron_proxy.ca_cert_secret_key,
                        CA_CERT_FILE,
                    ),
                    secret_file_projection(
                        &iron_proxy.ca_key_secret_name,
                        &iron_proxy.ca_key_secret_key,
                        CA_KEY_FILE,
                    ),
                ]),
                ..Default::default()
            }),
            ..Default::default()
        },
    ]
}

fn secret_file_projection(secret_name: &str, key: &str, path: &str) -> VolumeProjection {
    VolumeProjection {
        secret: Some(SecretProjection {
            name: secret_name.to_owned(),
            items: Some(vec![KeyToPath {
                key: key.to_owned(),
                path: path.to_owned(),
                mode: None,
                user: None,
            }]),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn build_iron_proxy_service(id: &SandboxId, resolved: &ResolvedIronProxy) -> Service {
    let mut ports = vec![service_port("proxy", resolved.proxy_port)];
    if resolved.ssh.is_some() {
        ports.push(service_port("ssh", 2222));
    }
    if let Some(pg) = &resolved.pg {
        ports.push(service_port("pg", pg.port));
    }
    Service {
        metadata: object_meta(
            iron_proxy_service_name(id),
            iron_proxy_labels(id, resolved.observability_enabled),
        ),
        spec: Some(ServiceSpec {
            selector: Some(iron_proxy_labels(id, resolved.observability_enabled)),
            ports: Some(ports),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn build_iron_proxy_network_policies(
    id: &SandboxId,
    resolved: &ResolvedIronProxy,
    iron_proxy: &IronProxyConfig,
    control_targets: &[ControlPlaneEgressTarget],
    otlp_egress: Option<&OtlpEgressTarget>,
) -> Vec<NetworkPolicy> {
    // Selectors omit the observability label so they match the proxy pod
    // whether or not it has observability.
    let proxy_labels = iron_proxy_labels(id, false);
    let sandbox_to_proxy_ports = sandbox_to_proxy_ports(resolved);
    let sandbox_egress = vec![
        egress_to(
            vec![pod_peer(proxy_labels.clone())],
            sandbox_to_proxy_ports.clone(),
        ),
        dns_egress_rule(),
    ];
    vec![
        NetworkPolicy {
            metadata: object_meta(
                iron_proxy_sandbox_egress_policy_name(id),
                sandbox_labels(id),
            ),
            spec: Some(NetworkPolicySpec {
                pod_selector: Some(label_selector(sandbox_labels(id))),
                policy_types: Some(vec!["Egress".to_owned()]),
                egress: Some(sandbox_egress),
                ..Default::default()
            }),
        },
        NetworkPolicy {
            metadata: object_meta(iron_proxy_policy_name(id), proxy_labels.clone()),
            spec: Some(NetworkPolicySpec {
                pod_selector: Some(label_selector(proxy_labels.clone())),
                policy_types: Some(vec!["Ingress".to_owned(), "Egress".to_owned()]),
                ingress: Some(vec![
                    NetworkPolicyIngressRule {
                        from: Some(vec![pod_peer(sandbox_labels(id))]),
                        ports: Some(sandbox_to_proxy_ports),
                    },
                    // api-rs -> proxy management API, for the claim-time
                    // principal barrier (POST /v1/sync + GET /v1/status).
                    NetworkPolicyIngressRule {
                        from: Some(vec![pod_peer(iron_proxy.api_pod_labels.clone())]),
                        ports: Some(vec![network_port(PROXY_MANAGEMENT_PORT)]),
                    },
                ]),
                egress: Some(proxy_egress_rules(iron_proxy, control_targets)),
            }),
        },
        // Applies only once the proxy pod carries the observability label,
        // so granting observability to a running sandbox is a relabel.
        NetworkPolicy {
            metadata: object_meta(iron_proxy_observability_policy_name(id), proxy_labels),
            spec: Some(NetworkPolicySpec {
                pod_selector: Some(label_selector(iron_proxy_labels(id, true))),
                policy_types: Some(vec!["Egress".to_owned()]),
                egress: Some(observability_egress_rules(iron_proxy, otlp_egress)),
                ..Default::default()
            }),
        },
    ]
}

fn sandbox_to_proxy_ports(resolved: &ResolvedIronProxy) -> Vec<NetworkPolicyPort> {
    std::iter::once(network_port(resolved.proxy_port))
        .chain(resolved.pg.as_ref().map(|pg| network_port(pg.port)))
        .chain(resolved.ssh.as_ref().map(|_| network_port(2222)))
        .collect()
}

fn proxy_egress_rules(
    iron_proxy: &IronProxyConfig,
    control_targets: &[ControlPlaneEgressTarget],
) -> Vec<NetworkPolicyEgressRule> {
    // Console and proxy-sync can use different pods and ports. Allow both
    // explicitly; public upstream rules exclude private/cluster CIDRs.
    let upstream_ports = vec![network_port(443), network_port(5432)];
    let mut rules = vec![dns_egress_rule()];
    for target in control_targets {
        rules.push(egress_to(
            vec![target.peer.clone()],
            vec![network_port(target.port)],
        ));
    }
    rules.push(egress_to(vec![public_ipv4_peer()], upstream_ports));
    if !iron_proxy.database_cidrs.is_empty() {
        rules.push(egress_to(
            iron_proxy
                .database_cidrs
                .iter()
                .map(|cidr| ip_block_peer(cidr))
                .collect(),
            vec![network_port(iron_proxy.database_port)],
        ));
    }
    if !iron_proxy.database_pod_labels.is_empty() {
        let labels = iron_proxy.database_pod_labels.clone();
        let peer = match iron_proxy.database_namespace.as_deref() {
            Some(namespace) => namespace_pod_peer(namespace, labels),
            None => pod_peer(labels),
        };
        rules.push(egress_to(
            vec![peer],
            vec![network_port(iron_proxy.database_port)],
        ));
    }
    if matches!(
        iron_proxy.source_policy.kind,
        SourceKind::OnePasswordConnect
    ) {
        rules.push(egress_to(
            vec![pod_peer(BTreeMap::from([(
                "app".to_owned(),
                iron_proxy.op_connect_app_name.clone(),
            )]))],
            vec![network_port(iron_proxy.op_connect_port)],
        ));
    }
    rules
}

fn observability_egress_rules(
    iron_proxy: &IronProxyConfig,
    otlp_egress: Option<&OtlpEgressTarget>,
) -> Vec<NetworkPolicyEgressRule> {
    let mut rules = vec![egress_to(
        vec![pod_peer(iron_proxy.api_pod_labels.clone())],
        vec![network_port(8000), network_port(8080)],
    )];
    if let Some(target) = otlp_egress {
        rules.push(egress_to(
            vec![namespace_peer(&target.namespace)],
            vec![network_port(target.port)],
        ));
    }
    rules
}

fn dns_egress_rule() -> NetworkPolicyEgressRule {
    egress_to(
        vec![namespace_peer("kube-system")],
        vec![udp_port(53), network_port(53)],
    )
}

fn namespace_peer(namespace: &str) -> NetworkPolicyPeer {
    NetworkPolicyPeer {
        namespace_selector: Some(label_selector(BTreeMap::from([(
            "kubernetes.io/metadata.name".to_owned(),
            namespace.to_owned(),
        )]))),
        ..Default::default()
    }
}

fn namespace_pod_peer(namespace: &str, labels: BTreeMap<String, String>) -> NetworkPolicyPeer {
    NetworkPolicyPeer {
        namespace_selector: Some(label_selector(BTreeMap::from([(
            "kubernetes.io/metadata.name".to_owned(),
            namespace.to_owned(),
        )]))),
        pod_selector: Some(label_selector(labels)),
        ..Default::default()
    }
}

fn ip_block_peer(cidr: &str) -> NetworkPolicyPeer {
    NetworkPolicyPeer {
        ip_block: Some(IPBlock {
            cidr: cidr.to_owned(),
            except: None,
        }),
        ..Default::default()
    }
}

fn public_ipv4_peer() -> NetworkPolicyPeer {
    NetworkPolicyPeer {
        ip_block: Some(IPBlock {
            cidr: "0.0.0.0/0".to_owned(),
            except: Some(vec![
                "0.0.0.0/8".to_owned(),
                "10.0.0.0/8".to_owned(),
                "100.64.0.0/10".to_owned(),
                "127.0.0.0/8".to_owned(),
                "169.254.0.0/16".to_owned(),
                "172.16.0.0/12".to_owned(),
                "192.0.0.0/24".to_owned(),
                "192.0.2.0/24".to_owned(),
                "192.168.0.0/16".to_owned(),
                "198.18.0.0/15".to_owned(),
                "198.51.100.0/24".to_owned(),
                "203.0.113.0/24".to_owned(),
                "224.0.0.0/4".to_owned(),
                "240.0.0.0/4".to_owned(),
            ]),
        }),
        ..Default::default()
    }
}

fn control_plane_egress_target(
    control_url: &str,
    default_namespace: &str,
    control_plane_pod_labels: BTreeMap<String, String>,
) -> ControlPlaneEgressTarget {
    ControlPlaneEgressTarget {
        peer: namespace_pod_peer(default_namespace, control_plane_pod_labels),
        port: url_port(control_url).unwrap_or(443),
    }
}

fn proxy_env(
    proxy_host: &str,
    proxy_port: u16,
    no_proxy_extra: &[String],
) -> BTreeMap<String, String> {
    let proxy_url = format!("http://{proxy_host}:{proxy_port}");
    let no_proxy = no_proxy_value(proxy_host, no_proxy_extra);
    BTreeMap::from([
        ("FIREWALL_HOST".to_owned(), proxy_host.to_owned()),
        ("FIREWALL_PROXY_PORT".to_owned(), proxy_port.to_string()),
        ("HTTP_PROXY".to_owned(), proxy_url.clone()),
        ("HTTPS_PROXY".to_owned(), proxy_url.clone()),
        ("http_proxy".to_owned(), proxy_url.clone()),
        ("https_proxy".to_owned(), proxy_url),
        ("NO_PROXY".to_owned(), no_proxy.clone()),
        ("no_proxy".to_owned(), no_proxy),
        (
            "NODE_EXTRA_CA_CERTS".to_owned(),
            FIREWALL_CA_CERT_PATH.to_owned(),
        ),
        (
            "REQUESTS_CA_BUNDLE".to_owned(),
            FIREWALL_CA_CERT_PATH.to_owned(),
        ),
        (
            "CURL_CA_BUNDLE".to_owned(),
            FIREWALL_CA_CERT_PATH.to_owned(),
        ),
        ("SSL_CERT_FILE".to_owned(), FIREWALL_CA_CERT_PATH.to_owned()),
        (
            "GIT_SSL_CAINFO".to_owned(),
            FIREWALL_CA_CERT_PATH.to_owned(),
        ),
    ])
}

fn no_proxy_value(proxy_host: &str, extra_values: &[String]) -> String {
    let mut hosts = BTreeSet::<String>::from([
        "localhost".to_owned(),
        "127.0.0.1".to_owned(),
        "::1".to_owned(),
        proxy_host.to_owned(),
        "victoriametrics".to_owned(),
        "victorialogs".to_owned(),
    ]);
    for value in extra_values {
        hosts.extend(
            value
                .split(',')
                .map(str::trim)
                .filter(|host| !host.is_empty())
                .map(ToOwned::to_owned),
        );
    }
    hosts.into_iter().collect::<Vec<_>>().join(",")
}

fn set_missing_env(spec: &mut SandboxSpec, name: &str, value: &str) {
    if env_value(spec, name).is_none() {
        set_env(spec, name, value);
    }
}

fn set_env(spec: &mut SandboxSpec, name: &str, value: &str) {
    if let Some(env) = spec.env.iter_mut().find(|env| env.name == name) {
        env.value = value.to_owned();
    } else {
        spec.env
            .push(centaur_sandbox_core::EnvVar::new(name, value));
    }
}

fn env_value(spec: &SandboxSpec, name: &str) -> Option<String> {
    spec.env
        .iter()
        .find(|env| env.name == name)
        .map(|env| env.value.clone())
}

fn pg_from_sandbox_env(
    sandbox: &crate::crd::Sandbox,
    container_name: &str,
    listen: &str,
    port: u16,
) -> Option<ResolvedPg> {
    let container = sandbox
        .spec
        .pod_template
        .spec
        .containers
        .iter()
        .find(|container| container.name == container_name)
        .or_else(|| sandbox.spec.pod_template.spec.containers.first())?;
    let dsn = container
        .env
        .as_ref()?
        .iter()
        .find(|env| env.name == CENTAUR_POSTGRES_DSN_ENV)
        .and_then(|env| env.value.as_deref())?;
    pg_from_sandbox_dsn(dsn, listen, port)
}

/// Observability is recorded as the Sandbox CR label: set at create for an
/// observability-capable sandbox and added when a warm sandbox is granted it.
/// Absent means disabled (fail closed).
pub(crate) fn sandbox_observability_enabled(sandbox: &crate::crd::Sandbox) -> bool {
    sandbox
        .metadata
        .labels
        .as_ref()
        .and_then(|labels| labels.get(OBSERVABILITY_ENABLED_LABEL))
        .is_some_and(|value| value == "true")
}

fn pg_from_sandbox_dsn(dsn: &str, listen: &str, port: u16) -> Option<ResolvedPg> {
    let rest = dsn
        .strip_prefix("postgresql://")
        .or_else(|| dsn.strip_prefix("postgres://"))?;
    let auth = rest.split_once('@')?.0;
    let (user, password) = auth.split_once(':')?;
    if user.is_empty() || password.is_empty() {
        return None;
    }
    Some(ResolvedPg {
        listen: listen.to_owned(),
        port,
        user: user.to_owned(),
        password: password.to_owned(),
    })
}

fn current_env_values<const N: usize>(spec: &SandboxSpec, names: [&str; N]) -> Vec<String> {
    names
        .into_iter()
        .filter_map(|name| env_value(spec, name))
        .collect()
}

/// Hosts of the spec's OTLP exporter endpoints, mirrored into NO_PROXY (same
/// contract as the Python control plane's `_sandbox_otel_endpoint_hosts`).
fn otlp_endpoint_hosts(spec: &SandboxSpec) -> Vec<String> {
    [
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
        "OTEL_EXPORTER_OTLP_ENDPOINT",
    ]
    .into_iter()
    .filter_map(|name| env_value(spec, name))
    .filter_map(host_from_url)
    .collect()
}

/// The authority (`[user@]host[:port]`) of a URL or bare `host:port`, with any
/// scheme and path stripped and surrounding whitespace trimmed.
fn authority(value: &str) -> Option<&str> {
    let without_scheme = value
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(value);
    let authority = without_scheme.split('/').next()?.trim();
    (!authority.is_empty()).then_some(authority)
}

fn host_from_url(value: String) -> Option<String> {
    let authority = authority(&value)?;
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, host_port)| host_port)
        .unwrap_or(authority);
    let host = host_port
        .split_once(':')
        .map_or(host_port, |(host, _)| host);
    (!host.is_empty()).then(|| host.to_owned())
}

fn url_port(value: &str) -> Option<u16> {
    authority(value)?.rsplit_once(':')?.1.parse().ok()
}

fn pod_running(pod: &Pod) -> bool {
    pod.metadata.deletion_timestamp.is_none()
        && pod
            .status
            .as_ref()
            .and_then(|status| status.phase.as_deref())
            .is_some_and(|phase| phase.eq_ignore_ascii_case("running"))
        && pod
            .status
            .as_ref()
            .and_then(|status| status.conditions.as_ref())
            .is_some_and(|conditions| {
                conditions
                    .iter()
                    .any(|condition| condition.type_ == "Ready" && condition.status == "True")
            })
}

/// The proxy id recorded on a running, ready proxy pod that is not being
/// deleted.
fn live_proxy_id(pods: &[Pod]) -> Option<String> {
    pods.iter()
        .filter(|pod| pod.metadata.deletion_timestamp.is_none() && pod_running(pod))
        .find_map(|pod| {
            pod.metadata
                .annotations
                .as_ref()
                .and_then(|annotations| annotations.get(IRON_CONTROL_PROXY_ID_ANNOTATION))
                .filter(|value| !value.trim().is_empty())
                .cloned()
        })
}

fn deployment_ready(deployment: &Deployment) -> bool {
    let desired = deployment.spec.replicas.unwrap_or(1);
    if desired <= 0 {
        return false;
    }
    let Some(status) = deployment.status.as_ref() else {
        return false;
    };
    let observed_matches = match (deployment.metadata.generation, status.observed_generation) {
        (Some(generation), Some(observed)) => observed >= generation,
        (None, _) => true,
        (Some(_), None) => false,
    };
    observed_matches
        && status.updated_replicas.unwrap_or(0) >= desired
        && status.ready_replicas.unwrap_or(0) >= desired
}

fn proxy_id_from_metadata(metadata: &ObjectMeta) -> Option<String> {
    metadata
        .annotations
        .as_ref()
        .and_then(|annotations| annotations.get(IRON_CONTROL_PROXY_ID_ANNOTATION))
        .filter(|value| !value.trim().is_empty())
        .cloned()
}

/// Whether a labeled iron-proxy resource is orphaned: its sandbox has no
/// live Sandbox CR and it has outlived the grace that keeps an in-flight
/// create or resume from racing the sweep. A missing sandbox-id label or
/// creation timestamp is treated as not an orphan; the sweep may not guess.
fn is_orphan_proxy_resource(
    metadata: &ObjectMeta,
    live_sandboxes: &BTreeSet<String>,
    now: SystemTime,
    grace: Duration,
) -> bool {
    let Some(sandbox_id) = metadata
        .labels
        .as_ref()
        .and_then(|labels| labels.get(SANDBOX_ID_LABEL))
    else {
        return false;
    };
    if live_sandboxes.contains(sandbox_id) {
        return false;
    }
    let Some(created) = &metadata.creation_timestamp else {
        return false;
    };
    now.duration_since(SystemTime::from(created.0))
        .is_ok_and(|age| age >= grace)
}

fn sandbox_owner_reference(sandbox: &crate::crd::Sandbox) -> Option<Value> {
    let name = sandbox.metadata.name.as_ref()?;
    let uid = sandbox.metadata.uid.as_ref()?;
    Some(json!({
        "apiVersion": crate::crd::Sandbox::api_version(&()),
        "kind": crate::crd::Sandbox::kind(&()),
        "name": name,
        "uid": uid,
    }))
}

fn object_meta(name: impl Into<String>, labels: BTreeMap<String, String>) -> ObjectMeta {
    object_meta_with_annotations(name, labels, BTreeMap::new())
}

fn object_meta_with_annotations(
    name: impl Into<String>,
    labels: BTreeMap<String, String>,
    annotations: BTreeMap<String, String>,
) -> ObjectMeta {
    ObjectMeta {
        name: Some(name.into()),
        labels: Some(labels),
        annotations: (!annotations.is_empty()).then_some(annotations),
        ..Default::default()
    }
}

fn env_var(name: &str, value: &str) -> K8sEnvVar {
    K8sEnvVar {
        name: name.to_owned(),
        value: Some(value.to_owned()),
        ..Default::default()
    }
}

fn container_port(name: impl Into<String>, port: u16) -> ContainerPort {
    ContainerPort {
        name: Some(name.into()),
        container_port: i32::from(port),
        ..Default::default()
    }
}

fn service_port(name: impl Into<String>, port: u16) -> ServicePort {
    let port = i32::from(port);
    ServicePort {
        name: Some(name.into()),
        port,
        target_port: Some(IntOrString::Int(port)),
        protocol: Some("TCP".to_owned()),
        ..Default::default()
    }
}

fn network_port(port: u16) -> NetworkPolicyPort {
    policy_port("TCP", port)
}

fn udp_port(port: u16) -> NetworkPolicyPort {
    policy_port("UDP", port)
}

fn policy_port(protocol: &str, port: u16) -> NetworkPolicyPort {
    NetworkPolicyPort {
        port: Some(IntOrString::Int(i32::from(port))),
        protocol: Some(protocol.to_owned()),
        ..Default::default()
    }
}

fn label_selector(match_labels: BTreeMap<String, String>) -> LabelSelector {
    LabelSelector {
        match_labels: Some(match_labels),
        ..Default::default()
    }
}

fn pod_peer(match_labels: BTreeMap<String, String>) -> NetworkPolicyPeer {
    NetworkPolicyPeer {
        pod_selector: Some(label_selector(match_labels)),
        ..Default::default()
    }
}

fn egress_to(to: Vec<NetworkPolicyPeer>, ports: Vec<NetworkPolicyPort>) -> NetworkPolicyEgressRule {
    NetworkPolicyEgressRule {
        to: Some(to),
        ports: Some(ports),
    }
}

fn health_probe(period_seconds: Option<i32>, failure_threshold: Option<i32>) -> Probe {
    Probe {
        http_get: Some(HTTPGetAction {
            path: Some("/healthz".to_owned()),
            port: IntOrString::Int(i32::from(PROXY_HEALTH_PORT)),
            ..Default::default()
        }),
        period_seconds,
        failure_threshold,
        ..Default::default()
    }
}

fn volume_mount(name: &str, mount_path: &str, read_only: bool) -> VolumeMount {
    VolumeMount {
        name: name.to_owned(),
        mount_path: mount_path.to_owned(),
        read_only: read_only.then_some(true),
        ..Default::default()
    }
}

fn empty_dir_volume(name: &str) -> Volume {
    Volume {
        name: name.to_owned(),
        empty_dir: Some(EmptyDirVolumeSource::default()),
        ..Default::default()
    }
}

fn container_ports(resolved: &ResolvedIronProxy) -> Vec<ContainerPort> {
    let mut ports = vec![
        container_port("proxy", resolved.proxy_port),
        container_port("management", PROXY_MANAGEMENT_PORT),
        container_port("health", PROXY_HEALTH_PORT),
    ];
    if let Some(pg) = &resolved.pg {
        ports.push(container_port("pg", pg.port));
    }
    ports
}

fn iron_proxy_deployment_name(id: &SandboxId) -> String {
    format!("{}-proxy", id.as_str())
}

fn iron_proxy_service_name(id: &SandboxId) -> String {
    format!("{}-proxy", id.as_str())
}

fn iron_proxy_sandbox_egress_policy_name(id: &SandboxId) -> String {
    format!("{}-sandbox-egress", id.as_str())
}

fn iron_proxy_policy_name(id: &SandboxId) -> String {
    format!("{}-proxy-net", id.as_str())
}

fn iron_proxy_observability_policy_name(id: &SandboxId) -> String {
    format!("{}-proxy-observability", id.as_str())
}

fn iron_proxy_policy_names(id: &SandboxId) -> [String; 3] {
    [
        iron_proxy_sandbox_egress_policy_name(id),
        iron_proxy_policy_name(id),
        iron_proxy_observability_policy_name(id),
    ]
}

fn sandbox_labels(id: &SandboxId) -> BTreeMap<String, String> {
    BTreeMap::from([
        (MANAGED_BY_LABEL.to_owned(), MANAGED_BY_VALUE.to_owned()),
        (SANDBOX_ID_LABEL.to_owned(), id.as_str().to_owned()),
    ])
}

fn iron_proxy_labels(id: &SandboxId, observability_enabled: bool) -> BTreeMap<String, String> {
    let mut labels = BTreeMap::from([
        (MANAGED_BY_LABEL.to_owned(), MANAGED_BY_VALUE.to_owned()),
        (SANDBOX_ID_LABEL.to_owned(), id.as_str().to_owned()),
        (IRON_PROXY_LABEL.to_owned(), "true".to_owned()),
    ]);
    if observability_enabled {
        labels.insert(OBSERVABILITY_ENABLED_LABEL.to_owned(), "true".to_owned());
    }
    labels
}

/// Whether a sandbox's annotations already record the requested proxy binding,
/// so the ensure path can skip a redundant reassignment. An absent requester
/// annotation means "no requester" and compares equal to `None`, keeping
/// label-less (non-Slack) sessions on the skip path. Any label
/// refresh always reassigns, mirroring the pre-requester behavior, as does a
/// rebind left pending by an earlier failure.
fn proxy_binding_matches(
    annotations: Option<&BTreeMap<String, String>>,
    principal_id: &str,
    requester_principal_id: Option<&str>,
    labels: &BTreeMap<String, String>,
) -> bool {
    let assigned_principal = annotations
        .and_then(|annotations| annotations.get(crate::IRON_CONTROL_PRINCIPAL_ANNOTATION));
    let assigned_requester = annotations
        .and_then(|annotations| annotations.get(crate::IRON_CONTROL_REQUESTER_ANNOTATION));
    let rebind_pending = annotations.is_some_and(|annotations| {
        annotations.contains_key(crate::IRON_CONTROL_BINDING_PENDING_ANNOTATION)
    });
    assigned_principal.map(String::as_str) == Some(principal_id)
        && assigned_requester.map(String::as_str) == requester_principal_id
        && labels.is_empty()
        && !rebind_pending
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_scheduling() -> ProxyPodScheduling<'static> {
        static EMPTY_SELECTOR: BTreeMap<String, String> = BTreeMap::new();
        ProxyPodScheduling {
            annotations: &EMPTY_SELECTOR,
            node_selector: &EMPTY_SELECTOR,
            tolerations: &[],
            runtime_class_name: None,
            priority_class_name: None,
        }
    }

    fn resolved() -> ResolvedIronProxy {
        ResolvedIronProxy {
            ssh: None,
            proxy_host: "asbx-test-iron-proxy".to_owned(),
            proxy_port: 8080,
            console_url: "http://console:3000".to_owned(),
            principal_id: "principal".to_owned(),
            requester_principal_id: None,
            labels: BTreeMap::new(),
            pg: None,
            replace_placeholders: BTreeMap::new(),
            management_api_key: "test-management-key".to_owned(),
            observability_enabled: true,
        }
    }

    #[test]
    fn ssh_ports_and_credentials_are_scoped_to_the_paired_proxy() {
        let mut target = resolved();
        target.ssh = Some(crate::ssh::Identity::fixture("test-sandbox"));
        let service = build_iron_proxy_service(&SandboxId::new("test"), &target);
        assert!(
            service
                .spec
                .unwrap()
                .ports
                .unwrap()
                .iter()
                .any(|p| p.port == 2222)
        );
        assert!(
            sandbox_to_proxy_ports(&target)
                .iter()
                .any(|p| p.port == Some(IntOrString::Int(2222)))
        );
        let identity = target.ssh.as_ref().unwrap();
        let sandbox = identity.sandbox(&target.proxy_host);
        let proxy = identity.proxy("http://sync");
        assert_ne!(sandbox["private_key"], proxy["host_key"]["value"]);
        assert!(proxy.get("upstream_deny_cidrs").is_none());
        assert!(sandbox.get("host_key").is_some());
        assert!(!sandbox.to_string().contains("control_plane"));
    }

    fn resolved_with_observability(observability_enabled: bool) -> ResolvedIronProxy {
        ResolvedIronProxy {
            observability_enabled,
            ..resolved()
        }
    }

    fn binding_annotations(
        principal: Option<&str>,
        requester: Option<&str>,
    ) -> BTreeMap<String, String> {
        let mut annotations = BTreeMap::new();
        if let Some(principal) = principal {
            annotations.insert(
                crate::IRON_CONTROL_PRINCIPAL_ANNOTATION.to_owned(),
                principal.to_owned(),
            );
        }
        if let Some(requester) = requester {
            annotations.insert(
                crate::IRON_CONTROL_REQUESTER_ANNOTATION.to_owned(),
                requester.to_owned(),
            );
        }
        annotations
    }

    fn proxy_pod(proxy_id: &str, ready: bool, terminating: bool) -> Pod {
        use k8s_openapi::{
            api::core::v1::{PodCondition, PodStatus},
            apimachinery::pkg::apis::meta::v1::{ObjectMeta, Time},
        };

        Pod {
            metadata: ObjectMeta {
                annotations: Some(BTreeMap::from([(
                    IRON_CONTROL_PROXY_ID_ANNOTATION.to_owned(),
                    proxy_id.to_owned(),
                )])),
                deletion_timestamp: terminating.then(|| Time(jiff::Timestamp::now())),
                ..Default::default()
            },
            status: Some(PodStatus {
                phase: Some("Running".to_owned()),
                conditions: Some(vec![PodCondition {
                    type_: "Ready".to_owned(),
                    status: if ready { "True" } else { "False" }.to_owned(),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn live_proxy_id_reads_the_serving_pod() {
        // A recreated proxy replaces a terminating one: the rebind must reach
        // the new proxy, not a replica's cached id for the old one.
        let pods = [
            proxy_pod("iprx_retired", true, true),
            proxy_pod("iprx_starting", false, false),
            proxy_pod("iprx_live", true, false),
        ];
        assert_eq!(live_proxy_id(&pods).as_deref(), Some("iprx_live"));
        assert_eq!(live_proxy_id(&pods[..2]), None);
        assert_eq!(live_proxy_id(&[]), None);
    }

    #[test]
    fn proxy_binding_matches_compares_principal_requester_and_labels() {
        let no_labels = BTreeMap::new();
        let labels = BTreeMap::from([("centaur.slack_channel_id".to_owned(), "C1".to_owned())]);

        let both = binding_annotations(Some("prn_conv"), Some("prn_req"));
        assert!(proxy_binding_matches(
            Some(&both),
            "prn_conv",
            Some("prn_req"),
            &no_labels
        ));

        let no_requester = binding_annotations(Some("prn_conv"), None);
        assert!(proxy_binding_matches(
            Some(&no_requester),
            "prn_conv",
            None,
            &no_labels
        ));

        // A requester swap, a requester-to-none clear, and a none-to-requester
        // bind must all fall through to reassignment.
        assert!(!proxy_binding_matches(
            Some(&both),
            "prn_conv",
            Some("prn_other"),
            &no_labels
        ));
        assert!(!proxy_binding_matches(
            Some(&both),
            "prn_conv",
            None,
            &no_labels
        ));
        assert!(!proxy_binding_matches(
            Some(&no_requester),
            "prn_conv",
            Some("prn_req"),
            &no_labels
        ));

        // Principal mismatch and non-empty labels always reassign.
        assert!(!proxy_binding_matches(
            Some(&both),
            "prn_else",
            Some("prn_req"),
            &no_labels
        ));
        assert!(!proxy_binding_matches(
            Some(&both),
            "prn_conv",
            Some("prn_req"),
            &labels
        ));
        assert!(!proxy_binding_matches(None, "prn_conv", None, &no_labels));

        // A rebind that failed partway leaves its marker, so even matching
        // annotations reassign.
        let mut pending = binding_annotations(Some("prn_conv"), None);
        pending.insert(
            crate::IRON_CONTROL_BINDING_PENDING_ANNOTATION.to_owned(),
            "true".to_owned(),
        );
        assert!(!proxy_binding_matches(
            Some(&pending),
            "prn_conv",
            None,
            &no_labels
        ));
    }

    fn control_target() -> ControlPlaneEgressTarget {
        ControlPlaneEgressTarget {
            peer: namespace_pod_peer(
                "centaur",
                BTreeMap::from([(
                    "app.kubernetes.io/component".to_owned(),
                    "console".to_owned(),
                )]),
            ),
            port: 3000,
        }
    }

    fn peer_namespace(peer: &NetworkPolicyPeer) -> Option<&str> {
        peer.namespace_selector
            .as_ref()?
            .match_labels
            .as_ref()?
            .get("kubernetes.io/metadata.name")
            .map(String::as_str)
    }

    fn peer_component(peer: &NetworkPolicyPeer) -> Option<&str> {
        peer.pod_selector
            .as_ref()?
            .match_labels
            .as_ref()?
            .get("app.kubernetes.io/component")
            .map(String::as_str)
    }

    fn control_peer(target: &ControlPlaneEgressTarget) -> &NetworkPolicyPeer {
        &target.peer
    }

    fn rule_allows_namespace_port(
        rule: &NetworkPolicyEgressRule,
        namespace: &str,
        port: u16,
    ) -> bool {
        rule.to.as_ref().is_some_and(|peers| {
            peers.iter().any(|peer| {
                peer.namespace_selector.as_ref().is_some_and(|selector| {
                    selector.match_labels.as_ref().is_some_and(|labels| {
                        labels
                            .get("kubernetes.io/metadata.name")
                            .map(String::as_str)
                            == Some(namespace)
                    })
                })
            })
        }) && rule.ports.as_ref().is_some_and(|ports| {
            ports
                .iter()
                .any(|policy_port| policy_port.port == Some(IntOrString::Int(i32::from(port))))
        })
    }

    fn rule_allows_all_namespaces_port(rule: &NetworkPolicyEgressRule, port: u16) -> bool {
        rule.to.as_ref().is_some_and(|peers| {
            peers.iter().any(|peer| {
                peer.namespace_selector
                    .as_ref()
                    .is_some_and(|selector| selector.match_labels.is_none())
            })
        }) && rule.ports.as_ref().is_some_and(|ports| {
            ports
                .iter()
                .any(|policy_port| policy_port.port == Some(IntOrString::Int(i32::from(port))))
        })
    }

    fn rule_allows_public_port(rule: &NetworkPolicyEgressRule, port: u16) -> bool {
        rule.to.as_ref().is_some_and(|peers| {
            peers.iter().any(|peer| {
                peer.ip_block
                    .as_ref()
                    .is_some_and(|block| block.cidr == "0.0.0.0/0")
            })
        }) && rule.ports.as_ref().is_some_and(|ports| {
            ports
                .iter()
                .any(|policy_port| policy_port.port == Some(IntOrString::Int(i32::from(port))))
        })
    }

    #[test]
    fn control_plane_egress_target_uses_configured_namespace_and_labels() {
        let target = control_plane_egress_target(
            "http://prod-centaur-console:3000",
            "centaur",
            BTreeMap::from([(
                "app.kubernetes.io/component".to_owned(),
                "console".to_owned(),
            )]),
        );
        assert_eq!(target.port, 3000);
        assert_eq!(peer_namespace(control_peer(&target)), Some("centaur"));
        assert_eq!(peer_component(control_peer(&target)), Some("console"));
    }

    #[test]
    fn iron_proxy_labels_observability_when_enabled() {
        let id = SandboxId::new("asbx-test");

        assert_eq!(
            iron_proxy_labels(&id, true)
                .get(OBSERVABILITY_ENABLED_LABEL)
                .map(String::as_str),
            Some("true")
        );
        let restricted_labels = iron_proxy_labels(&id, false);
        assert!(!restricted_labels.contains_key(OBSERVABILITY_ENABLED_LABEL));
    }

    #[test]
    fn iron_proxy_pod_carries_configured_resources() {
        let id = SandboxId::new("asbx-test");
        let mut iron_proxy = IronProxyConfig::new("proxy:test", "ca-cert", "ca-key");
        iron_proxy.resources = Some(
            ResourceRequirements::new()
                .request("cpu", "50m")
                .request("memory", "128Mi")
                .request("ephemeral-storage", "1Gi")
                .limit("memory", "256Mi")
                .limit("example.com/gpu", "1"),
        );
        let sync = ProxySyncEnv {
            proxy_id: "iprx_test".to_owned(),
            control_url: "http://console:3000".to_owned(),
            token: "proxy-token".to_owned(),
        };

        let deployment =
            build_iron_proxy_deployment(&id, &iron_proxy, &resolved(), &sync, no_scheduling());

        let resources = deployment.spec.template.spec.as_ref().unwrap().containers[0]
            .resources
            .as_ref()
            .unwrap();
        let requests = resources.requests.as_ref().unwrap();
        assert_eq!(requests.get("cpu"), Some(&Quantity("50m".to_owned())));
        assert_eq!(requests.get("memory"), Some(&Quantity("128Mi".to_owned())));
        assert_eq!(
            requests.get("ephemeral-storage"),
            Some(&Quantity("1Gi".to_owned()))
        );
        let limits = resources.limits.as_ref().unwrap();
        assert_eq!(limits.get("memory"), Some(&Quantity("256Mi".to_owned())));
        assert_eq!(
            limits.get("example.com/gpu"),
            Some(&Quantity("1".to_owned()))
        );
        assert!(!limits.contains_key("cpu"));
    }

    #[test]
    fn ca_secret_entries_are_projected_onto_expected_file_names() {
        let id = SandboxId::new("asbx-test");
        let mut iron_proxy = IronProxyConfig::new("proxy:test", "combined", "combined");
        iron_proxy.ca_cert_secret_key = "CA_CERT_PEM".to_owned();
        iron_proxy.ca_key_secret_key = "CA_KEY_PEM".to_owned();
        let sync = ProxySyncEnv {
            proxy_id: "iprx_test".to_owned(),
            control_url: "http://console:3000".to_owned(),
            token: "proxy-token".to_owned(),
        };

        // The sandbox sees only the certificate, never the private key.
        assert_eq!(
            sandbox_ca_volume_json(&iron_proxy)["secret"],
            json!({
                "secretName": "combined",
                "items": [{"key": "CA_CERT_PEM", "path": "ca-cert.pem"}],
            })
        );

        let deployment =
            build_iron_proxy_deployment(&id, &iron_proxy, &resolved(), &sync, no_scheduling());
        let volume = deployment
            .spec
            .template
            .spec
            .unwrap()
            .volumes
            .unwrap()
            .into_iter()
            .find(|volume| volume.name == "iron-proxy-ca")
            .unwrap();
        let projected: Vec<_> = volume
            .projected
            .unwrap()
            .sources
            .unwrap()
            .into_iter()
            .map(|source| {
                let secret = source.secret.unwrap();
                let item = secret.items.unwrap().remove(0);
                (secret.name, item.key, item.path)
            })
            .collect();
        assert_eq!(
            projected,
            vec![
                (
                    "combined".to_owned(),
                    "CA_CERT_PEM".to_owned(),
                    "ca-cert.pem".to_owned()
                ),
                (
                    "combined".to_owned(),
                    "CA_KEY_PEM".to_owned(),
                    "ca-key.pem".to_owned()
                ),
            ]
        );
    }

    #[test]
    fn iron_proxy_pod_omits_resources_when_unset() {
        let id = SandboxId::new("asbx-test");
        let iron_proxy = IronProxyConfig::new("proxy:test", "ca-cert", "ca-key");
        let sync = ProxySyncEnv {
            proxy_id: "iprx_test".to_owned(),
            control_url: "http://console:3000".to_owned(),
            token: "proxy-token".to_owned(),
        };

        let deployment =
            build_iron_proxy_deployment(&id, &iron_proxy, &resolved(), &sync, no_scheduling());

        assert!(
            deployment.spec.template.spec.as_ref().unwrap().containers[0]
                .resources
                .is_none()
        );
    }

    #[test]
    fn iron_proxy_resources_carry_capability_labels() {
        let id = SandboxId::new("asbx-test");
        let iron_proxy = IronProxyConfig::new("proxy:test", "ca-cert", "ca-key");
        let resolved = resolved();
        let sync = ProxySyncEnv {
            proxy_id: "iprx_test".to_owned(),
            control_url: "http://console:3000".to_owned(),
            token: "proxy-token".to_owned(),
        };

        let deployment =
            build_iron_proxy_deployment(&id, &iron_proxy, &resolved, &sync, no_scheduling());
        assert_eq!(
            deployment
                .metadata
                .labels
                .as_ref()
                .and_then(|labels| labels.get(OBSERVABILITY_ENABLED_LABEL))
                .map(String::as_str),
            Some("true")
        );
        let deployment_spec = &deployment.spec;
        assert_eq!(
            deployment_spec
                .template
                .metadata
                .as_ref()
                .and_then(|meta| meta.labels.as_ref())
                .and_then(|labels| labels.get(OBSERVABILITY_ENABLED_LABEL))
                .map(String::as_str),
            Some("true")
        );
        // The Deployment selector must omit the observability label so it stays
        // immutable when observability is granted after create.
        assert!(
            !deployment_spec
                .selector
                .match_labels
                .as_ref()
                .unwrap()
                .contains_key(OBSERVABILITY_ENABLED_LABEL)
        );

        let service = build_iron_proxy_service(&id, &resolved);
        assert_eq!(
            service
                .metadata
                .labels
                .as_ref()
                .and_then(|labels| labels.get(OBSERVABILITY_ENABLED_LABEL))
                .map(String::as_str),
            Some("true")
        );
        assert_eq!(
            service
                .spec
                .as_ref()
                .and_then(|spec| spec.selector.as_ref())
                .and_then(|selector| selector.get(OBSERVABILITY_ENABLED_LABEL))
                .map(String::as_str),
            Some("true")
        );

        let policies = build_iron_proxy_network_policies(
            &id,
            &resolved,
            &iron_proxy,
            &[control_target()],
            None,
        );
        // The observability egress policy only selects proxy pods that carry
        // the label, so relabeling a running proxy grants it.
        let observability_policy = &policies[2];
        assert_eq!(
            observability_policy
                .spec
                .as_ref()
                .and_then(|spec| spec.pod_selector.as_ref())
                .and_then(|selector| selector.match_labels.as_ref())
                .and_then(|labels| labels.get(OBSERVABILITY_ENABLED_LABEL))
                .map(String::as_str),
            Some("true")
        );
    }

    #[test]
    fn iron_proxy_resources_omit_observability_label_when_disabled() {
        let id = SandboxId::new("asbx-test");
        let iron_proxy = IronProxyConfig::new("proxy:test", "ca-cert", "ca-key");
        let resolved = resolved_with_observability(false);
        let sync = ProxySyncEnv {
            proxy_id: "iprx_test".to_owned(),
            control_url: "http://console:3000".to_owned(),
            token: "proxy-token".to_owned(),
        };

        let deployment =
            build_iron_proxy_deployment(&id, &iron_proxy, &resolved, &sync, no_scheduling());
        let deployment_labels = deployment.metadata.labels.as_ref().unwrap();
        assert!(!deployment_labels.contains_key(OBSERVABILITY_ENABLED_LABEL));
        let pod_labels = deployment
            .spec
            .template
            .metadata
            .as_ref()
            .unwrap()
            .labels
            .as_ref()
            .unwrap();
        assert!(!pod_labels.contains_key(OBSERVABILITY_ENABLED_LABEL));

        let service = build_iron_proxy_service(&id, &resolved);
        let service_labels = service.metadata.labels.as_ref().unwrap();
        assert!(!service_labels.contains_key(OBSERVABILITY_ENABLED_LABEL));
        let service_selector = service.spec.as_ref().unwrap().selector.as_ref().unwrap();
        assert!(!service_selector.contains_key(OBSERVABILITY_ENABLED_LABEL));

        let policies = build_iron_proxy_network_policies(
            &id,
            &resolved,
            &iron_proxy,
            &[control_target()],
            None,
        );
        let proxy_policy = &policies[1];
        let policy_labels = proxy_policy.metadata.labels.as_ref().unwrap();
        assert!(!policy_labels.contains_key(OBSERVABILITY_ENABLED_LABEL));
        let policy_selector = proxy_policy
            .spec
            .as_ref()
            .unwrap()
            .pod_selector
            .as_ref()
            .unwrap()
            .match_labels
            .as_ref()
            .unwrap();
        assert!(!policy_selector.contains_key(OBSERVABILITY_ENABLED_LABEL));
    }

    #[test]
    fn iron_proxy_pod_inherits_node_steering() {
        use k8s_openapi::api::core::v1::Toleration;

        let id = SandboxId::new("asbx-test");
        let iron_proxy = IronProxyConfig::new("proxy:test", "ca-cert", "ca-key");
        let resolved = resolved();
        let sync = ProxySyncEnv {
            proxy_id: "iprx_test".to_owned(),
            control_url: "http://console:3000".to_owned(),
            token: "proxy-token".to_owned(),
        };
        let node_selector = BTreeMap::from([("workload".to_owned(), "centaur-sandbox".to_owned())]);
        let annotations = BTreeMap::from([
            ("karpenter.sh/do-not-disrupt".to_owned(), "true".to_owned()),
            (
                IRON_CONTROL_PROXY_ID_ANNOTATION.to_owned(),
                "operator-value".to_owned(),
            ),
        ]);
        let tolerations = vec![Toleration {
            key: Some("example.com/sandbox".to_owned()),
            operator: Some("Exists".to_owned()),
            effect: Some("NoSchedule".to_owned()),
            ..Default::default()
        }];

        let deployment = build_iron_proxy_deployment(
            &id,
            &iron_proxy,
            &resolved,
            &sync,
            ProxyPodScheduling {
                annotations: &annotations,
                node_selector: &node_selector,
                tolerations: &tolerations,
                runtime_class_name: Some("gvisor"),
                priority_class_name: Some("centaur-sandbox"),
            },
        );
        let deployment_annotations = deployment.metadata.annotations.as_ref().unwrap();
        assert_eq!(
            deployment_annotations
                .get(IRON_CONTROL_PROXY_ID_ANNOTATION)
                .map(String::as_str),
            Some("iprx_test")
        );
        assert!(
            !deployment_annotations.contains_key("karpenter.sh/do-not-disrupt"),
            "operator pod annotations belong on the pod template, not Deployment metadata"
        );
        let deployment_spec = deployment.spec;
        assert_eq!(deployment_spec.replicas, Some(1));
        assert_eq!(deployment_spec.revision_history_limit, Some(0));
        let pod_annotations = deployment_spec
            .template
            .metadata
            .as_ref()
            .unwrap()
            .annotations
            .as_ref()
            .unwrap();
        assert_eq!(
            pod_annotations
                .get("karpenter.sh/do-not-disrupt")
                .map(String::as_str),
            Some("true")
        );
        // Operator annotations never shadow the proxy binding annotations.
        assert_eq!(
            pod_annotations
                .get(IRON_CONTROL_PROXY_ID_ANNOTATION)
                .map(String::as_str),
            Some("iprx_test")
        );
        let pod_spec = deployment_spec.template.spec.unwrap();
        assert_eq!(pod_spec.restart_policy.as_deref(), Some("Always"));
        assert_eq!(
            pod_spec
                .node_selector
                .as_ref()
                .and_then(|sel| sel.get("workload"))
                .map(String::as_str),
            Some("centaur-sandbox"),
        );
        assert_eq!(pod_spec.tolerations.as_ref().unwrap().len(), 1);
        assert_eq!(pod_spec.runtime_class_name.as_deref(), Some("gvisor"));
        assert_eq!(
            pod_spec.priority_class_name.as_deref(),
            Some("centaur-sandbox")
        );
    }

    #[test]
    fn iron_proxy_pod_omits_node_steering_when_unset() {
        let id = SandboxId::new("asbx-test");
        let iron_proxy = IronProxyConfig::new("proxy:test", "ca-cert", "ca-key");
        let resolved = resolved();
        let sync = ProxySyncEnv {
            proxy_id: "iprx_test".to_owned(),
            control_url: "http://console:3000".to_owned(),
            token: "proxy-token".to_owned(),
        };
        let deployment =
            build_iron_proxy_deployment(&id, &iron_proxy, &resolved, &sync, no_scheduling());
        let pod_spec = deployment.spec.template.spec.unwrap();
        assert!(pod_spec.node_selector.is_none());
        assert!(pod_spec.tolerations.is_none());
        assert!(pod_spec.runtime_class_name.is_none());
    }

    #[test]
    fn deployment_ready_requires_observed_generation_updated_and_ready_replicas() {
        use k8s_openapi::api::apps::v1::DeploymentStatus;

        let make = |generation, observed, updated, ready| Deployment {
            metadata: ObjectMeta {
                generation,
                ..Default::default()
            },
            spec: DeploymentSpec {
                replicas: Some(1),
                ..Default::default()
            },
            status: Some(DeploymentStatus {
                observed_generation: observed,
                updated_replicas: updated,
                ready_replicas: ready,
                ..Default::default()
            }),
        };

        assert!(deployment_ready(&make(Some(1), Some(1), Some(1), Some(1))));
        assert!(deployment_ready(&make(Some(2), Some(2), Some(1), Some(1))));
        assert!(!deployment_ready(&make(Some(2), Some(1), Some(1), Some(1))));
        assert!(!deployment_ready(&make(Some(1), None, Some(1), Some(1))));
        assert!(!deployment_ready(&make(Some(1), Some(1), Some(0), Some(1))));
        assert!(!deployment_ready(&make(Some(1), Some(1), Some(1), Some(0))));
    }

    #[test]
    fn sandbox_egress_policy_does_not_inline_otlp_collector_rule() {
        let id = SandboxId::new("asbx-test");
        let iron_proxy = IronProxyConfig::new("proxy:test", "ca-cert", "ca-key");
        let control_target = control_target();
        let target = OtlpEgressTarget {
            namespace: "laminar".to_owned(),
            port: 8000,
        };

        let policies = build_iron_proxy_network_policies(
            &id,
            &resolved(),
            &iron_proxy,
            std::slice::from_ref(&control_target),
            Some(&target),
        );
        let sandbox_egress = policies[0]
            .spec
            .as_ref()
            .unwrap()
            .egress
            .as_ref()
            .unwrap()
            .clone();
        assert!(
            !sandbox_egress
                .iter()
                .any(|rule| rule_allows_namespace_port(rule, "laminar", 8000))
        );
        let proxy_egress = policies[1].spec.as_ref().unwrap().egress.as_ref().unwrap();
        assert!(!proxy_egress.iter().any(|rule| rule.to.is_none()));
        let observability_egress = policies[2].spec.as_ref().unwrap().egress.as_ref().unwrap();
        assert!(
            observability_egress
                .iter()
                .any(|rule| rule_allows_namespace_port(rule, "laminar", 8000))
        );

        let policies = build_iron_proxy_network_policies(
            &id,
            &resolved(),
            &iron_proxy,
            std::slice::from_ref(&control_target),
            None,
        );
        let sandbox_egress = policies[0]
            .spec
            .as_ref()
            .unwrap()
            .egress
            .as_ref()
            .unwrap()
            .clone();
        assert!(
            !sandbox_egress
                .iter()
                .any(|rule| rule_allows_namespace_port(rule, "laminar", 8000))
        );
    }

    #[test]
    fn restricted_sandbox_and_proxy_policies_block_internal_cluster_egress() {
        let id = SandboxId::new("asbx-test");
        let iron_proxy = IronProxyConfig::new("proxy:test", "ca-cert", "ca-key");
        let control_target = control_target();
        let target = OtlpEgressTarget {
            namespace: "laminar".to_owned(),
            port: 8000,
        };

        let policies = build_iron_proxy_network_policies(
            &id,
            &resolved(),
            &iron_proxy,
            std::slice::from_ref(&control_target),
            Some(&target),
        );
        let sandbox_egress = policies[0].spec.as_ref().unwrap().egress.as_ref().unwrap();
        assert!(
            !sandbox_egress
                .iter()
                .any(|rule| rule_allows_namespace_port(rule, "laminar", 8000))
        );
        assert!(!sandbox_egress.iter().any(|rule| {
            rule.to.as_ref().is_some_and(|peers| {
                peers.iter().any(|peer| {
                    peer.pod_selector.as_ref().is_some_and(|selector| {
                        selector.match_labels.as_ref() == Some(&iron_proxy.api_pod_labels)
                    })
                })
            })
        }));

        let proxy_egress = policies[1].spec.as_ref().unwrap().egress.as_ref().unwrap();
        assert!(
            !proxy_egress
                .iter()
                .any(|rule| rule_allows_namespace_port(rule, "laminar", 8000))
        );
        assert!(!proxy_egress.iter().any(|rule| {
            rule.to.as_ref().is_some_and(|peers| {
                peers.iter().any(|peer| {
                    peer.pod_selector.as_ref().is_some_and(|selector| {
                        selector.match_labels.as_ref() == Some(&iron_proxy.api_pod_labels)
                    })
                })
            })
        }));
        assert!(proxy_egress.iter().any(|rule| {
            rule.to.as_ref().is_some_and(|peers| {
                peers.iter().any(|peer| {
                    peer.ip_block.as_ref().is_some_and(|block| {
                        block.cidr == "0.0.0.0/0"
                            && block.except.as_ref().is_some_and(|except| {
                                except.iter().any(|cidr| cidr == "10.0.0.0/8")
                                    && except.iter().any(|cidr| cidr == "172.16.0.0/12")
                                    && except.iter().any(|cidr| cidr == "192.168.0.0/16")
                            })
                    })
                })
            })
        }));
        assert!(
            proxy_egress
                .iter()
                .any(|rule| rule_allows_namespace_port(rule, "centaur", 3000))
        );
        assert!(
            !proxy_egress
                .iter()
                .any(|rule| rule_allows_all_namespaces_port(rule, 5432))
        );
        assert!(
            !proxy_egress
                .iter()
                .any(|rule| rule_allows_public_port(rule, 3000))
        );
    }

    #[test]
    fn proxy_policy_allows_external_database_cidrs_on_database_port() {
        let id = SandboxId::new("asbx-test");
        let mut iron_proxy = IronProxyConfig::new("proxy:test", "ca-cert", "ca-key");
        iron_proxy.database_cidrs = vec!["10.0.32.0/20".to_owned(), "10.0.48.0/20".to_owned()];
        iron_proxy.database_port = 6432;

        let policies = build_iron_proxy_network_policies(
            &id,
            &resolved(),
            &iron_proxy,
            &[control_target()],
            None,
        );
        let allows_database = |rule: &NetworkPolicyEgressRule| {
            let cidrs: Vec<&str> = rule
                .to
                .iter()
                .flatten()
                .filter_map(|peer| peer.ip_block.as_ref())
                .map(|block| block.cidr.as_str())
                .collect();
            cidrs == ["10.0.32.0/20", "10.0.48.0/20"]
                && rule.ports.as_ref()
                    == Some(&vec![NetworkPolicyPort {
                        port: Some(IntOrString::Int(6432)),
                        protocol: Some("TCP".to_owned()),
                        ..Default::default()
                    }])
        };

        let sandbox_egress = policies[0].spec.as_ref().unwrap().egress.as_ref().unwrap();
        assert!(!sandbox_egress.iter().any(allows_database));
        let proxy_egress = policies[1].spec.as_ref().unwrap().egress.as_ref().unwrap();
        assert!(proxy_egress.iter().any(allows_database));
    }

    #[test]
    fn proxy_policy_allows_in_cluster_database_pods_on_database_port() {
        let id = SandboxId::new("asbx-test");
        let labels = BTreeMap::from([("cnpg.io/cluster".to_owned(), "core-db".to_owned())]);
        let database_port = vec![NetworkPolicyPort {
            port: Some(IntOrString::Int(5432)),
            protocol: Some("TCP".to_owned()),
            ..Default::default()
        }];
        let proxy_egress = |iron_proxy: &IronProxyConfig| {
            build_iron_proxy_network_policies(
                &id,
                &resolved(),
                iron_proxy,
                &[control_target()],
                None,
            )[1]
            .spec
            .clone()
            .unwrap()
            .egress
            .unwrap()
        };

        let mut iron_proxy = IronProxyConfig::new("proxy:test", "ca-cert", "ca-key");
        iron_proxy.database_pod_labels = labels.clone();
        assert!(proxy_egress(&iron_proxy).iter().any(|rule| {
            rule.to.as_deref() == Some(&[pod_peer(labels.clone())][..])
                && rule.ports.as_ref() == Some(&database_port)
        }));

        iron_proxy.database_namespace = Some("databases".to_owned());
        assert!(proxy_egress(&iron_proxy).iter().any(|rule| {
            rule.to.as_deref() == Some(&[namespace_pod_peer("databases", labels.clone())][..])
                && rule.ports.as_ref() == Some(&database_port)
        }));
    }

    #[test]
    fn managed_proxy_env_sets_upstream_deny_cidrs() {
        let mut iron_proxy = IronProxyConfig::new("proxy:test", "ca-cert", "ca-key");
        iron_proxy.upstream_deny_cidrs = vec![
            "169.254.169.254/32".to_owned(),
            "127.0.0.0/8".to_owned(),
            "10.42.0.0/16".to_owned(),
            "10.43.0.0/16".to_owned(),
        ];
        let sync = ProxySyncEnv {
            proxy_id: "proxy-id".to_owned(),
            control_url: "http://iron-control".to_owned(),
            token: "proxy-token".to_owned(),
        };

        let env = iron_proxy_env_vars(&iron_proxy, &resolved(), &sync);
        let deny_cidrs = env
            .iter()
            .find(|var| var.name == PROXY_UPSTREAM_DENY_CIDRS_ENV)
            .and_then(|var| var.value.as_deref());

        assert_eq!(
            deny_cidrs,
            Some("169.254.169.254/32,127.0.0.0/8,10.42.0.0/16,10.43.0.0/16")
        );
    }

    #[test]
    fn pg_recreation_reuses_credentials_from_existing_sandbox_dsn() {
        let dsn = "postgresql://pg-user-original:pg-password-original@asbx-test-iron-proxy:5432";
        let sandbox = crate::build_agent_sandbox(
            &SandboxId::new("asbx-test"),
            &SandboxSpec::new("agent:test").env(CENTAUR_POSTGRES_DSN_ENV, dsn),
            &crate::AgentSandboxConfig::new("test", crate::test_iron_control_settings()),
        )
        .unwrap();

        let pg = pg_from_sandbox_env(
            &sandbox,
            crate::DEFAULT_CONTAINER_NAME,
            "0.0.0.0:5432",
            5432,
        )
        .unwrap();

        assert_eq!(pg.listen, "0.0.0.0:5432");
        assert_eq!(pg.port, 5432);
        assert_eq!(pg.user, "pg-user-original");
        assert_eq!(pg.password, "pg-password-original");
    }

    #[test]
    fn pg_recreation_ignores_unparseable_sandbox_dsn() {
        assert!(pg_from_sandbox_dsn("not-a-postgres-dsn", "0.0.0.0:5432", 5432).is_none());
        assert!(pg_from_sandbox_dsn("postgresql://@host:5432", "0.0.0.0:5432", 5432).is_none());
    }

    #[test]
    fn proxy_policy_allows_api_pods_to_management_port() {
        let id = SandboxId::new("asbx-test");
        let iron_proxy = IronProxyConfig::new("proxy:test", "ca-cert", "ca-key");

        let control_target = control_target();
        let policies = build_iron_proxy_network_policies(
            &id,
            &resolved(),
            &iron_proxy,
            std::slice::from_ref(&control_target),
            None,
        );
        let ingress = policies[1]
            .spec
            .as_ref()
            .unwrap()
            .ingress
            .as_ref()
            .unwrap()
            .clone();

        assert!(ingress.iter().any(|rule| {
            rule.from.as_ref().is_some_and(|peers| {
                peers.iter().any(|peer| {
                    peer.pod_selector.as_ref().is_some_and(|selector| {
                        selector.match_labels.as_ref() == Some(&iron_proxy.api_pod_labels)
                    })
                })
            }) && rule.ports.as_ref().is_some_and(|ports| {
                ports.iter().any(|port| {
                    port.port == Some(IntOrString::Int(i32::from(PROXY_MANAGEMENT_PORT)))
                })
            })
        }));
        // The sandbox-facing rule must not gain the management port.
        assert!(!ingress.iter().any(|rule| {
            rule.from.as_ref().is_some_and(|peers| {
                peers.iter().any(|peer| {
                    peer.pod_selector.as_ref().is_some_and(|selector| {
                        selector.match_labels.as_ref().is_some_and(|labels| {
                            labels.contains_key(SANDBOX_ID_LABEL)
                                && !labels.contains_key(IRON_PROXY_LABEL)
                        })
                    })
                })
            }) && rule.ports.as_ref().is_some_and(|ports| {
                ports.iter().any(|port| {
                    port.port == Some(IntOrString::Int(i32::from(PROXY_MANAGEMENT_PORT)))
                })
            })
        }));
    }

    fn running_proxy_pod(pod_ip: &str, env: Vec<K8sEnvVar>) -> Pod {
        use k8s_openapi::api::core::v1::{PodCondition, PodStatus};
        Pod {
            spec: Some(PodSpec {
                containers: vec![Container {
                    name: "iron-proxy".to_owned(),
                    env: Some(env),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            status: Some(PodStatus {
                phase: Some("Running".to_owned()),
                pod_ip: Some(pod_ip.to_owned()),
                conditions: Some(vec![PodCondition {
                    type_: "Ready".to_owned(),
                    status: "True".to_owned(),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn proxy_management_endpoint_read_back_off_pod_env() {
        let pod = running_proxy_pod(
            "10.1.2.3",
            vec![
                env_var("IRON_MANAGEMENT_API_KEY", "key-123"),
                env_var("IRON_MANAGEMENT_LISTEN", ":9092"),
            ],
        );
        let endpoint = proxy_management_endpoint_from_pod(&pod).unwrap();
        assert_eq!(endpoint.base_url, "http://10.1.2.3:9092");
        assert_eq!(endpoint.api_key, "key-123");

        // Overridden listen port is respected.
        let pod = running_proxy_pod(
            "10.1.2.3",
            vec![
                env_var("IRON_MANAGEMENT_API_KEY", "key-123"),
                env_var("IRON_MANAGEMENT_LISTEN", "0.0.0.0:19092"),
            ],
        );
        let endpoint = proxy_management_endpoint_from_pod(&pod).unwrap();
        assert_eq!(endpoint.base_url, "http://10.1.2.3:19092");

        // A pod without the key (pre-barrier pod) yields no endpoint.
        let pod = running_proxy_pod("10.1.2.3", vec![]);
        assert!(proxy_management_endpoint_from_pod(&pod).is_none());

        // A pod that is not running yields no endpoint.
        let mut pod = running_proxy_pod(
            "10.1.2.3",
            vec![env_var("IRON_MANAGEMENT_API_KEY", "key-123")],
        );
        pod.status.as_mut().unwrap().phase = Some("Pending".to_owned());
        assert!(proxy_management_endpoint_from_pod(&pod).is_none());

        // A pod being deleted yields no endpoint, even while it reports Ready.
        let mut pod = running_proxy_pod(
            "10.1.2.3",
            vec![env_var("IRON_MANAGEMENT_API_KEY", "key-123")],
        );
        pod.metadata.deletion_timestamp = Some(
            k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(jiff::Timestamp::now()),
        );
        assert!(proxy_management_endpoint_from_pod(&pod).is_none());
    }

    /// Stub of the proxy management API from iron-proxy's managed mode:
    /// `POST /v1/sync` -> 202, completing the first `completable_syncs` syncs
    /// immediately (each advances `last_sync_at`), `GET /v1/status` ->
    /// the bootstrap principal for the first `mismatches` calls, then the
    /// claimed principal.
    async fn spawn_management_stub(
        api_key: &str,
        mismatches: usize,
        completable_syncs: usize,
    ) -> (
        String,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let sync_calls = Arc::new(AtomicUsize::new(0));
        let status_calls = Arc::new(AtomicUsize::new(0));
        let completed_syncs = Arc::new(AtomicUsize::new(0));
        let auth = format!("authorization: bearer {}", api_key.to_lowercase());
        let handle = tokio::spawn({
            let sync_calls = sync_calls.clone();
            async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        return;
                    };
                    let mut request = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                        match stream.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(read) => request.extend_from_slice(&buf[..read]),
                        }
                    }
                    let request = String::from_utf8_lossy(&request).to_lowercase();
                    let (status_line, body) = if !request.contains(&auth) {
                        ("401 Unauthorized", r#"{"error":"unauthorized"}"#.to_owned())
                    } else if request.starts_with("post /v1/sync") {
                        sync_calls.fetch_add(1, Ordering::SeqCst);
                        if completed_syncs.load(Ordering::SeqCst) < completable_syncs {
                            completed_syncs.fetch_add(1, Ordering::SeqCst);
                        }
                        ("202 Accepted", r#"{"status":"sync requested"}"#.to_owned())
                    } else if request.starts_with("get /v1/status") {
                        let calls = status_calls.fetch_add(1, Ordering::SeqCst);
                        let principal = if calls < mismatches {
                            "prin_bootstrap"
                        } else {
                            "prin_claimed"
                        };
                        let synced = completed_syncs.load(Ordering::SeqCst);
                        (
                            "200 OK",
                            format!(
                                r#"{{"config_hash":"h","principal_id":"{principal}","principal_status":"active","synced_once":true,"last_sync_at":"2026-06-12T00:00:{synced:02}Z"}}"#
                            ),
                        )
                    } else {
                        ("404 Not Found", r#"{"error":"not found"}"#.to_owned())
                    };
                    let response = format!(
                        "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len(),
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                }
            }
        });
        (base_url, sync_calls, handle)
    }

    fn barrier_client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(1))
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap()
    }

    #[tokio::test]
    async fn proxy_ack_waits_until_claimed_principal_is_applied() {
        let (base_url, sync_calls, server) = spawn_management_stub("test-key", 2, usize::MAX).await;
        let endpoint = ProxyManagementEndpoint {
            base_url,
            api_key: "test-key".to_owned(),
        };

        let ack = wait_for_proxy_ack(
            &barrier_client(),
            &endpoint,
            "prin_claimed",
            REASSIGN_FRESH_SYNCS,
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_millis(10),
        )
        .await;

        assert_eq!(ack, ProxyAck::Applied);
        assert!(
            sync_calls.load(std::sync::atomic::Ordering::SeqCst) >= REASSIGN_FRESH_SYNCS,
            "the barrier should poke an immediate sync for each fresh sync"
        );
        server.abort();
    }

    #[tokio::test]
    async fn proxy_ack_times_out_when_principal_never_applies() {
        let (base_url, _sync_calls, server) =
            spawn_management_stub("test-key", usize::MAX, usize::MAX).await;
        let endpoint = ProxyManagementEndpoint {
            base_url,
            api_key: "test-key".to_owned(),
        };

        let ack = wait_for_proxy_ack(
            &barrier_client(),
            &endpoint,
            "prin_claimed",
            REASSIGN_FRESH_SYNCS,
            Duration::from_millis(400),
            Duration::from_millis(200),
            Duration::from_millis(25),
        )
        .await;

        assert_eq!(ack, ProxyAck::TimedOut);
        server.abort();
    }

    #[tokio::test]
    async fn proxy_ack_waits_for_syncs_started_after_a_reassignment() {
        // The proxy already reports the right principal, as after a requester
        // or label change. One completed sync may have started before the
        // assignment committed, so it is not enough.
        let (base_url, sync_calls, server) = spawn_management_stub("test-key", 0, 1).await;
        let endpoint = ProxyManagementEndpoint {
            base_url,
            api_key: "test-key".to_owned(),
        };

        let reassigned = wait_for_proxy_ack(
            &barrier_client(),
            &endpoint,
            "prin_claimed",
            REASSIGN_FRESH_SYNCS,
            Duration::from_millis(200),
            Duration::from_millis(200),
            Duration::from_millis(10),
        )
        .await;
        let cold = wait_for_proxy_ack(
            &barrier_client(),
            &endpoint,
            "prin_claimed",
            COLD_CREATE_FRESH_SYNCS,
            Duration::from_millis(200),
            Duration::from_millis(200),
            Duration::from_millis(10),
        )
        .await;

        assert_eq!(reassigned, ProxyAck::TimedOut);
        assert_eq!(cold, ProxyAck::Applied);
        assert!(sync_calls.load(std::sync::atomic::Ordering::SeqCst) >= 2);
        server.abort();
    }

    #[tokio::test]
    async fn proxy_ack_reports_unavailable_management_api() {
        // Bind to grab a free port, then drop the listener so connections are
        // refused — the shape of a proxy image without the management API.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let endpoint = ProxyManagementEndpoint {
            base_url,
            api_key: "test-key".to_owned(),
        };

        let ack = wait_for_proxy_ack(
            &barrier_client(),
            &endpoint,
            "prin_claimed",
            REASSIGN_FRESH_SYNCS,
            Duration::from_secs(2),
            Duration::from_millis(300),
            Duration::from_millis(50),
        )
        .await;

        assert_eq!(ack, ProxyAck::ManagementUnavailable);
    }

    #[test]
    fn apply_proxy_env_does_not_add_api_host_to_no_proxy() {
        let mut spec = SandboxSpec::new("centaur-agent:latest")
            .env("CENTAUR_API_URL", "http://api:8080")
            .env("NO_PROXY", "custom.internal");

        apply_proxy_env(&mut spec, &resolved());

        for name in ["NO_PROXY", "no_proxy"] {
            let value = spec
                .env
                .iter()
                .find(|env| env.name == name)
                .map(|env| env.value.clone())
                .unwrap();
            assert!(
                !value.split(',').any(|host| host == "api"),
                "{name} should not contain the API host: {value}"
            );
            assert!(
                value.split(',').any(|host| host == "custom.internal"),
                "{name} should preserve explicit NO_PROXY extras: {value}"
            );
        }
    }

    #[test]
    fn apply_proxy_env_adds_otlp_endpoint_host_to_no_proxy() {
        let mut spec = SandboxSpec::new("centaur-agent:latest").env(
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            "http://laminar-app-server.laminar.svc.cluster.local:8000/v1/traces",
        );

        apply_proxy_env(&mut spec, &resolved());

        for name in ["NO_PROXY", "no_proxy"] {
            let value = spec
                .env
                .iter()
                .find(|env| env.name == name)
                .map(|env| env.value.clone())
                .unwrap();
            assert!(
                value
                    .split(',')
                    .any(|host| host == "laminar-app-server.laminar.svc.cluster.local"),
                "{name} should contain the OTLP endpoint host: {value}"
            );
        }
    }

    #[test]
    fn apply_proxy_env_adds_console_url() {
        let mut spec = SandboxSpec::new("centaur-agent:latest");
        let mut resolved = resolved();
        resolved.console_url = "http://console:3000/".to_owned();

        apply_proxy_env(&mut spec, &resolved);

        let value = spec
            .env
            .iter()
            .find(|env| env.name == CENTAUR_CONSOLE_URL_ENV)
            .map(|env| env.value.as_str());
        assert_eq!(value, Some("http://console:3000/"));
    }

    const ORPHAN_SWEEP_GRACE: Duration = Duration::from_secs(600);

    fn meta_labeled(sandbox_id: Option<&str>, age: Option<Duration>) -> ObjectMeta {
        let mut labels = BTreeMap::new();
        labels.insert(MANAGED_BY_LABEL.to_owned(), MANAGED_BY_VALUE.to_owned());
        if let Some(sandbox_id) = sandbox_id {
            labels.insert(SANDBOX_ID_LABEL.to_owned(), sandbox_id.to_owned());
        }
        ObjectMeta {
            name: Some("asbx-1-proxy".to_owned()),
            labels: Some(labels),
            creation_timestamp: age.map(|age| {
                k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
                    jiff::Timestamp::try_from(SystemTime::now() - age)
                        .expect("test timestamp should be representable"),
                )
            }),
            ..Default::default()
        }
    }

    fn live_sandboxes(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn orphan_sweep_deletes_only_resources_without_a_live_sandbox() {
        let now = SystemTime::now();
        let metadata = meta_labeled(Some("asbx-1"), Some(Duration::from_secs(700)));
        assert!(is_orphan_proxy_resource(
            &metadata,
            &live_sandboxes(&["asbx-2"]),
            now,
            ORPHAN_SWEEP_GRACE,
        ));
    }

    #[test]
    fn orphan_sweep_skips_resources_of_live_sandboxes() {
        let now = SystemTime::now();
        let metadata = meta_labeled(Some("asbx-1"), Some(Duration::from_secs(700)));
        assert!(!is_orphan_proxy_resource(
            &metadata,
            &live_sandboxes(&["asbx-1"]),
            now,
            ORPHAN_SWEEP_GRACE,
        ));
    }

    #[test]
    fn orphan_sweep_skips_resources_inside_the_grace_window() {
        let now = SystemTime::now();
        let metadata = meta_labeled(Some("asbx-1"), Some(Duration::from_secs(60)));
        assert!(!is_orphan_proxy_resource(
            &metadata,
            &live_sandboxes(&[]),
            now,
            ORPHAN_SWEEP_GRACE,
        ));
    }

    #[test]
    fn orphan_sweep_skips_resources_without_a_sandbox_label() {
        let now = SystemTime::now();
        let metadata = meta_labeled(None, Some(Duration::from_secs(700)));
        assert!(!is_orphan_proxy_resource(
            &metadata,
            &live_sandboxes(&[]),
            now,
            ORPHAN_SWEEP_GRACE,
        ));
    }

    #[test]
    fn orphan_sweep_skips_resources_without_a_creation_timestamp() {
        let now = SystemTime::now();
        let metadata = meta_labeled(Some("asbx-1"), None);
        assert!(!is_orphan_proxy_resource(
            &metadata,
            &live_sandboxes(&[]),
            now,
            ORPHAN_SWEEP_GRACE,
        ));
    }

    #[test]
    fn orphan_sweep_honors_configured_grace() {
        let now = SystemTime::now();
        let metadata = meta_labeled(Some("asbx-1"), Some(Duration::from_secs(700)));

        assert!(!is_orphan_proxy_resource(
            &metadata,
            &live_sandboxes(&[]),
            now,
            Duration::from_secs(800),
        ));
    }
}
