use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, SystemTime},
};

use async_trait::async_trait;
use centaur_sandbox_core::ResourceRequirements;
use k8s_openapi::{
    ByteString,
    api::core::v1::{
        Capabilities, Container, ContainerPort, EnvVar, HTTPGetAction, KeyToPath,
        LocalObjectReference, Pod, PodSecurityContext, PodSpec, Probe, SeccompProfile, Secret,
        SecurityContext, Toleration, Volume, VolumeMount,
    },
    apimachinery::pkg::{
        api::resource::Quantity, apis::meta::v1::ObjectMeta, util::intstr::IntOrString,
    },
};
use kube::{
    Api, Client,
    api::{DeleteParams, ListParams, Patch, PatchParams, PostParams},
};
use tracing::{info, warn};

use crate::{
    model::{pod_name_for_hand, secret_name_for_hand},
    store::{HandsError, HandsResult},
};

const HAND_LABEL: &str = "centaur.ai/workload";
const HAND_LABEL_VALUE: &str = "hand";
const HAND_ID_LABEL: &str = "centaur.ai/hand-id";
const MANAGED_BY_LABEL: &str = "centaur.ai/managed-by";
const MANAGED_BY_VALUE: &str = "api-rs";

/// Cluster Autoscaler treats bare pods and pods with `emptyDir` volumes as
/// unsafe to evict unless this annotation is `"true"`. Warm-pool hands set it
/// while unleased and clear/restore it when leased.
const SAFE_TO_EVICT_ANNOTATION: &str = "cluster-autoscaler.kubernetes.io/safe-to-evict";
/// Karpenter disruption-blocking annotation; held back while a hand is in the
/// warm pool and applied from `pod_annotations` once leased.
const KARPENTER_DO_NOT_DISRUPT_ANNOTATION: &str = "karpenter.sh/do-not-disrupt";

const HAND_PORT: u16 = 7070;
const HAND_HEALTH_PORT: u16 = 7071;
/// Loopback port where `centaur-hand` runs its built-in HTTP proxy forwarder
/// when `CENTAUR_HAND_EGRESS_PROXY` is configured.
const PROXY_TUNNEL_PORT: u16 = 8080;
const HAND_TOKEN_FILE: &str = "/var/run/centaur-hand/token";

/// What the pool can see of a hand's pod right now. Only `Gone` is proof that
/// the hand is unusable; `Unknown` must never destroy anything.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HandObservation {
    Pending,
    Ready { pod_ip: String },
    Gone,
    Unknown(String),
}

/// The Kubernetes operations the pool needs. Fakes in tests implement this
/// instead of talking to a cluster.
#[async_trait]
pub trait HandInfra: Send + Sync {
    /// Create the hand's Secret and pod. The durable row already exists in
    /// `creating`, and a failed create leaves resources [`Self::delete_hand`]
    /// finds by the hand's label.
    async fn create_hand(&self, id: &str) -> HandsResult<()>;
    async fn observe_hand(&self, id: &str) -> HandObservation;
    /// Patch a warm-pool hand pod's autoscaler annotations once it is claimed
    /// for a lease so cluster autoscalers stop treating it as freely evictable.
    async fn mark_pod_leased(&self, id: &str) -> HandsResult<()>;
    async fn read_token(&self, id: &str) -> HandsResult<String>;
    async fn delete_hand(&self, id: &str) -> HandsResult<()>;
    /// Delete hand pods and Secrets that no row owns, once they are older than
    /// `grace`.
    async fn sweep_orphans(&self, live: &BTreeSet<String>, grace: Duration) -> HandsResult<()>;
}

