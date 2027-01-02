//! Single-container Kubernetes `batch/v1` `Job` backend for Python workflows.
//!
//! Each workflow task runs in an isolated `Job` (`backoffLimit: 0`,
//! `restartPolicy: Never`) executing `python3 /usr/local/bin/workflow-host` with
//! stdin/stdout/stderr attached via `pods.attach()`. When a shared multi-tenant
//! `iron-proxy` and turn-token signer are configured, each Job receives a signed
//! turn token scoped to the workflow's principal (`mcp: false`, empty tool
//! allowlist) mounted read-only from a per-Job `Secret`, plus the public CA
//! certificate so outbound HTTP/HTTPS traffic can route through the shared proxy.

use std::{
    collections::{BTreeMap, HashMap},
    pin::Pin,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use centaur_codemode_protocol::token::TurnTokenSigner;
use centaur_sandbox_core::{
    MountKind, ObservedSandbox, ResourceRequirements, SandboxBackend, SandboxError, SandboxHandle,
    SandboxId, SandboxIo, SandboxResult, SandboxSpec, SandboxStatus,
};
use k8s_openapi::{
    ByteString,
    api::{
        batch::v1::{Job, JobSpec},
        core::v1::{
            Capabilities, Container, EmptyDirVolumeSource, EnvVar as K8sEnvVar,
            HostPathVolumeSource, KeyToPath, LocalObjectReference,
            PersistentVolumeClaimVolumeSource, Pod, PodSecurityContext, PodSpec, PodTemplateSpec,
            ResourceClaim as K8sResourceClaim, ResourceRequirements as K8sResourceRequirements,
            SeccompProfile, Secret, SecretVolumeSource, SecurityContext, Toleration, Volume,
            VolumeMount,
        },
    },
    apimachinery::pkg::{
        api::resource::Quantity,
        apis::meta::v1::{ObjectMeta, OwnerReference},
    },
};
use kube::{
    Api, Client, Error as KubeError,
    api::{AttachParams, DeleteParams, ListParams, PostParams},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    time::{Instant, sleep},
};
use tracing::warn;
use uuid::Uuid;

const BACKEND_NAME: &str = "workflow-job";
const CONTAINER_NAME: &str = "workflow-host";
const COMPONENT_LABEL: &str = "centaur.ai/component";
const COMPONENT_VALUE: &str = "workflow-run";
const MANAGED_BY_LABEL: &str = "centaur.ai/managed-by";
const MANAGED_BY_VALUE: &str = "api-rs";
const WORKFLOW_JOB_LABEL: &str = "centaur.ai/workflow-job";
const WORKFLOW_CA_MOUNT_DIR: &str = "/etc/centaur-workflow";
const WORKFLOW_CA_FILENAME: &str = "ca.crt";
const WORKFLOW_CA_CERT_PATH: &str = "/etc/centaur-workflow/ca.crt";
const WORKFLOW_EGRESS_TOKEN_MOUNT_DIR: &str = "/var/run/centaur-workflow";
const WORKFLOW_EGRESS_TOKEN_FILENAME: &str = "egress-token";
const WORKFLOW_EGRESS_TOKEN_PATH: &str = "/var/run/centaur-workflow/egress-token";
const WORKFLOW_EGRESS_TOKEN_SECRET_KEY: &str = "token";
const WORKFLOW_HOST_SCRIPT: &str = "/usr/local/bin/workflow-host";
const DEFAULT_READY_TIMEOUT: Duration = Duration::from_secs(90);
const READY_POLL_INTERVAL: Duration = Duration::from_millis(250);
const DEFAULT_ACTIVE_DEADLINE_SECONDS: i64 = 3600;
const DEFAULT_TTL_SECONDS_AFTER_FINISHED: i32 = 300;
const DEFAULT_TERMINATION_GRACE_PERIOD_SECONDS: i64 = 5;
/// Capacity of each attach stdin/stdout pipe. kube-rs services an attach
/// connection from one loop that blocks while a pipe is full, so its 1 KiB
/// default lets a modest burst of output in one direction stall the other.
const ATTACH_STREAM_BUF_SIZE: usize = 1024 * 1024;
const FAIL_FAST_WAITING_REASONS: &[&str] = &[
    "ErrImagePull",
    "ImagePullBackOff",
    "CrashLoopBackOff",
    "CreateContainerConfigError",
    "CreateContainerError",
    "InvalidImageName",
];

#[derive(Clone, Debug)]
pub struct WorkflowJobConfig {
    pub namespace: String,
    pub image_pull_policy: Option<String>,
    pub image_pull_secrets: Vec<String>,
    pub node_selector: BTreeMap<String, String>,
    pub tolerations: Vec<Toleration>,
    pub runtime_class_name: Option<String>,
    pub priority_class_name: Option<String>,
    pub host_users: Option<bool>,
    pub pod_annotations: BTreeMap<String, String>,
    pub egress_proxy_url: Option<String>,
    pub ca_cert_secret_name: Option<String>,
    pub ca_cert_secret_key: String,
    pub token_signer: Option<Arc<TurnTokenSigner>>,
    pub ready_timeout: Duration,
    pub active_deadline_seconds: i64,
    pub ttl_seconds_after_finished: i32,
}

impl WorkflowJobConfig {
    pub fn new(namespace: impl Into<String>) -> Self {
        Self {
            namespace: namespace.into(),
            image_pull_policy: None,
            image_pull_secrets: Vec::new(),
            node_selector: BTreeMap::new(),
            tolerations: Vec::new(),
            runtime_class_name: None,
            priority_class_name: None,
            host_users: None,
            pod_annotations: BTreeMap::new(),
            egress_proxy_url: None,
            ca_cert_secret_name: None,
            ca_cert_secret_key: "ca-cert.pem".to_owned(),
            token_signer: None,
            ready_timeout: DEFAULT_READY_TIMEOUT,
            active_deadline_seconds: DEFAULT_ACTIVE_DEADLINE_SECONDS,
            ttl_seconds_after_finished: DEFAULT_TTL_SECONDS_AFTER_FINISHED,
        }
    }
}

pub struct WorkflowJobBackend {
    client: Client,
    config: WorkflowJobConfig,
    pod_names: Mutex<HashMap<SandboxId, String>>,
}

impl WorkflowJobBackend {
    pub fn new(client: Client, config: WorkflowJobConfig) -> Self {
        Self {
            client,
            config,
            pod_names: Mutex::new(HashMap::new()),
        }
    }

    fn jobs(&self) -> Api<Job> {
        Api::namespaced(self.client.clone(), &self.config.namespace)
    }

    fn pods(&self) -> Api<Pod> {
        Api::namespaced(self.client.clone(), &self.config.namespace)
    }

    fn secrets(&self) -> Api<Secret> {
        Api::namespaced(self.client.clone(), &self.config.namespace)
    }

    async fn find_job_pod(&self, id: &SandboxId) -> SandboxResult<Option<Pod>> {
        let lp = ListParams::default().labels(&format!("{WORKFLOW_JOB_LABEL}={}", id.as_str()));
        let list = self
            .pods()
            .list(&lp)
            .await
            .map_err(|err| map_kube_error("list workflow job pods", err))?;
        Ok(list.items.into_iter().next())
    }

    async fn wait_for_pod_running(&self, id: &SandboxId) -> SandboxResult<String> {
        let deadline = Instant::now() + self.config.ready_timeout;
        loop {
            if let Some(pod) = self.find_job_pod(id).await? {
                if let Some(failure) = pod_startup_failure(&pod) {
                    return Err(SandboxError::backend(format!(
                        "workflow job {} failed during startup: {failure}",
                        id.as_str()
                    )));
                }
                if is_pod_container_running(&pod)
                    && let Some(pod_name) = pod.metadata.name
                {
                    return Ok(pod_name);
                }
            }
            if Instant::now() >= deadline {
                return Err(SandboxError::backend(format!(
                    "timed out after {}s waiting for workflow job {} pod to start",
                    self.config.ready_timeout.as_secs(),
                    id.as_str()
                )));
            }
            sleep(READY_POLL_INTERVAL).await;
        }
    }

    async fn delete_job(&self, id: &SandboxId) -> SandboxResult<()> {
        self.pod_names
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(id);
        let job_res = match self
            .jobs()
            .delete(id.as_str(), &DeleteParams::background())
            .await
        {
            Ok(_) => Ok(()),
            Err(KubeError::Api(status)) if status.is_not_found() => Ok(()),
            Err(err) => Err(map_kube_error("delete workflow job", err)),
        };
        let secret_res = match self
            .secrets()
            .delete(&egress_secret_name(id), &DeleteParams::default())
            .await
        {
            Ok(_) => Ok(()),
            Err(KubeError::Api(status)) if status.is_not_found() => Ok(()),
            Err(err) => Err(map_kube_error("delete workflow egress secret", err)),
        };
        job_res.and(secret_res)
    }

    async fn resolve_pod_name(&self, id: &SandboxId) -> SandboxResult<String> {
        if let Some(name) = self
            .pod_names
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(id)
            .cloned()
        {
            return Ok(name);
        }
        let pod = self
            .find_job_pod(id)
            .await?
            .ok_or_else(|| SandboxError::NotFound(id.as_str().to_owned()))?;
        pod.metadata
            .name
            .ok_or_else(|| SandboxError::NotFound(id.as_str().to_owned()))
    }
}

#[async_trait]
impl SandboxBackend for WorkflowJobBackend {
    fn name(&self) -> &'static str {
        BACKEND_NAME
    }

    async fn create(&self, spec: SandboxSpec) -> SandboxResult<SandboxHandle> {
        let id = SandboxId::new(format!(
            "wfj-{}",
            &Uuid::new_v4().simple().to_string()[..16]
        ));
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|err| SandboxError::backend(format!("system clock before epoch: {err}")))?
            .as_secs() as i64;
        let built = build_workflow_job(&id, &spec, &self.config, now)?;
        let created_job = self
            .jobs()
            .create(&PostParams::default(), &built.job)
            .await
            .map_err(|err| map_kube_error("create workflow job", err))?;

        if let Some(mut secret) = built.egress_secret {
            attach_job_owner_reference(&mut secret, &created_job);
            if let Err(err) = self.secrets().create(&PostParams::default(), &secret).await {
                if let Err(cleanup_err) = self.delete_job(&id).await {
                    warn!(
                        job_id = %id.as_str(),
                        error = %cleanup_err,
                        "failed to delete workflow job after egress secret creation failure"
                    );
                }
                return Err(map_kube_error("create workflow egress secret", err));
            }
        }

        match self.wait_for_pod_running(&id).await {
            Ok(pod_name) => {
                self.pod_names
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(id.clone(), pod_name);
                Ok(SandboxHandle::new(id, BACKEND_NAME))
            }
            Err(err) => {
                if let Err(cleanup_err) = self.delete_job(&id).await {
                    warn!(
                        job_id = %id.as_str(),
                        error = %cleanup_err,
                        "failed to delete workflow job after startup failure"
                    );
                }
                Err(err)
            }
        }
    }

    async fn open_io(&self, id: &SandboxId) -> SandboxResult<SandboxIo> {
        let pod_name = self.resolve_pod_name(id).await?;
        let params = workflow_attach_params();
        let mut attached = self
            .pods()
            .attach(&pod_name, &params)
            .await
            .map_err(|err| map_kube_error("attach workflow job pod", err))?;
        let stdin = attached
            .stdin()
            .map(|stream| Box::pin(stream) as Pin<Box<dyn AsyncWrite + Send>>)
            .ok_or_else(|| SandboxError::io("stdin was not attached"))?;
        let stdout = attached
            .stdout()
            .map(|stream| Box::pin(stream) as Pin<Box<dyn AsyncRead + Send>>)
            .ok_or_else(|| SandboxError::io("stdout was not attached"))?;
        let stderr = attached
            .stderr()
            .map(|stream| Box::pin(stream) as Pin<Box<dyn AsyncRead + Send>>)
            .ok_or_else(|| SandboxError::io("stderr was not attached"))?;
        Ok(SandboxIo::with_guard(stdin, stdout, stderr, attached))
    }

    async fn status(&self, id: &SandboxId) -> SandboxResult<SandboxStatus> {
        let Some(job) = self
            .jobs()
            .get_opt(id.as_str())
            .await
            .map_err(|err| map_kube_error("get workflow job", err))?
        else {
            return Ok(SandboxStatus::Gone);
        };
        if job.metadata.deletion_timestamp.is_some()
            || job
                .status
                .as_ref()
                .is_some_and(|s| s.succeeded.unwrap_or(0) > 0 || s.failed.unwrap_or(0) > 0)
        {
            return Ok(SandboxStatus::Stopped);
        }
        Ok(match self.find_job_pod(id).await? {
            Some(pod) if is_pod_container_running(&pod) => SandboxStatus::Running,
            _ => SandboxStatus::Created,
        })
    }

    async fn observe(&self, id: &SandboxId) -> SandboxResult<ObservedSandbox> {
        Ok(ObservedSandbox::new(
            id.clone(),
            BACKEND_NAME,
            self.status(id).await?,
        ))
    }

    async fn list_observed(&self) -> SandboxResult<Vec<ObservedSandbox>> {
        // Kubernetes ttlSecondsAfterFinished + activeDeadlineSeconds handle Job GC.
        Ok(Vec::new())
    }

    async fn stop(&self, id: &SandboxId) -> SandboxResult<()> {
        self.delete_job(id).await
    }

    async fn pause(&self, _id: &SandboxId) -> SandboxResult<()> {
        Err(SandboxError::Unsupported {
            backend: BACKEND_NAME,
            operation: "pause",
        })
    }

    async fn resume(&self, _id: &SandboxId) -> SandboxResult<()> {
        Err(SandboxError::Unsupported {
            backend: BACKEND_NAME,
            operation: "resume",
        })
    }
}