/// Configuration for the Kubernetes hand driver.
#[derive(Clone, Debug)]
pub struct HandK8sConfig {
    pub namespace: String,
    pub image: String,
    pub image_pull_policy: Option<String>,
    pub image_pull_secrets: Vec<String>,
    pub ca_cert_secret_name: String,
    pub ca_cert_secret_key: String,
    /// Shared multi-tenant `iron-proxy` URL (e.g. `http://<release>-codemode-iron-proxy:8080`).
    /// When set, the hand container enables its loopback proxy forwarder and
    /// routes HTTP(S) egress through it.
    pub egress_proxy_url: Option<String>,
    /// The hand container's resources.
    pub resources: Option<ResourceRequirements>,
    pub extra_env: BTreeMap<String, String>,
    pub node_selector: BTreeMap<String, String>,
    pub tolerations: Vec<Toleration>,
    pub runtime_class_name: Option<String>,
    pub priority_class_name: Option<String>,
    pub pod_annotations: BTreeMap<String, String>,
}

/// Kubernetes-backed hand lifecycle driver.
pub struct KubernetesHandInfra {
    client: Client,
    config: HandK8sConfig,
}

impl KubernetesHandInfra {
    #[must_use]
    pub fn new(client: Client, config: HandK8sConfig) -> Self {
        Self { client, config }
    }

    fn pods(&self) -> Api<Pod> {
        Api::namespaced(self.client.clone(), &self.config.namespace)
    }

    fn secrets(&self) -> Api<Secret> {
        Api::namespaced(self.client.clone(), &self.config.namespace)
    }

    fn labels(id: &str) -> BTreeMap<String, String> {
        BTreeMap::from([
            (MANAGED_BY_LABEL.to_owned(), MANAGED_BY_VALUE.to_owned()),
            (HAND_LABEL.to_owned(), HAND_LABEL_VALUE.to_owned()),
            (HAND_ID_LABEL.to_owned(), id.to_owned()),
        ])
    }
}

#[async_trait]
impl HandInfra for KubernetesHandInfra {
    async fn create_hand(&self, id: &str) -> HandsResult<()> {
        let labels = Self::labels(id);
        let pod_name = pod_name_for_hand(id);
        let secret_name = secret_name_for_hand(id);
        let hand_token = format!("hnd_{}", uuid::Uuid::new_v4().simple());

        let data = BTreeMap::from([(
            "token".to_owned(),
            ByteString(hand_token.as_bytes().to_vec()),
        )]);

        let secret = Secret {
            metadata: ObjectMeta {
                name: Some(secret_name.clone()),
                labels: Some(labels.clone()),
                ..Default::default()
            },
            data: Some(data),
            type_: Some("Opaque".to_owned()),
            ..Default::default()
        };
        if let Err(error) = self.secrets().create(&PostParams::default(), &secret).await {
            return Err(backend("create hand Secret", error));
        }

        let pod = build_pod(&self.config, &pod_name, &secret_name, &labels);
        if let Err(error) = self.pods().create(&PostParams::default(), &pod).await {
            let _ = self
                .secrets()
                .delete(&secret_name, &DeleteParams::default())
                .await;
            return Err(backend("create hand pod", error));
        }
        // The Secret is deleted with the hand, and the orphan sweep removes
        // one whose row is gone, so it needs no owner reference.
        Ok(())
    }

    async fn observe_hand(&self, id: &str) -> HandObservation {
        let pod = match self.pods().get(&pod_name_for_hand(id)).await {
            Ok(pod) => pod,
            Err(error) if is_not_found(&error) => return HandObservation::Gone,
            Err(error) => return HandObservation::Unknown(format!("get hand pod: {error}")),
        };
        if pod.metadata.deletion_timestamp.is_some() {
            return HandObservation::Gone;
        }
        let Some(status) = pod.status else {
            return HandObservation::Pending;
        };
        if status.phase.as_deref().is_some_and(|phase| {
            phase.eq_ignore_ascii_case("failed") || phase.eq_ignore_ascii_case("succeeded")
        }) {
            return HandObservation::Gone;
        }
        // Hand pods never restart a container (`restartPolicy: Never`), so a
        // terminated hand container is permanent.
        if any_container_terminated(&status) {
            return HandObservation::Gone;
        }
        let ready = status.conditions.as_ref().is_some_and(|conditions| {
            conditions
                .iter()
                .any(|condition| condition.type_ == "Ready" && condition.status == "True")
        });
        let pod_ip = status.pod_ip.filter(|ip| !ip.trim().is_empty());
        match (ready, pod_ip) {
            (true, Some(pod_ip)) => HandObservation::Ready { pod_ip },
            _ => HandObservation::Pending,
        }
    }

    async fn mark_pod_leased(&self, id: &str) -> HandsResult<()> {
        let pod_name = pod_name_for_hand(id);
        let patch = lease_pod_annotation_patch(&self.config.pod_annotations);
        self.pods()
            .patch(&pod_name, &PatchParams::default(), &Patch::Merge(&patch))
            .await
            .map_err(|error| backend("patch hand pod annotations for lease", error))?;
        Ok(())
    }

    async fn read_token(&self, id: &str) -> HandsResult<String> {
        self.secrets()
            .get(&secret_name_for_hand(id))
            .await
            .map_err(|error| backend("read hand Secret", error))?
            .data
            .as_ref()
            .and_then(|data| data.get("token"))
            .map(|value| String::from_utf8_lossy(&value.0).into_owned())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| HandsError::Backend("hand Secret has no token".to_owned()))
    }

    async fn delete_hand(&self, id: &str) -> HandsResult<()> {
        let mut failures = Vec::new();
        let pod_name = pod_name_for_hand(id);
        match self
            .pods()
            .delete(&pod_name, &DeleteParams::default())
            .await
        {
            Ok(_) => {}
            Err(error) if is_not_found(&error) => {}
            Err(error) => failures.push(format!("delete pod {pod_name}: {error}")),
        }
        let secret_name = secret_name_for_hand(id);
        match self
            .secrets()
            .delete(&secret_name, &DeleteParams::default())
            .await
        {
            Ok(_) => {}
            Err(error) if is_not_found(&error) => {}
            Err(error) => failures.push(format!("delete Secret {secret_name}: {error}")),
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(HandsError::Backend(failures.join("; ")))
        }
    }

    /// Delete hand pods and Secrets that no row owns once they are older than
    /// `grace`. Objects already being deleted are left alone.
    async fn sweep_orphans(&self, live: &BTreeSet<String>, grace: Duration) -> HandsResult<()> {
        let now = SystemTime::now();
        let orphan = |metadata: &ObjectMeta| -> Option<(String, String)> {
            let id = metadata.labels.as_ref()?.get(HAND_ID_LABEL)?.clone();
            let name = metadata.name.clone()?;
            (metadata.deletion_timestamp.is_none()
                && !live.contains(&id)
                && old_enough(metadata, now, grace))
            .then_some((id, name))
        };
        let selector = ListParams::default().labels(&format!("{HAND_LABEL}={HAND_LABEL_VALUE}"));

        let pods = self
            .pods()
            .list(&selector)
            .await
            .map_err(|error| backend("list hand pods", error))?;
        for (id, name) in pods.items.iter().filter_map(|pod| orphan(&pod.metadata)) {
            match self.pods().delete(&name, &DeleteParams::default()).await {
                Ok(_) => info!(%id, %name, "deleted orphaned hand pod"),
                Err(error) if is_not_found(&error) => {}
                Err(error) => warn!(%name, %error, "failed to delete orphaned hand pod"),
            }
        }

        let secrets = self
            .secrets()
            .list(&selector)
            .await
            .map_err(|error| backend("list hand Secrets", error))?;
        for (id, name) in secrets
            .items
            .iter()
            .filter_map(|secret| orphan(&secret.metadata))
        {
            match self.secrets().delete(&name, &DeleteParams::default()).await {
                Ok(_) => info!(%id, %name, "deleted orphaned hand Secret"),
                Err(error) if is_not_found(&error) => {}
                Err(error) => warn!(%name, %error, "failed to delete orphaned hand Secret"),
            }
        }
        Ok(())
    }
}