pub fn workflow_job_backend(client: Client, config: WorkflowJobConfig) -> Arc<dyn SandboxBackend> {
    Arc::new(WorkflowJobBackend::new(client, config))
}

fn workflow_attach_params() -> AttachParams {
    AttachParams::default()
        .container(CONTAINER_NAME.to_owned())
        .stdin(true)
        .stdout(true)
        .stderr(true)
        .tty(false)
        .max_stdin_buf_size(ATTACH_STREAM_BUF_SIZE)
        .max_stdout_buf_size(ATTACH_STREAM_BUF_SIZE)
}

pub(crate) struct BuiltWorkflowJob {
    pub(crate) job: Job,
    pub(crate) egress_secret: Option<Secret>,
}

fn egress_secret_name(id: &SandboxId) -> String {
    format!("{}-egress", id.as_str())
}

fn attach_job_owner_reference(secret: &mut Secret, job: &Job) {
    let (Some(name), Some(uid)) = (job.metadata.name.as_deref(), job.metadata.uid.as_deref())
    else {
        return;
    };
    secret.metadata.owner_references = Some(vec![OwnerReference {
        api_version: "batch/v1".to_owned(),
        kind: "Job".to_owned(),
        name: name.to_owned(),
        uid: uid.to_owned(),
        controller: Some(true),
        block_owner_deletion: None,
    }]);
}