fn build_pod(
    config: &HandK8sConfig,
    pod_name: &str,
    secret_name: &str,
    labels: &BTreeMap<String, String>,
) -> Pod {
    let annotations = warm_pod_annotations(&config.pod_annotations);
    Pod {
        metadata: ObjectMeta {
            name: Some(pod_name.to_owned()),
            labels: Some(labels.clone()),
            annotations: Some(annotations),
            ..Default::default()
        },
        spec: Some(PodSpec {
            automount_service_account_token: Some(false),
            share_process_namespace: Some(false),
            restart_policy: Some("Never".to_owned()),
            image_pull_secrets: (!config.image_pull_secrets.is_empty()).then(|| {
                config
                    .image_pull_secrets
                    .iter()
                    .map(|name| LocalObjectReference { name: name.clone() })
                    .collect()
            }),
            node_selector: (!config.node_selector.is_empty()).then(|| config.node_selector.clone()),
            tolerations: (!config.tolerations.is_empty()).then(|| config.tolerations.clone()),
            runtime_class_name: clean(config.runtime_class_name.as_deref()),
            priority_class_name: clean(config.priority_class_name.as_deref()),
            security_context: Some(PodSecurityContext {
                fs_group: Some(1001),
                fs_group_change_policy: Some("OnRootMismatch".to_owned()),
                ..Default::default()
            }),
            containers: vec![hand_container(config)],
            volumes: Some(vec![
                secret_volume(
                    "hand-token",
                    secret_name,
                    &[KeyToPath {
                        key: "token".to_owned(),
                        path: "token".to_owned(),
                        ..Default::default()
                    }],
                ),
                // Public CA certificate only so clients inside the hand trust
                // TLS MITM from the shared multi-tenant iron-proxy; the CA key
                // is never mounted into hand pods.
                secret_volume(
                    "hand-ca",
                    &config.ca_cert_secret_name,
                    &[KeyToPath {
                        key: config.ca_cert_secret_key.clone(),
                        path: "ca.crt".to_owned(),
                        ..Default::default()
                    }],
                ),
            ]),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn hand_container(config: &HandK8sConfig) -> Container {
    let mut env_vars = BTreeMap::new();
    for (name, value) in [
        ("CENTAUR_HAND_LISTEN", format!("0.0.0.0:{HAND_PORT}")),
        (
            "CENTAUR_HAND_HEALTH_LISTEN",
            format!("0.0.0.0:{HAND_HEALTH_PORT}"),
        ),
        ("CENTAUR_HAND_TOKEN_FILE", HAND_TOKEN_FILE.to_owned()),
        ("CENTAUR_HAND_WORKSPACE", "/home/agent/workspace".to_owned()),
    ] {
        env_vars.insert(name.to_owned(), env(name, &value));
    }
    if let Some(egress_proxy_url) = clean(config.egress_proxy_url.as_deref()) {
        let proxy_url = format!("http://127.0.0.1:{PROXY_TUNNEL_PORT}");
        for (name, value) in [
            ("CENTAUR_HAND_EGRESS_PROXY", egress_proxy_url),
            ("HTTP_PROXY", proxy_url.clone()),
            ("HTTPS_PROXY", proxy_url.clone()),
            ("http_proxy", proxy_url.clone()),
            ("https_proxy", proxy_url),
            ("NO_PROXY", "localhost,127.0.0.1".to_owned()),
            ("no_proxy", "localhost,127.0.0.1".to_owned()),
        ] {
            env_vars.insert(name.to_owned(), env(name, &value));
        }
    }
    for (name, value) in &config.extra_env {
        env_vars.insert(name.clone(), env(name, value));
    }
    Container {
        name: "hand".to_owned(),
        image: Some(config.image.clone()),
        image_pull_policy: config.image_pull_policy.clone(),
        env: Some(env_vars.into_values().collect()),
        ports: Some(vec![
            container_port("hand", HAND_PORT),
            container_port("health", HAND_HEALTH_PORT),
        ]),
        readiness_probe: Some(Probe {
            http_get: Some(HTTPGetAction {
                path: Some("/healthz".to_owned()),
                port: IntOrString::Int(i32::from(HAND_HEALTH_PORT)),
                ..Default::default()
            }),
            period_seconds: Some(2),
            failure_threshold: Some(30),
            ..Default::default()
        }),
        security_context: Some(SecurityContext {
            allow_privilege_escalation: Some(false),
            capabilities: Some(Capabilities {
                drop: Some(vec!["ALL".to_owned()]),
                ..Default::default()
            }),
            run_as_group: Some(1001),
            run_as_non_root: Some(true),
            run_as_user: Some(1001),
            seccomp_profile: Some(SeccompProfile {
                type_: "RuntimeDefault".to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        }),
        volume_mounts: Some(vec![
            volume_mount("hand-token", "/var/run/centaur-hand", true),
            volume_mount("hand-ca", "/etc/centaur-hand", true),
        ]),
        resources: config.resources.as_ref().and_then(container_resources),
        ..Default::default()
    }
}

fn old_enough(metadata: &ObjectMeta, now: SystemTime, grace: Duration) -> bool {
    let Some(created) = &metadata.creation_timestamp else {
        return false;
    };
    now.duration_since(SystemTime::from(created.0))
        .is_ok_and(|age| age >= grace)
}

fn is_not_found(error: &kube::Error) -> bool {
    matches!(error, kube::Error::Api(api_error) if api_error.code == 404)
}

fn backend(operation: &str, error: impl std::fmt::Display) -> HandsError {
    HandsError::Backend(format!("{operation}: {error}"))
}

fn clean(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn env(name: &str, value: &str) -> EnvVar {
    EnvVar {
        name: name.to_owned(),
        value: Some(value.to_owned()),
        ..Default::default()
    }
}

fn container_port(name: &str, port: u16) -> ContainerPort {
    ContainerPort {
        name: Some(name.to_owned()),
        container_port: i32::from(port),
        ..Default::default()
    }
}

fn container_resources(
    resources: &ResourceRequirements,
) -> Option<k8s_openapi::api::core::v1::ResourceRequirements> {
    (!resources.is_empty()).then(|| k8s_openapi::api::core::v1::ResourceRequirements {
        claims: None,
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

fn volume_mount(name: &str, mount_path: &str, read_only: bool) -> VolumeMount {
    VolumeMount {
        name: name.to_owned(),
        mount_path: mount_path.to_owned(),
        read_only: read_only.then_some(true),
        ..Default::default()
    }
}

fn secret_volume(name: &str, secret_name: &str, items: &[KeyToPath]) -> Volume {
    Volume {
        name: name.to_owned(),
        secret: Some(k8s_openapi::api::core::v1::SecretVolumeSource {
            secret_name: Some(secret_name.to_owned()),
            items: Some(items.to_vec()),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Annotations for an unleased warm-pool hand pod: keeps non-autoscaler
/// operator annotations, omits `karpenter.sh/do-not-disrupt`, and marks the
/// pod `cluster-autoscaler.kubernetes.io/safe-to-evict: "true"` so autoscalers
/// can consolidate idle warm-pool nodes.
fn warm_pod_annotations(configured: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut annotations = configured.clone();
    annotations.remove(KARPENTER_DO_NOT_DISRUPT_ANNOTATION);
    annotations.insert(SAFE_TO_EVICT_ANNOTATION.to_owned(), "true".to_owned());
    annotations
}

/// Merge patch applied to a hand pod when it transitions from the warm pool to
/// a lease: removes `safe-to-evict: "true"` (or restores the operator's
/// configured value) and applies `karpenter.sh/do-not-disrupt` if configured.
fn lease_pod_annotation_patch(configured: &BTreeMap<String, String>) -> serde_json::Value {
    let mut annotations = serde_json::Map::new();
    match configured.get(SAFE_TO_EVICT_ANNOTATION) {
        Some(value) => {
            annotations.insert(
                SAFE_TO_EVICT_ANNOTATION.to_owned(),
                serde_json::Value::String(value.clone()),
            );
        }
        None => {
            annotations.insert(SAFE_TO_EVICT_ANNOTATION.to_owned(), serde_json::Value::Null);
        }
    }
    if let Some(value) = configured.get(KARPENTER_DO_NOT_DISRUPT_ANNOTATION) {
        annotations.insert(
            KARPENTER_DO_NOT_DISRUPT_ANNOTATION.to_owned(),
            serde_json::Value::String(value.clone()),
        );
    }
    serde_json::json!({
        "metadata": {
            "annotations": annotations,
        }
    })
}

/// Whether any container of the pod has terminated.
fn any_container_terminated(status: &k8s_openapi::api::core::v1::PodStatus) -> bool {
    status.container_statuses.as_ref().is_some_and(|statuses| {
        statuses.iter().any(|container| {
            container
                .state
                .as_ref()
                .is_some_and(|state| state.terminated.is_some())
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::new_hand_id;

    fn test_config(egress_proxy_url: Option<&str>) -> HandK8sConfig {
        HandK8sConfig {
            namespace: "centaur".to_owned(),
            image: "centaur-hand:latest".to_owned(),
            image_pull_policy: None,
            image_pull_secrets: Vec::new(),
            ca_cert_secret_name: "centaur-firewall-ca".to_owned(),
            ca_cert_secret_key: "ca-cert.pem".to_owned(),
            egress_proxy_url: egress_proxy_url.map(ToOwned::to_owned),
            resources: None,
            extra_env: BTreeMap::new(),
            node_selector: BTreeMap::new(),
            tolerations: Vec::new(),
            runtime_class_name: None,
            priority_class_name: None,
            pod_annotations: BTreeMap::new(),
        }
    }

    #[test]
    fn a_terminated_container_makes_the_hand_gone() {
        use k8s_openapi::api::core::v1::{
            ContainerState, ContainerStateRunning, ContainerStateTerminated, ContainerStatus,
            PodStatus,
        };
        let container = |name: &str, terminated: bool| ContainerStatus {
            name: name.to_owned(),
            state: Some(ContainerState {
                running: (!terminated).then(ContainerStateRunning::default),
                terminated: terminated.then(|| ContainerStateTerminated {
                    exit_code: 137,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let status = |statuses| PodStatus {
            container_statuses: Some(statuses),
            ..Default::default()
        };
        assert!(!any_container_terminated(&status(vec![container(
            "hand", false
        )])));
        assert!(any_container_terminated(&status(vec![container(
            "hand", true
        )])));
    }

    #[test]
    fn build_pod_has_single_hand_container_public_ca_and_conditional_proxy_env() {
        let labels = KubernetesHandInfra::labels("hnd_abc");
        let with_proxy = build_pod(
            &test_config(Some("http://centaur-codemode-iron-proxy:8080")),
            "hand-hnd-abc",
            "hand-hnd-abc-secret",
            &labels,
        );
        let spec = with_proxy.spec.as_ref().expect("pod spec");
        assert_eq!(spec.containers.len(), 1);
        assert_eq!(spec.containers[0].name, "hand");

        let volume_names: Vec<&str> = spec
            .volumes
            .as_ref()
            .expect("volumes")
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert_eq!(volume_names, vec!["hand-token", "hand-ca"]);

        let env_map: BTreeMap<&str, &str> = spec.containers[0]
            .env
            .as_ref()
            .expect("env")
            .iter()
            .map(|e| (e.name.as_str(), e.value.as_deref().unwrap_or("")))
            .collect();
        assert_eq!(
            env_map.get("CENTAUR_HAND_EGRESS_PROXY"),
            Some(&"http://centaur-codemode-iron-proxy:8080")
        );
        assert_eq!(env_map.get("HTTP_PROXY"), Some(&"http://127.0.0.1:8080"));
        assert_eq!(env_map.get("HTTPS_PROXY"), Some(&"http://127.0.0.1:8080"));
        assert_eq!(env_map.get("http_proxy"), Some(&"http://127.0.0.1:8080"));
        assert_eq!(env_map.get("https_proxy"), Some(&"http://127.0.0.1:8080"));
        assert_eq!(env_map.get("NO_PROXY"), Some(&"localhost,127.0.0.1"));
        assert_eq!(env_map.get("no_proxy"), Some(&"localhost,127.0.0.1"));

        let without_proxy = build_pod(
            &test_config(None),
            "hand-hnd-abc",
            "hand-hnd-abc-secret",
            &labels,
        );
        let env_map: BTreeMap<&str, &str> = without_proxy.spec.as_ref().unwrap().containers[0]
            .env
            .as_ref()
            .unwrap()
            .iter()
            .map(|e| (e.name.as_str(), e.value.as_deref().unwrap_or("")))
            .collect();
        assert!(!env_map.contains_key("CENTAUR_HAND_EGRESS_PROXY"));
        assert!(!env_map.contains_key("HTTP_PROXY"));
        assert!(!env_map.contains_key("HTTPS_PROXY"));
    }

    #[test]
    fn hand_ids_become_dns_label_safe_pod_names() {
        let id = new_hand_id();
        let pod = pod_name_for_hand(&id);
        assert!(id.starts_with("hnd_"));
        assert!(pod.starts_with("hand-hnd-"));
        assert!(!pod.contains('_'));
        assert!(pod.len() <= 63);
        assert_eq!(secret_name_for_hand(&id), format!("{pod}-secret"));
    }

    #[test]
    fn pod_name_keeps_spaces_out_of_label_values() {
        let id = new_hand_id();
        let labels = KubernetesHandInfra::labels(&id);
        assert_eq!(labels.get(HAND_ID_LABEL), Some(&id));
    }

    #[test]
    fn warm_pool_hands_are_safe_to_evict_and_leased_hands_restore_protection() {
        let empty = BTreeMap::new();
        let warm_default = warm_pod_annotations(&empty);
        assert_eq!(
            warm_default
                .get(SAFE_TO_EVICT_ANNOTATION)
                .map(String::as_str),
            Some("true")
        );
        assert!(!warm_default.contains_key(KARPENTER_DO_NOT_DISRUPT_ANNOTATION));
        assert_eq!(
            lease_pod_annotation_patch(&empty),
            serde_json::json!({
                "metadata": {
                    "annotations": {
                        "cluster-autoscaler.kubernetes.io/safe-to-evict": null
                    }
                }
            })
        );

        let configured = BTreeMap::from([
            ("example.com/custom".to_owned(), "keep".to_owned()),
            (SAFE_TO_EVICT_ANNOTATION.to_owned(), "false".to_owned()),
            (
                KARPENTER_DO_NOT_DISRUPT_ANNOTATION.to_owned(),
                "true".to_owned(),
            ),
        ]);
        let warm_configured = warm_pod_annotations(&configured);
        assert_eq!(
            warm_configured
                .get("example.com/custom")
                .map(String::as_str),
            Some("keep")
        );
        assert_eq!(
            warm_configured
                .get(SAFE_TO_EVICT_ANNOTATION)
                .map(String::as_str),
            Some("true")
        );
        assert!(!warm_configured.contains_key(KARPENTER_DO_NOT_DISRUPT_ANNOTATION));
        assert_eq!(
            lease_pod_annotation_patch(&configured),
            serde_json::json!({
                "metadata": {
                    "annotations": {
                        "cluster-autoscaler.kubernetes.io/safe-to-evict": "false",
                        "karpenter.sh/do-not-disrupt": "true"
                    }
                }
            })
        );
    }
}