pub(crate) fn build_workflow_job(
    id: &SandboxId,
    spec: &SandboxSpec,
    config: &WorkflowJobConfig,
    now_unix_secs: i64,
) -> SandboxResult<BuiltWorkflowJob> {
    let mut labels = spec.labels.clone();
    labels.insert(COMPONENT_LABEL.to_owned(), COMPONENT_VALUE.to_owned());
    labels.insert(MANAGED_BY_LABEL.to_owned(), MANAGED_BY_VALUE.to_owned());
    labels.insert(WORKFLOW_JOB_LABEL.to_owned(), id.as_str().to_owned());

    let mut env_map: BTreeMap<String, String> = BTreeMap::new();
    for entry in &spec.env {
        env_map.insert(entry.name.clone(), entry.value.clone());
    }

    let egress_proxy_url = config
        .egress_proxy_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty());
    let ca_secret_name = config
        .ca_cert_secret_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty());

    let mut egress_secret: Option<Secret> = None;
    if let (Some(proxy_url), Some(signer), Some(principal)) = (
        egress_proxy_url,
        config.token_signer.as_deref(),
        spec.iron_control_principal
            .as_deref()
            .map(str::trim)
            .filter(|principal| !principal.is_empty()),
    ) {
        let (token, _claims) = signer
            .sign_egress_only(
                principal,
                &format!("wf:{}", id.as_str()),
                id.as_str(),
                now_unix_secs,
            )
            .map_err(|err| SandboxError::backend(format!("mint workflow egress token: {err}")))?;
        env_map.insert(
            "CENTAUR_WORKFLOW_EGRESS_PROXY".to_owned(),
            proxy_url.to_owned(),
        );
        env_map.insert(
            "CENTAUR_WORKFLOW_EGRESS_TOKEN_FILE".to_owned(),
            WORKFLOW_EGRESS_TOKEN_PATH.to_owned(),
        );
        egress_secret = Some(Secret {
            metadata: ObjectMeta {
                name: Some(egress_secret_name(id)),
                namespace: Some(config.namespace.clone()),
                labels: Some(labels.clone()),
                ..Default::default()
            },
            data: Some(BTreeMap::from([(
                WORKFLOW_EGRESS_TOKEN_SECRET_KEY.to_owned(),
                ByteString(token.into_bytes()),
            )])),
            type_: Some("Opaque".to_owned()),
            ..Default::default()
        });
    }

    let mount_ca = egress_proxy_url.is_some() && ca_secret_name.is_some();
    if mount_ca {
        env_map.insert(
            "CENTAUR_WORKFLOW_CA_CERT".to_owned(),
            WORKFLOW_CA_CERT_PATH.to_owned(),
        );
    }

    let env: Vec<K8sEnvVar> = env_map
        .into_iter()
        .map(|(name, value)| K8sEnvVar {
            name,
            value: Some(value),
            value_from: None,
        })
        .collect();

    let mut volumes = vec![Volume {
        name: "tmp".to_owned(),
        empty_dir: Some(EmptyDirVolumeSource::default()),
        ..Default::default()
    }];
    let mut volume_mounts = vec![VolumeMount {
        name: "tmp".to_owned(),
        mount_path: "/tmp".to_owned(),
        ..Default::default()
    }];

    for (index, mount) in spec.mounts.iter().enumerate() {
        let volume_name = if mount.target_path == "/home/agent/github" {
            "repos".to_owned()
        } else {
            format!("mount-{index}")
        };
        let volume = match &mount.kind {
            MountKind::EmptyDir => Volume {
                name: volume_name.clone(),
                empty_dir: Some(EmptyDirVolumeSource::default()),
                ..Default::default()
            },
            MountKind::NamedVolume(claim_name) => Volume {
                name: volume_name.clone(),
                persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource {
                    claim_name: claim_name.clone(),
                    read_only: mount.read_only.then_some(true),
                }),
                ..Default::default()
            },
            MountKind::Bind { source_path } => Volume {
                name: volume_name.clone(),
                host_path: Some(HostPathVolumeSource {
                    path: source_path.clone(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        };
        volumes.push(volume);
        volume_mounts.push(VolumeMount {
            name: volume_name,
            mount_path: mount.target_path.clone(),
            read_only: mount.read_only.then_some(true),
            sub_path: mount.sub_path.clone(),
            ..Default::default()
        });
    }

    if let (true, Some(secret_name)) = (mount_ca, ca_secret_name) {
        volumes.push(Volume {
            name: "workflow-ca".to_owned(),
            secret: Some(SecretVolumeSource {
                secret_name: Some(secret_name.to_owned()),
                items: Some(vec![KeyToPath {
                    key: config.ca_cert_secret_key.clone(),
                    path: WORKFLOW_CA_FILENAME.to_owned(),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        });
        volume_mounts.push(VolumeMount {
            name: "workflow-ca".to_owned(),
            mount_path: WORKFLOW_CA_MOUNT_DIR.to_owned(),
            read_only: Some(true),
            ..Default::default()
        });
    }

    if egress_secret.is_some() {
        volumes.push(Volume {
            name: "workflow-egress-token".to_owned(),
            secret: Some(SecretVolumeSource {
                secret_name: Some(egress_secret_name(id)),
                items: Some(vec![KeyToPath {
                    key: WORKFLOW_EGRESS_TOKEN_SECRET_KEY.to_owned(),
                    path: WORKFLOW_EGRESS_TOKEN_FILENAME.to_owned(),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        });
        volume_mounts.push(VolumeMount {
            name: "workflow-egress-token".to_owned(),
            mount_path: WORKFLOW_EGRESS_TOKEN_MOUNT_DIR.to_owned(),
            read_only: Some(true),
            ..Default::default()
        });
    }

    let container = Container {
        name: CONTAINER_NAME.to_owned(),
        image: Some(spec.image.clone()),
        image_pull_policy: config.image_pull_policy.clone(),
        command: Some(vec!["python3".to_owned(), WORKFLOW_HOST_SCRIPT.to_owned()]),
        stdin: Some(true),
        stdin_once: Some(true),
        tty: Some(false),
        env: Some(env),
        resources: spec.resources.as_ref().and_then(container_resources),
        security_context: Some(SecurityContext {
            run_as_non_root: Some(true),
            run_as_user: Some(1001),
            run_as_group: Some(1001),
            read_only_root_filesystem: Some(true),
            allow_privilege_escalation: Some(false),
            capabilities: Some(Capabilities {
                drop: Some(vec!["ALL".to_owned()]),
                ..Default::default()
            }),
            seccomp_profile: Some(SeccompProfile {
                type_: "RuntimeDefault".to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        }),
        volume_mounts: Some(volume_mounts),
        ..Default::default()
    };

    let image_pull_secrets = (!config.image_pull_secrets.is_empty()).then(|| {
        config
            .image_pull_secrets
            .iter()
            .map(|name| LocalObjectReference { name: name.clone() })
            .collect()
    });

    let pod_spec = PodSpec {
        restart_policy: Some("Never".to_owned()),
        termination_grace_period_seconds: Some(DEFAULT_TERMINATION_GRACE_PERIOD_SECONDS),
        automount_service_account_token: Some(false),
        enable_service_links: Some(false),
        security_context: Some(PodSecurityContext {
            run_as_non_root: Some(true),
            run_as_user: Some(1001),
            run_as_group: Some(1001),
            seccomp_profile: Some(SeccompProfile {
                type_: "RuntimeDefault".to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        }),
        node_selector: (!config.node_selector.is_empty()).then(|| config.node_selector.clone()),
        tolerations: (!config.tolerations.is_empty()).then(|| config.tolerations.clone()),
        runtime_class_name: config.runtime_class_name.clone(),
        priority_class_name: config.priority_class_name.clone(),
        host_users: config.host_users,
        image_pull_secrets,
        containers: vec![container],
        volumes: Some(volumes),
        ..Default::default()
    };

    let job = Job {
        metadata: ObjectMeta {
            name: Some(id.as_str().to_owned()),
            namespace: Some(config.namespace.clone()),
            labels: Some(labels.clone()),
            ..Default::default()
        },
        spec: Some(JobSpec {
            backoff_limit: Some(0),
            active_deadline_seconds: Some(config.active_deadline_seconds),
            ttl_seconds_after_finished: Some(config.ttl_seconds_after_finished),
            template: PodTemplateSpec {
                metadata: Some(ObjectMeta {
                    labels: Some(labels),
                    annotations: (!config.pod_annotations.is_empty())
                        .then(|| config.pod_annotations.clone()),
                    ..Default::default()
                }),
                spec: Some(pod_spec),
            },
            ..Default::default()
        }),
        ..Default::default()
    };

    Ok(BuiltWorkflowJob { job, egress_secret })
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

fn is_pod_container_running(pod: &Pod) -> bool {
    let Some(status) = pod.status.as_ref() else {
        return false;
    };
    if status.phase.as_deref() != Some("Running") {
        return false;
    }
    status
        .container_statuses
        .as_deref()
        .unwrap_or_default()
        .iter()
        .any(|container| {
            container.name == CONTAINER_NAME
                && container
                    .state
                    .as_ref()
                    .and_then(|state| state.running.as_ref())
                    .is_some()
        })
}

fn pod_startup_failure(pod: &Pod) -> Option<String> {
    let status = pod.status.as_ref()?;
    match status.phase.as_deref() {
        Some("Failed") | Some("Succeeded") => {
            let phase = status.phase.as_deref().unwrap_or("Unknown");
            let detail = pod_failure_reason(pod)
                .map(|reason| format!(" ({reason})"))
                .unwrap_or_default();
            return Some(format!("pod entered {phase}{detail}"));
        }
        _ => {}
    }
    for container in status
        .init_container_statuses
        .iter()
        .flatten()
        .chain(status.container_statuses.iter().flatten())
    {
        if let Some(waiting) = container.state.as_ref().and_then(|s| s.waiting.as_ref())
            && let Some(reason) = waiting.reason.as_deref()
            && FAIL_FAST_WAITING_REASONS.contains(&reason)
        {
            let message = waiting
                .message
                .as_deref()
                .filter(|msg| !msg.is_empty())
                .map(|msg| format!(": {msg}"))
                .unwrap_or_default();
            return Some(format!("{reason}{message}"));
        }
        if let Some(terminated) = container.state.as_ref().and_then(|s| s.terminated.as_ref()) {
            let reason = terminated.reason.as_deref().unwrap_or("Terminated");
            return Some(format!(
                "container {} terminated ({reason}, exit code {})",
                container.name, terminated.exit_code
            ));
        }
    }
    None
}

fn pod_failure_reason(pod: &Pod) -> Option<String> {
    let status = pod.status.as_ref()?;
    if let Some(reason) = status.reason.as_deref()
        && !reason.is_empty()
    {
        return Some(reason.to_owned());
    }
    status
        .container_statuses
        .iter()
        .flatten()
        .find_map(|container| {
            container
                .state
                .as_ref()
                .and_then(|state| state.terminated.as_ref())
                .and_then(|terminated| terminated.reason.clone())
                .or_else(|| {
                    container
                        .state
                        .as_ref()
                        .and_then(|state| state.waiting.as_ref())
                        .and_then(|waiting| waiting.reason.clone())
                })
        })
}

fn map_kube_error(action: &str, err: KubeError) -> SandboxError {
    if let KubeError::Api(ref status) = err
        && status.is_not_found()
    {
        return SandboxError::NotFound(status.message.clone());
    }
    SandboxError::backend(format!("{action}: {err}"))
}

#[cfg(test)]
mod tests {
    use centaur_codemode_protocol::token::{TurnTokenSigner, TurnTokenVerifier, testing};
    use centaur_sandbox_core::Mount;
    use k8s_openapi::api::core::v1::{
        ContainerState, ContainerStateRunning, ContainerStateWaiting, ContainerStatus, PodStatus,
    };

    use super::*;

    #[test]
    fn build_workflow_job_sets_hardening_labels_mounts_and_signed_egress_token() {
        let (priv_pem, pub_pem) = testing::pair();
        let signer = Arc::new(TurnTokenSigner::from_pem(priv_pem.as_bytes()).unwrap());
        let verifier = TurnTokenVerifier::from_pem(pub_pem.as_bytes()).unwrap();

        let mut config = WorkflowJobConfig::new("centaur-ns");
        config.image_pull_policy = Some("IfNotPresent".to_owned());
        config.image_pull_secrets = vec!["regcred".to_owned()];
        config
            .node_selector
            .insert("pool".to_owned(), "workflows".to_owned());
        config.tolerations = vec![Toleration {
            key: Some("workload".to_owned()),
            operator: Some("Equal".to_owned()),
            value: Some("workflow".to_owned()),
            effect: Some("NoSchedule".to_owned()),
            toleration_seconds: None,
        }];
        config.runtime_class_name = Some("gvisor".to_owned());
        config.priority_class_name = Some("low-priority".to_owned());
        config.host_users = Some(false);
        config
            .pod_annotations
            .insert("karpenter.sh/do-not-disrupt".to_owned(), "true".to_owned());
        config.egress_proxy_url = Some("http://centaur-codemode-iron-proxy:8080".to_owned());
        config.ca_cert_secret_name = Some("centaur-firewall-ca".to_owned());
        config.ca_cert_secret_key = "ca-cert.pem".to_owned();
        config.token_signer = Some(signer);

        let spec = SandboxSpec::new("centaur-workflow-python:v1")
            .env("WORKFLOW_NAME", "daily_digest")
            .resources(
                ResourceRequirements::new()
                    .request("cpu", "250m")
                    .request("memory", "256Mi")
                    .limit("memory", "2Gi"),
            )
            .mount(
                Mount::new(
                    MountKind::NamedVolume("centaur-repo-cache".to_owned()),
                    "/home/agent/github",
                )
                .read_only(),
            )
            .iron_control_principal("prn_workflow_123");

        let id = SandboxId::new("wfj-0123456789abcdef");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let built = build_workflow_job(&id, &spec, &config, now).unwrap();
        let job = built.job;

        assert_eq!(job.metadata.name.as_deref(), Some("wfj-0123456789abcdef"));
        assert_eq!(job.metadata.namespace.as_deref(), Some("centaur-ns"));
        let labels = job.metadata.labels.as_ref().unwrap();
        assert_eq!(
            labels.get(COMPONENT_LABEL).map(String::as_str),
            Some("workflow-run")
        );
        assert_eq!(
            labels.get(MANAGED_BY_LABEL).map(String::as_str),
            Some("api-rs")
        );
        assert_eq!(
            labels.get(WORKFLOW_JOB_LABEL).map(String::as_str),
            Some("wfj-0123456789abcdef")
        );

        let job_spec = job.spec.as_ref().unwrap();
        assert_eq!(job_spec.backoff_limit, Some(0));
        assert_eq!(job_spec.active_deadline_seconds, Some(3600));
        assert_eq!(job_spec.ttl_seconds_after_finished, Some(300));

        let pod_meta = job_spec.template.metadata.as_ref().unwrap();
        assert_eq!(pod_meta.labels.as_ref(), Some(labels));
        assert_eq!(
            pod_meta
                .annotations
                .as_ref()
                .and_then(|a| a.get("karpenter.sh/do-not-disrupt"))
                .map(String::as_str),
            Some("true")
        );

        let pod_spec = job_spec.template.spec.as_ref().unwrap();
        assert_eq!(pod_spec.restart_policy.as_deref(), Some("Never"));
        assert_eq!(pod_spec.termination_grace_period_seconds, Some(5));
        assert_eq!(pod_spec.automount_service_account_token, Some(false));
        assert_eq!(pod_spec.enable_service_links, Some(false));
        assert_eq!(pod_spec.runtime_class_name.as_deref(), Some("gvisor"));
        assert_eq!(
            pod_spec.priority_class_name.as_deref(),
            Some("low-priority")
        );
        assert_eq!(pod_spec.host_users, Some(false));
        assert_eq!(
            pod_spec.node_selector.as_ref().and_then(|m| m.get("pool")),
            Some(&"workflows".to_owned())
        );
        assert_eq!(pod_spec.tolerations.as_ref().map(Vec::len), Some(1));
        assert_eq!(
            pod_spec
                .image_pull_secrets
                .as_ref()
                .map(|s| s[0].name.as_str()),
            Some("regcred")
        );
        let pod_sc = pod_spec.security_context.as_ref().unwrap();
        assert_eq!(pod_sc.run_as_non_root, Some(true));
        assert_eq!(pod_sc.run_as_user, Some(1001));
        assert_eq!(pod_sc.run_as_group, Some(1001));
        assert_eq!(
            pod_sc.seccomp_profile.as_ref().map(|p| p.type_.as_str()),
            Some("RuntimeDefault")
        );

        assert_eq!(pod_spec.containers.len(), 1);
        let container = &pod_spec.containers[0];
        assert_eq!(container.name, "workflow-host");
        assert_eq!(
            container.image.as_deref(),
            Some("centaur-workflow-python:v1")
        );
        assert_eq!(container.image_pull_policy.as_deref(), Some("IfNotPresent"));
        assert_eq!(
            container.command.as_deref(),
            Some(
                &[
                    "python3".to_owned(),
                    "/usr/local/bin/workflow-host".to_owned()
                ][..]
            )
        );
        assert_eq!(container.stdin, Some(true));
        assert_eq!(container.stdin_once, Some(true));
        assert_eq!(container.tty, Some(false));

        let sc = container.security_context.as_ref().unwrap();
        assert_eq!(sc.run_as_non_root, Some(true));
        assert_eq!(sc.run_as_user, Some(1001));
        assert_eq!(sc.run_as_group, Some(1001));
        assert_eq!(sc.read_only_root_filesystem, Some(true));
        assert_eq!(sc.allow_privilege_escalation, Some(false));
        assert_eq!(
            sc.capabilities.as_ref().and_then(|c| c.drop.as_deref()),
            Some(&["ALL".to_owned()][..])
        );
        assert_eq!(
            sc.seccomp_profile.as_ref().map(|p| p.type_.as_str()),
            Some("RuntimeDefault")
        );

        let resources = container.resources.as_ref().unwrap();
        assert_eq!(
            resources
                .requests
                .as_ref()
                .and_then(|r| r.get("cpu"))
                .map(|q| q.0.as_str()),
            Some("250m")
        );
        assert_eq!(
            resources
                .limits
                .as_ref()
                .and_then(|l| l.get("memory"))
                .map(|q| q.0.as_str()),
            Some("2Gi")
        );

        let env_map: BTreeMap<&str, &str> = container
            .env
            .as_deref()
            .unwrap()
            .iter()
            .map(|entry| (entry.name.as_str(), entry.value.as_deref().unwrap_or("")))
            .collect();
        assert_eq!(env_map.get("WORKFLOW_NAME"), Some(&"daily_digest"));
        assert_eq!(
            env_map.get("CENTAUR_WORKFLOW_EGRESS_PROXY"),
            Some(&"http://centaur-codemode-iron-proxy:8080")
        );
        assert_eq!(
            env_map.get("CENTAUR_WORKFLOW_CA_CERT"),
            Some(&"/etc/centaur-workflow/ca.crt")
        );

        assert!(!env_map.contains_key("CENTAUR_WORKFLOW_EGRESS_TOKEN"));
        assert_eq!(
            env_map.get("CENTAUR_WORKFLOW_EGRESS_TOKEN_FILE"),
            Some(&"/var/run/centaur-workflow/egress-token")
        );

        let mut egress_secret = built.egress_secret.expect("per-job egress secret");
        assert_eq!(
            egress_secret.metadata.name.as_deref(),
            Some("wfj-0123456789abcdef-egress")
        );
        assert_eq!(
            egress_secret.metadata.namespace.as_deref(),
            Some("centaur-ns")
        );
        assert_eq!(
            egress_secret
                .metadata
                .labels
                .as_ref()
                .and_then(|l| l.get(COMPONENT_LABEL))
                .map(String::as_str),
            Some("workflow-run")
        );
        let token_bytes = egress_secret
            .data
            .as_ref()
            .and_then(|d| d.get(WORKFLOW_EGRESS_TOKEN_SECRET_KEY))
            .expect("egress token secret data");
        let token = std::str::from_utf8(&token_bytes.0).expect("utf-8 token");
        let claims = verifier.verify(token).expect("valid signed turn token");
        assert_eq!(claims.principal(), "prn_workflow_123");
        assert_eq!(claims.thread_key, "wf:wfj-0123456789abcdef");
        assert_eq!(claims.execution_id, "wfj-0123456789abcdef");
        assert!(claims.egress_only);
        assert!(!claims.mcp);
        assert_eq!(
            claims.tools,
            centaur_codemode_protocol::token::ToolPolicy::from_allowlist(Vec::new())
        );
        assert!(!claims.tools.allows("github"));

        let mut created_job = job.clone();
        created_job.metadata.uid = Some("job-uid-123".to_owned());
        attach_job_owner_reference(&mut egress_secret, &created_job);
        let owners = egress_secret
            .metadata
            .owner_references
            .as_deref()
            .expect("owner reference");
        assert_eq!(owners.len(), 1);
        assert_eq!(owners[0].api_version, "batch/v1");
        assert_eq!(owners[0].kind, "Job");
        assert_eq!(owners[0].name, "wfj-0123456789abcdef");
        assert_eq!(owners[0].uid, "job-uid-123");
        assert_eq!(owners[0].controller, Some(true));
        assert_eq!(owners[0].block_owner_deletion, None);

        let volumes = pod_spec.volumes.as_ref().unwrap();
        assert!(
            volumes
                .iter()
                .any(|v| v.name == "tmp" && v.empty_dir.is_some())
        );
        let repos_vol = volumes.iter().find(|v| v.name == "repos").unwrap();
        let pvc = repos_vol.persistent_volume_claim.as_ref().unwrap();
        assert_eq!(pvc.claim_name, "centaur-repo-cache");
        assert_eq!(pvc.read_only, Some(true));

        let ca_vol = volumes.iter().find(|v| v.name == "workflow-ca").unwrap();
        let secret = ca_vol.secret.as_ref().unwrap();
        assert_eq!(secret.secret_name.as_deref(), Some("centaur-firewall-ca"));
        assert_eq!(
            secret.items.as_deref(),
            Some(
                &[KeyToPath {
                    key: "ca-cert.pem".to_owned(),
                    path: "ca.crt".to_owned(),
                    ..Default::default()
                }][..]
            )
        );

        let mounts = container.volume_mounts.as_ref().unwrap();
        assert!(
            mounts
                .iter()
                .any(|m| m.name == "tmp" && m.mount_path == "/tmp")
        );
        assert!(mounts.iter().any(|m| {
            m.name == "repos" && m.mount_path == "/home/agent/github" && m.read_only == Some(true)
        }));
        let token_vol = volumes
            .iter()
            .find(|v| v.name == "workflow-egress-token")
            .unwrap();
        let token_secret_vol = token_vol.secret.as_ref().unwrap();
        assert_eq!(
            token_secret_vol.secret_name.as_deref(),
            Some("wfj-0123456789abcdef-egress")
        );
        assert_eq!(
            token_secret_vol.items.as_deref(),
            Some(
                &[KeyToPath {
                    key: "token".to_owned(),
                    path: "egress-token".to_owned(),
                    ..Default::default()
                }][..]
            )
        );

        assert!(mounts.iter().any(|m| {
            m.name == "workflow-ca"
                && m.mount_path == "/etc/centaur-workflow"
                && m.read_only == Some(true)
        }));
        assert!(mounts.iter().any(|m| {
            m.name == "workflow-egress-token"
                && m.mount_path == "/var/run/centaur-workflow"
                && m.read_only == Some(true)
        }));
    }

    #[test]
    fn build_workflow_job_omits_proxy_and_ca_when_unconfigured() {
        let config = WorkflowJobConfig::new("default");
        let spec = SandboxSpec::new("centaur-workflow-python:latest");
        let id = SandboxId::new("wfj-plain");

        let built = build_workflow_job(&id, &spec, &config, 1_700_000_000).unwrap();
        assert!(built.egress_secret.is_none());
        let pod_spec = built.job.spec.unwrap().template.spec.unwrap();
        let container = &pod_spec.containers[0];
        let env_names: Vec<&str> = container
            .env
            .as_deref()
            .unwrap()
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert!(!env_names.contains(&"CENTAUR_WORKFLOW_EGRESS_PROXY"));
        assert!(!env_names.contains(&"CENTAUR_WORKFLOW_EGRESS_TOKEN"));
        assert!(!env_names.contains(&"CENTAUR_WORKFLOW_EGRESS_TOKEN_FILE"));
        assert!(!env_names.contains(&"CENTAUR_WORKFLOW_CA_CERT"));
        assert!(
            !pod_spec
                .volumes
                .as_ref()
                .unwrap()
                .iter()
                .any(|v| v.name == "workflow-ca" || v.name == "workflow-egress-token")
        );
    }

    #[test]
    fn startup_failure_detects_pull_and_phase_errors() {
        let failed_pod = Pod {
            status: Some(PodStatus {
                phase: Some("Pending".to_owned()),
                container_statuses: Some(vec![ContainerStatus {
                    name: CONTAINER_NAME.to_owned(),
                    state: Some(ContainerState {
                        waiting: Some(ContainerStateWaiting {
                            reason: Some("ImagePullBackOff".to_owned()),
                            message: Some("pull access denied".to_owned()),
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        };
        let err = pod_startup_failure(&failed_pod).unwrap();
        assert!(err.contains("ImagePullBackOff"));
        assert!(!is_pod_container_running(&failed_pod));

        let running_pod = Pod {
            status: Some(PodStatus {
                phase: Some("Running".to_owned()),
                container_statuses: Some(vec![ContainerStatus {
                    name: CONTAINER_NAME.to_owned(),
                    state: Some(ContainerState {
                        running: Some(ContainerStateRunning::default()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(pod_startup_failure(&running_pod).is_none());
        assert!(is_pod_container_running(&running_pod));
    }
}
