use std::{
    collections::BTreeMap,
    env, fs,
    net::SocketAddr,
    path::PathBuf,
    process::Command,
    str::FromStr,
    sync::{Arc, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use centaur_api_server::{
    ConsoleSessionConfig, DiscoveredToolProxyFragment, HandsRuntime, SandboxRuntime,
    ToolDiscoveryConfig, discover_persona_registry, discover_tool_proxy_fragment,
};
use centaur_codemode_protocol::TOKEN_SIGNING_KEY_ENV;
use centaur_hands::{
    HandInfra, HandK8sConfig, HandPool, HandPoolConfig, KubernetesHandInfra, PgHandStore,
};
use centaur_iron_control::{
    IdentityInput, IronControlClient, IronControlError, PrincipalInput, RegisterError, RoleSpec,
    SessionRegistrar, register_role,
};
use centaur_iron_proxy::{
    ProxyFragment, SourceKind, SourcePolicy, bedrock_enabled, custom_provider_auth_fragments,
    harness_auth_fragment, infra_fragment,
};
use centaur_sandbox_agent_k8s::{
    AgentSandboxBackend, AgentSandboxConfig, GitHubTokenRef, IronControlSettings, IronProxyConfig,
    OtlpEgressTarget, SecurityContext, SshProxyConfig, StateVolumeConfig, Toleration, ToolSource,
    ToolsConfig,
};
use centaur_sandbox_core::{Mount, MountKind, ResourceRequirements, SandboxSpec};
use centaur_sandbox_manager::{SandboxReaperConfig, WarmPoolConfig};
use centaur_session_core::{HarnessType, SandboxRepoCacheAccess};
use centaur_session_runtime::{
    BrainClient, PersonaRegistry, SandboxCapacityConfig, SandboxWorkloadMode,
    SessionEventRetentionConfig, SessionPrincipalAdmission, SessionSandboxCleanupConfig,
    TurnTokenSigner, WarmPoolTarget,
};
use centaur_session_sqlx::TextSearchBackend;
use centaur_workflows::{
    WorkflowDiscoveryClient, WorkflowHostSandboxRuntime, WorkflowPrincipalRegistrar,
};
use clap::{Args as ClapArgs, Parser, ValueEnum};
use k8s_openapi::api::core::v1::{EnvFromSource, EnvVar, EnvVarSource, SecretKeySelector};
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use tracing::{info, warn};

use crate::{
    ServerError,
    activity_summary::{ActivitySummaryConfig, ProgressUpdateConfig},
};

const SANDBOX_REPOS_MOUNT_PATH: &str = "/home/agent/github";
const GITHUB_TOKEN_ENV: &str = "GITHUB_TOKEN";
const SLACK_BOT_TOKEN_ENV: &str = "SLACK_BOT_TOKEN";

/// OTLP env always forwarded from the api-rs process into codex sandboxes,
/// mirroring the Python control plane's `_SANDBOX_PASSTHROUGH_ENV_KEYS`. The
/// wrapper inside the sandbox reads these to configure codex's trace export
/// (endpoint, Laminar ingest auth header, resource attributes).
const SANDBOX_OTLP_PASSTHROUGH_ENV_KEYS: [&str; 4] = [
    "OTEL_EXPORTER_OTLP_ENDPOINT",
    "OTEL_EXPORTER_OTLP_HEADERS",
    "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
    "OTEL_RESOURCE_ATTRIBUTES",
];

#[derive(Debug, Parser)]
#[command(
    about = "Run the Centaur API Rust session control plane",
    after_help = "Run `centaur-api-server migrate --help` to apply database migrations without starting the server."
)]
pub(crate) struct Args {
    #[command(flatten)]
    pub(crate) server: ServerArgs,
    #[command(flatten)]
    sandbox: SandboxArgs,
    #[command(flatten)]
    session_event_retention: SessionEventRetentionArgs,
    /// Whether session creation may automatically provision a missing conversation principal.
    #[arg(
        long = "session-principal-admission",
        env = "CENTAUR_SESSION_PRINCIPAL_ADMISSION",
        default_value = "automatic",
        value_enum
    )]
    session_principal_admission: SessionPrincipalAdmissionArg,
    #[command(flatten)]
    activity_summary: ActivitySummaryArgs,
    #[command(flatten)]
    console_session: ConsoleSessionArgs,
    #[command(flatten)]
    console_bootstrap: ConsoleBootstrapArgs,
    #[command(flatten)]
    hands: HandsArgs,
    /// Base URL of the shared multi-tenant Code Mode executor for `/mcp`.
    #[arg(long = "codemode-executor-url", env = "CENTAUR_CODEMODE_EXECUTOR_URL")]
    codemode_executor_url: Option<String>,
}

impl Args {
    pub(crate) async fn sandbox_runtime(&self) -> Result<SandboxRuntime, ServerError> {
        self.sandbox.runtime().await
    }

    /// Base URL of the out-of-sandbox `nanocode` brain, when configured.
    pub(crate) fn brain_url(&self) -> Option<String> {
        self.sandbox.brain_url()
    }

    /// The `nanocode` brain client, when `CENTAUR_BRAIN_URL` is configured.
    /// `nanocode` sessions are rejected at admission without one.
    pub(crate) fn brain_client(
        &self,
        signer: Option<Arc<TurnTokenSigner>>,
    ) -> Result<Option<Arc<BrainClient>>, ServerError> {
        let Some(url) = self.brain_url() else {
            return Ok(None);
        };
        let Some(signer) = signer else {
            return Err(ServerError::UnsupportedConfig(
                "CENTAUR_BRAIN_URL requires CENTAUR_CODEMODE_TOKEN_SIGNING_KEY: api-rs uses it \
                 to authenticate to centaur-brain and mint Code Mode turn tokens"
                    .to_owned(),
            ));
        };
        let client = BrainClient::new(&url, signer).map_err(|error| {
            ServerError::UnsupportedConfig(format!("invalid CENTAUR_BRAIN_URL: {error}"))
        })?;
        info!(url = %client.base_url(), "nanocode sessions run in centaur-brain");
        Ok(Some(Arc::new(client)))
    }

    /// The Code Mode turn-token signer, when
    /// `CENTAUR_CODEMODE_TOKEN_SIGNING_KEY` holds a PKCS#8 PEM ECDSA P-384 (or
    /// legacy Ed25519) key.
    /// Read from the environment only, never a flag, since it is a private
    /// key. Required with `CENTAUR_BRAIN_URL`.
    pub(crate) fn codemode_token_signer(
        &self,
    ) -> Result<Option<Arc<TurnTokenSigner>>, ServerError> {
        let Some(pem) = std::env::var(TOKEN_SIGNING_KEY_ENV)
            .ok()
            .filter(|pem| !pem.trim().is_empty())
        else {
            return Ok(None);
        };
        let signer = TurnTokenSigner::from_pem(pem.as_bytes()).map_err(|error| {
            ServerError::UnsupportedConfig(format!("invalid {TOKEN_SIGNING_KEY_ENV}: {error}"))
        })?;
        info!("nanocode turns get Code Mode turn tokens");
        Ok(Some(Arc::new(signer)))
    }

    pub(crate) fn codemode_executor_client(
        &self,
        signer: Option<Arc<TurnTokenSigner>>,
    ) -> Result<Option<centaur_api_server::CodemodeExecutorClient>, ServerError> {
        let Some(url) = clean_optional_value(self.codemode_executor_url.as_deref()) else {
            return Ok(None);
        };
        let Some(signer) = signer else {
            return Err(ServerError::UnsupportedConfig(
                "CENTAUR_CODEMODE_EXECUTOR_URL requires CENTAUR_CODEMODE_TOKEN_SIGNING_KEY"
                    .to_owned(),
            ));
        };
        let client =
            centaur_api_server::CodemodeExecutorClient::new(&url, signer).map_err(|error| {
                ServerError::UnsupportedConfig(format!(
                    "invalid CENTAUR_CODEMODE_EXECUTOR_URL: {error}"
                ))
            })?;
        info!(url = %client.base_url(), "MCP Code Mode calls run on shared codemode-executor");
        Ok(Some(client))
    }

    pub(crate) fn hands_enabled(&self) -> bool {
        self.hands.enabled
    }

    /// Build the hand pool and its hands-token verifier when hands are enabled.
    /// The verifier includes api-rs's signing key plus any keys in
    /// `CENTAUR_CODEMODE_TOKEN_PUBLIC_KEY` (for rotation) and accepts only the
    /// `centaur-hands` audience, so a Code Mode turn token cannot lease a hand.
    pub(crate) async fn hands_runtime(
        &self,
        pool: PgPool,
        signer: Option<&TurnTokenSigner>,
    ) -> Result<Option<HandsRuntime>, ServerError> {
        if !self.hands.enabled {
            return Ok(None);
        }
        // Only brain turns check out hands, and the brain needs the signer too.
        if self.brain_url().is_none() {
            return Err(ServerError::UnsupportedConfig(
                "hands require CENTAUR_BRAIN_URL: only brain turns check out hands".to_owned(),
            ));
        }
        let signer = signer.ok_or_else(|| {
            ServerError::UnsupportedConfig(
                "hands require CENTAUR_CODEMODE_TOKEN_SIGNING_KEY so leases can verify turn tokens"
                    .to_owned(),
            )
        })?;
        let mut verifier = signer.verifier_for(centaur_codemode_protocol::token::HANDS_AUDIENCE);
        if let Some(public_pem) = std::env::var(centaur_codemode_protocol::TOKEN_PUBLIC_KEY_ENV)
            .ok()
            .filter(|pem| !pem.trim().is_empty())
        {
            verifier = verifier
                .with_public_pem(public_pem.as_bytes())
                .map_err(|error| {
                    ServerError::UnsupportedConfig(format!(
                        "invalid {}: {error}",
                        centaur_codemode_protocol::TOKEN_PUBLIC_KEY_ENV
                    ))
                })?;
        }
        let ca_cert_secret_name =
            clean_optional_value(self.sandbox.iron_proxy.ca.cert_secret_name.as_deref())
                .unwrap_or_else(|| "centaur-firewall-ca".to_owned());
        let ca_cert_secret_key = self.sandbox.iron_proxy.ca.cert_secret_key.clone();
        let egress_proxy_url = clean_optional_value(self.hands.egress_proxy_url.as_deref());
        let kube = self.sandbox.kube_client().await?;
        let infra = KubernetesHandInfra::new(
            kube,
            HandK8sConfig {
                // Hand pods live with the release: its RBAC and
                // NetworkPolicies are namespace scoped.
                namespace: self.sandbox.k8s_namespace.clone(),
                image: clean_optional_value(self.hands.image.as_deref())
                    .unwrap_or_else(|| "centaur-hand:latest".to_owned()),
                image_pull_policy: self.sandbox.agent_image_pull_policy.clone(),
                image_pull_secrets: self
                    .sandbox
                    .image_pull_secrets
                    .iter()
                    .map(|secret| secret.trim())
                    .filter(|secret| !secret.is_empty())
                    .map(str::to_owned)
                    .collect(),
                ca_cert_secret_name,
                ca_cert_secret_key,
                egress_proxy_url,
                resources: resource_requirements(
                    self.hands.resources_json.as_deref(),
                    "CENTAUR_HANDS_RESOURCES",
                )?,
                extra_env: self.hands.extra_env()?,
                node_selector: self.sandbox.node_selector()?,
                tolerations: self.sandbox.tolerations()?,
                runtime_class_name: clean_optional_value(
                    self.sandbox.runtime_class_name.as_deref(),
                ),
                priority_class_name: clean_optional_value(
                    self.sandbox.priority_class_name.as_deref(),
                ),
                pod_annotations: self.sandbox.pod_annotations()?,
            },
        );
        let config = HandPoolConfig::new(
            self.hands.pool_size,
            Duration::from_secs(self.hands.lease_seconds),
            self.hands.max_hands,
        );
        info!(
            pool_size = self.hands.pool_size,
            max_hands = self.hands.max_hands,
            lease_seconds = self.hands.lease_seconds,
            "hand pool and lease API enabled"
        );
        let infra: Arc<dyn HandInfra> = Arc::new(infra);
        let hand_pool = HandPool::new(Arc::new(PgHandStore::new(pool)), infra, config);
        Ok(Some(HandsRuntime::new(
            Arc::new(hand_pool),
            verifier,
            signer.clone(),
        )))
    }

    /// The image Code Mode sandboxes run. Missing or blank falls back to
    /// `centaur-codemode:latest`, like the session sandbox image.
    pub(crate) fn codemode_image(&self) -> String {
        clean_optional_value(self.sandbox.codemode_image.as_deref())
            .unwrap_or_else(|| DEFAULT_CODEMODE_IMAGE.to_owned())
    }

    pub(crate) async fn iron_control_runtime(&self) -> Result<IronControlRuntime, ServerError> {
        self.sandbox.iron_control_runtime().await
    }

    /// Console's database pool, when configured. Call within a Tokio runtime.
    pub(crate) fn console_db(&self) -> Option<PgPool> {
        self.sandbox.iron_control.console_db().ok()
    }

    pub(crate) fn persona_registry(&self) -> Result<PersonaRegistry, ServerError> {
        self.sandbox.persona_registry()
    }

    pub(crate) fn warm_pools(
        &self,
        bootstrap_iron_control_principal: &str,
    ) -> Result<(Vec<WarmPoolTarget>, WarmPoolConfig), ServerError> {
        Ok((
            self.sandbox.warm_pool_targets()?,
            self.sandbox
                .warm_pool_config(bootstrap_iron_control_principal),
        ))
    }

    pub(crate) fn sandbox_capacity_config(&self) -> Option<SandboxCapacityConfig> {
        self.sandbox.sandbox_capacity_config()
    }

    pub(crate) fn sandbox_reaper_config(&self) -> SandboxReaperConfig {
        self.sandbox.sandbox_reaper_config()
    }

    pub(crate) fn sandbox_cleanup_config(&self) -> SessionSandboxCleanupConfig {
        self.sandbox.sandbox_cleanup_config()
    }

    pub(crate) fn session_event_retention_config(&self) -> Option<SessionEventRetentionConfig> {
        self.session_event_retention.config()
    }

    pub(crate) fn session_principal_admission(&self) -> SessionPrincipalAdmission {
        match self.session_principal_admission {
            SessionPrincipalAdmissionArg::Automatic => SessionPrincipalAdmission::Automatic,
            SessionPrincipalAdmissionArg::Preapproved => SessionPrincipalAdmission::Preapproved,
        }
    }

    pub(crate) async fn workflow_host_sandbox_runtime(
        &self,
        bootstrap_iron_control_principal: &str,
        codemode_token_signer: Option<Arc<TurnTokenSigner>>,
    ) -> Result<WorkflowHostSandboxRuntime, ServerError> {
        self.sandbox
            .workflow_host_sandbox_runtime(
                bootstrap_iron_control_principal,
                codemode_token_signer,
                clean_optional_value(self.hands.egress_proxy_url.as_deref()),
            )
            .await
    }

    /// The workflow discovery service (`workflow-host serve`). Discovery never
    /// runs in this process, so a deployment without the service cannot start.
    pub(crate) fn workflow_discovery_client(&self) -> Result<WorkflowDiscoveryClient, ServerError> {
        let url = clean_optional_value(self.sandbox.workflow_discovery_url.as_deref()).ok_or_else(
            || {
                ServerError::UnsupportedConfig(
                    "WORKFLOW_DISCOVERY_URL must point at the workflow discovery service"
                        .to_owned(),
                )
            },
        )?;
        Ok(WorkflowDiscoveryClient::new(
            &url,
            &self.sandbox.agent_k8s_workflow_dirs(),
            self.sandbox.discovery_env(),
        ))
    }

    pub(crate) fn activity_summary_config(&self) -> Option<ActivitySummaryConfig> {
        self.activity_summary.config()
    }

    pub(crate) fn console_session_config(
        &self,
    ) -> Result<Option<ConsoleSessionConfig>, ServerError> {
        // Console booleans are strict: a typo is a startup error instead of a
        // guess.
        centaur_api_server::validate_boolean_settings().map_err(ServerError::UnsupportedConfig)?;
        ConsoleSessionConfig::from_settings(
            self.console_session.session_secret.as_deref(),
            self.console_session.public_url.as_deref(),
        )
        .map_err(|error| ServerError::UnsupportedConfig(error.to_string()))
    }

    /// A writable Console pool for the ported Console handlers. The pool used
    /// by the turn path stays read-only. Both come from the same URL.
    pub(crate) fn console_write_db(&self) -> Option<PgPool> {
        self.sandbox.iron_control.console_write_db().ok()
    }

    /// The operator to create on a Console database with no users, when
    /// `CENTAUR_CONSOLE_INITIAL_USER_EMAIL` is set.
    pub(crate) fn console_initial_admin(&self) -> Option<centaur_console_db::InitialAdmin> {
        let email = non_empty(self.console_bootstrap.initial_user_email.as_deref())?;
        Some(centaur_console_db::InitialAdmin {
            email: email.to_owned(),
            password: self
                .console_bootstrap
                .initial_user_password
                .clone()
                .unwrap_or_default(),
        })
    }

    pub(crate) fn shutdown_execution_drain_timeout(&self) -> Duration {
        Duration::from_secs(self.server.shutdown_execution_drain_timeout_secs)
    }

    pub(crate) fn execution_adoption_interval(&self) -> Option<Duration> {
        (self.server.execution_adoption_interval_secs > 0)
            .then(|| Duration::from_secs(self.server.execution_adoption_interval_secs))
    }

    pub(crate) fn absurd_cleanup_interval(&self) -> Option<Duration> {
        (self.server.absurd_cleanup_interval_secs > 0)
            .then(|| Duration::from_secs(self.server.absurd_cleanup_interval_secs))
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum SessionPrincipalAdmissionArg {
    Automatic,
    Preapproved,
}

pub(crate) struct IronControlRuntime {
    pub(crate) registrar: SessionRegistrar,
    pub(crate) warm_pool_bootstrap_principal: String,
    pub(crate) workflow_host_principal: String,
    pub(crate) workflow_principal_registrar: WorkflowPrincipalRegistrar,
}

/// The initial Console operator, created as an active admin when the Console
/// database has no users.
#[derive(Debug, ClapArgs)]
struct ConsoleBootstrapArgs {
    #[arg(
        long = "console-initial-user-email",
        env = "CENTAUR_CONSOLE_INITIAL_USER_EMAIL"
    )]
    initial_user_email: Option<String>,
    #[arg(
        long = "console-initial-user-password",
        env = "CENTAUR_CONSOLE_INITIAL_USER_PASSWORD",
        hide_env_values = true
    )]
    initial_user_password: Option<String>,
}

#[derive(Debug, ClapArgs)]
struct ConsoleSessionArgs {
    /// Secret used to authenticate the Rust Console session cookie. Setting it
    /// enables the Console API; it requires `CENTAUR_CONSOLE_PUBLIC_URL`.
    #[arg(
        long = "console-session-secret",
        env = "CONSOLE_SESSION_SECRET",
        hide_env_values = true
    )]
    session_secret: Option<String>,
    /// Console's public origin, used to validate `Origin` on writes.
    #[arg(long = "console-public-url", env = "CENTAUR_CONSOLE_PUBLIC_URL")]
    public_url: Option<String>,
}

#[derive(Debug, ClapArgs)]
struct ActivitySummaryArgs {
    /// Enable API-side model summaries of durable Codex App Server activity.
    #[arg(
        long = "session-activity-summary-enabled",
        env = "SESSION_ACTIVITY_SUMMARY_ENABLED",
        default_value_t = false,
        action = clap::ArgAction::Set
    )]
    enabled: bool,
    #[arg(
        long = "session-activity-summary-model",
        env = "SESSION_ACTIVITY_SUMMARY_MODEL",
        default_value = "gpt-5.4-nano"
    )]
    model: String,
    #[arg(
        long = "session-activity-summary-min-interval-secs",
        env = "SESSION_ACTIVITY_SUMMARY_MIN_INTERVAL_SECS",
        default_value_t = 5,
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    min_interval_secs: u64,
    #[arg(
        long = "session-activity-summary-timeout-secs",
        env = "SESSION_ACTIVITY_SUMMARY_TIMEOUT_SECS",
        default_value_t = 5,
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    timeout_secs: u64,
    #[arg(
        long = "session-activity-summary-max-facts",
        env = "SESSION_ACTIVITY_SUMMARY_MAX_FACTS",
        default_value_t = 12,
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    max_facts: u64,
    #[arg(
        long = "session-activity-summary-max-output-tokens",
        env = "SESSION_ACTIVITY_SUMMARY_MAX_OUTPUT_TOKENS",
        default_value_t = 128,
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    max_output_tokens: u64,
    /// Reasoning effort for the summary call. Empty omits the parameter, for a
    /// server that rejects it. Left unset, a server that resolves an absent
    /// effort to its highest level burns the whole output budget reasoning and
    /// returns no message.
    #[arg(
        long = "session-activity-summary-reasoning-effort",
        env = "SESSION_ACTIVITY_SUMMARY_REASONING_EFFORT",
        default_value = "low"
    )]
    reasoning_effort: String,
    /// Post model-written progress updates to the chat thread while a
    /// long-running execution is still working.
    #[arg(
        long = "session-progress-update-enabled",
        env = "SESSION_PROGRESS_UPDATE_ENABLED",
        default_value_t = false,
        action = clap::ArgAction::Set
    )]
    progress_update_enabled: bool,
    /// Execution age before the first progress update.
    #[arg(
        long = "session-progress-update-after-secs",
        env = "SESSION_PROGRESS_UPDATE_AFTER_SECS",
        default_value_t = 60,
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    progress_update_after_secs: u64,
    /// Minimum time between progress updates for one execution.
    #[arg(
        long = "session-progress-update-interval-secs",
        env = "SESSION_PROGRESS_UPDATE_INTERVAL_SECS",
        default_value_t = 120,
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    progress_update_interval_secs: u64,
}

#[derive(Debug, ClapArgs)]
struct SessionEventRetentionArgs {
    /// Delete session.output.line events older than this many days, once their
    /// execution also completed before the cutoff. Other event types are
    /// preserved. Accepts 0 through 3650; 0 disables retention (the default).
    /// Events without an execution expire by event age alone.
    /// Requires the manually installed session_events_stdout_created_at_idx index.
    #[arg(
        long = "session-events-retention-days",
        env = "SESSION_EVENTS_RETENTION_DAYS",
        default_value_t = 0,
        value_parser = clap::value_parser!(u32).range(0..=3650)
    )]
    retention_days: u32,
    #[arg(
        long = "session-events-retention-sweep-interval-secs",
        env = "SESSION_EVENTS_RETENTION_SWEEP_INTERVAL_SECS",
        default_value_t = 300,
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    sweep_interval_secs: u64,
}

impl SessionEventRetentionArgs {
    fn config(&self) -> Option<SessionEventRetentionConfig> {
        (self.retention_days > 0).then(|| SessionEventRetentionConfig {
            interval: Duration::from_secs(self.sweep_interval_secs),
            retention: Duration::from_secs(u64::from(self.retention_days) * 24 * 60 * 60),
        })
    }
}

impl ActivitySummaryArgs {
    fn config(&self) -> Option<ActivitySummaryConfig> {
        if !self.enabled {
            return None;
        }
        let Some(api_key) = clean_optional_value(env::var("OPENAI_API_KEY").ok().as_deref()) else {
            warn!(
                "session activity summaries are enabled but no OpenAI credential is configured; \
                 set OPENAI_API_KEY in the api-rs environment"
            );
            return None;
        };
        let base_url = clean_optional_value(env::var("OPENAI_BASE_URL").ok().as_deref())
            .map(|value| value.trim_end_matches('/').to_owned())
            .unwrap_or_else(|| "https://api.openai.com/v1".to_owned());
        Some(ActivitySummaryConfig {
            base_url,
            api_key,
            max_facts: usize::try_from(self.max_facts).unwrap_or(usize::MAX),
            max_output_tokens: u16::try_from(self.max_output_tokens).unwrap_or(u16::MAX),
            min_interval: Duration::from_secs(self.min_interval_secs),
            model: self.model.clone(),
            reasoning_effort: clean_optional_value(Some(self.reasoning_effort.as_str())),
            timeout: Duration::from_secs(self.timeout_secs),
            progress: self.progress_update_enabled.then(|| ProgressUpdateConfig {
                after: Duration::from_secs(self.progress_update_after_secs),
                interval: Duration::from_secs(self.progress_update_interval_secs),
            }),
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ToolGitSource {
    repo: String,
    git_ref: Option<String>,
    source_subdir: String,
    cache_dir: PathBuf,
    repo_cache_path: Option<String>,
}

impl ToolGitSource {
    fn from_config(tools: &ToolsConfig) -> Vec<Self> {
        let mut sources = vec![Self::from_source(
            &ToolSource {
                repo: tools.repo.clone(),
                git_ref: tools.git_ref.clone(),
                source_subdir: tools.source_subdir.clone(),
                visibility: tools.visibility.clone(),
            },
            tools.repo_cache_path.clone(),
        )];
        sources.extend(
            tools
                .extra_sources
                .iter()
                .map(|source| Self::from_source(source, tools.repo_cache_path.clone())),
        );
        sources
    }

    fn from_source(source: &ToolSource, repo_cache_path: Option<String>) -> Self {
        Self {
            repo: source.repo.clone(),
            git_ref: source.git_ref.clone(),
            source_subdir: source.source_subdir.clone(),
            cache_dir: env::temp_dir()
                .join("centaur-api-rs-tools")
                .join(slug_path_component(&source.repo)),
            repo_cache_path,
        }
    }

    fn tools_dir(&self) -> PathBuf {
        if let Some(repo_cache_path) = &self.repo_cache_path {
            return PathBuf::from(repo_cache_path)
                .join(&self.repo)
                .join(&self.source_subdir);
        }
        self.cache_dir.join(&self.source_subdir)
    }

    fn sync(&self) -> Result<(), ServerError> {
        if self.repo_cache_path.is_some() {
            return Ok(());
        }
        static TOOL_PROXY_GIT_SYNC: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = TOOL_PROXY_GIT_SYNC
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.sync_locked()
    }

    fn sync_locked(&self) -> Result<(), ServerError> {
        let repo_url = format!("https://github.com/{}.git", self.repo);
        if !self.cache_dir.join(".git").is_dir() {
            if self.cache_dir.exists() {
                fs::remove_dir_all(&self.cache_dir)?;
            }
            if let Some(parent) = self.cache_dir.parent() {
                fs::create_dir_all(parent)?;
            }
            run_git(
                Command::new("git")
                    .arg("clone")
                    .arg("--quiet")
                    .arg("--filter=blob:none")
                    .arg("--no-checkout")
                    .arg(&repo_url)
                    .arg(&self.cache_dir),
                "clone api-rs tools repo",
            )?;
            run_git(
                Command::new("git")
                    .arg("-C")
                    .arg(&self.cache_dir)
                    .arg("sparse-checkout")
                    .arg("set")
                    .arg(&self.source_subdir),
                "configure api-rs tools sparse checkout",
            )?;
        }

        match &self.git_ref {
            Some(git_ref) => {
                run_git(
                    Command::new("git")
                        .arg("-C")
                        .arg(&self.cache_dir)
                        .arg("-c")
                        .arg("gc.auto=0")
                        .arg("fetch")
                        .arg("--quiet")
                        .arg("origin")
                        .arg(git_ref),
                    "fetch api-rs tools ref",
                )?;
                run_git(
                    Command::new("git")
                        .arg("-C")
                        .arg(&self.cache_dir)
                        .arg("checkout")
                        .arg("--quiet")
                        .arg("--detach")
                        .arg("FETCH_HEAD"),
                    "checkout api-rs tools ref",
                )?;
            }
            None => {
                run_git(
                    Command::new("git")
                        .arg("-C")
                        .arg(&self.cache_dir)
                        .arg("checkout")
                        .arg("--quiet"),
                    "checkout api-rs tools default branch",
                )?;
                run_git(
                    Command::new("git")
                        .arg("-C")
                        .arg(&self.cache_dir)
                        .arg("pull")
                        .arg("--ff-only")
                        .arg("--quiet"),
                    "pull api-rs tools default branch",
                )?;
            }
        }

        // A synced source without the tools subdir is skipped by callers, not
        // an error: with chart-defaulted subdirs, workflows- or skills-only
        // overlay repos legitimately carry no tools tree.
        if !self.tools_dir().is_dir() {
            warn!(
                repo = %self.repo,
                tools_dir = %self.tools_dir().display(),
                "tools subdir missing after sync; skipping tools source"
            );
        }
        Ok(())
    }
}

fn run_git(command: &mut Command, operation: &str) -> Result<(), ServerError> {
    command.env("GIT_TERMINAL_PROMPT", "0");
    let askpass = configure_git_askpass(command)?;
    let output = command.output()?;
    if let Some(path) = askpass {
        let _ = fs::remove_file(path);
    }
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(ServerError::ToolSource(format!(
        "{operation} failed with status {}: {}",
        output.status,
        stderr.trim()
    )))
}

fn configure_git_askpass(command: &mut Command) -> Result<Option<PathBuf>, ServerError> {
    let token = env::var("GITHUB_TOKEN")
        .ok()
        .filter(|value| !value.trim().is_empty());
    let token_file = env::var("CENTAUR_TOOLS_GITHUB_TOKEN_FILE")
        .ok()
        .filter(|value| !value.trim().is_empty());
    let Some(password_command) = token
        .map(|token| format!("echo {}", shell_quote(&token)))
        .or_else(|| token_file.map(|path| format!("cat {}", shell_quote(&path))))
    else {
        return Ok(None);
    };
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let path = env::temp_dir().join(format!(
        "centaur-api-rs-git-askpass-{}-{nonce}.sh",
        std::process::id()
    ));
    fs::write(
        &path,
        format!(
            "#!/bin/sh\ncase \"$1\" in\n  *Username*) echo x-access-token;;\n  *Password*) {password_command};;\n  *) echo;;\nesac\n"
        ),
    )?;
    #[cfg(unix)]
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
    command.env("GIT_ASKPASS", &path);
    Ok(Some(path))
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r#"'\''"#))
}

fn slug_path_component(value: &str) -> String {
    value
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect()
}

#[derive(Debug, ClapArgs)]
struct IronControlArgs {
    /// The Console's in-cluster URL, handed to sandboxes (`CENTAUR_CONSOLE_URL`)
    /// and their network policy.
    #[arg(long = "iron-control-url", env = "IRON_CONTROL_URL")]
    url: Option<String>,
    #[arg(
        long = "iron-control-proxy-sync-url",
        env = "IRON_CONTROL_PROXY_SYNC_URL"
    )]
    proxy_sync_url: Option<String>,
    /// Console's database. api-rs migrates it, serves the Console from it, and
    /// registers principals, roles, secrets, and proxies in it directly.
    #[arg(
        long = "iron-control-database-url",
        env = "IRON_CONTROL_DATABASE_URL",
        hide_env_values = true
    )]
    console_database_url: Option<String>,
    /// Database name overriding the one in `IRON_CONTROL_DATABASE_URL`.
    #[arg(
        long = "iron-control-database-name",
        env = "IRON_CONTROL_DATABASE_NAME"
    )]
    console_database_name: Option<String>,
    /// At least 2: the Slack channel catalog refresh holds one connection for
    /// its advisory lock while its queries use another.
    #[arg(
        long = "iron-control-database-max-connections",
        env = "IRON_CONTROL_DATABASE_MAX_CONNECTIONS",
        default_value_t = 5,
        value_parser = clap::value_parser!(u32).range(2..)
    )]
    console_database_max_connections: u32,
    /// The read-only Console database pool shared by every client built from
    /// these args.
    #[arg(skip)]
    console_db: OnceLock<PgPool>,
    /// The writable Console pool. `None` until first use.
    #[arg(skip)]
    console_write_db: OnceLock<PgPool>,
}

impl IronControlArgs {
    /// The client api-rs registers its Console model with, on the writable
    /// Console pool.
    fn required_client(&self) -> Result<IronControlClient, ServerError> {
        Ok(IronControlClient::new(self.console_write_db()?))
    }

    /// The shared Console database pool. Call it within a Tokio runtime: the
    /// pool spawns its maintenance task on creation.
    fn console_db(&self) -> Result<PgPool, ServerError> {
        if let Some(pool) = self.console_db.get() {
            return Ok(pool.clone());
        }
        let url = non_empty(self.console_database_url.as_deref()).ok_or_else(|| {
            ServerError::UnsupportedConfig(
                "the Console database is required: set IRON_CONTROL_DATABASE_URL".to_owned(),
            )
        })?;
        let options = console_db_options(url, non_empty(self.console_database_name.as_deref()))?;
        let pool = PgPoolOptions::new()
            .max_connections(self.console_database_max_connections)
            .acquire_timeout(CONSOLE_DB_ACQUIRE_TIMEOUT)
            .connect_lazy_with(options);
        Ok(self.console_db.get_or_init(|| pool).clone())
    }

    /// The writable Console pool, from the same settings as the read-only one.
    /// Call within a Tokio runtime.
    fn console_write_db(&self) -> Result<PgPool, ServerError> {
        if let Some(pool) = self.console_write_db.get() {
            return Ok(pool.clone());
        }
        let url = non_empty(self.console_database_url.as_deref()).ok_or_else(|| {
            ServerError::UnsupportedConfig(
                "the Console database is required: set IRON_CONTROL_DATABASE_URL".to_owned(),
            )
        })?;
        let options =
            console_write_db_options(url, non_empty(self.console_database_name.as_deref()))?;
        let pool = PgPoolOptions::new()
            .max_connections(self.console_database_max_connections)
            .acquire_timeout(CONSOLE_DB_ACQUIRE_TIMEOUT)
            .connect_lazy_with(options);
        Ok(self.console_write_db.get_or_init(|| pool).clone())
    }

    /// Required backend sync settings (admin client + proxy-sync URL).
    fn settings(&self) -> Result<IronControlSettings, ServerError> {
        let client = self.required_client()?;
        let console_url = non_empty(self.url.as_deref()).ok_or_else(|| {
            ServerError::UnsupportedConfig(
                "the Console URL is required: set IRON_CONTROL_URL".to_owned(),
            )
        })?;
        let control_url = non_empty(self.proxy_sync_url.as_deref()).ok_or_else(|| {
            ServerError::UnsupportedConfig(
                "proxy-sync is required: set IRON_CONTROL_PROXY_SYNC_URL".to_owned(),
            )
        })?;
        Ok(IronControlSettings {
            client,
            console_url: console_url.to_owned(),
            control_url: control_url.to_owned(),
        })
    }
}

/// How long a Console database read waits for a connection, including opening
/// one: the pool connects lazily, so a burst of turns can open connections on
/// the request path. This must outlast a resolver retry (glibc waits 5 seconds
/// for a dropped DNS reply), while an unreachable database still fails the turn
/// sooner than sqlx's 30 second default.
const CONSOLE_DB_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(15);

/// Connection options for Console's database. Sessions are read-only by
/// default: Console owns its schema, and the scheduled-task scheduler writes
/// its rows only in explicitly read-write transactions.
fn console_db_options(
    url: &str,
    database_name: Option<&str>,
) -> Result<PgConnectOptions, ServerError> {
    let options = PgConnectOptions::from_str(url).map_err(|_| {
        ServerError::UnsupportedConfig(
            "IRON_CONTROL_DATABASE_URL is not a valid PostgreSQL URL".to_owned(),
        )
    })?;
    let options = match database_name {
        Some(name) => options.database(name),
        None => options,
    };
    Ok(options.options([("default_transaction_read_only", "on")]))
}

/// The writable counterpart of [`console_db_options`], for the Rust Console
/// handlers. Same URL, no read-only transaction default.
fn console_write_db_options(
    url: &str,
    database_name: Option<&str>,
) -> Result<PgConnectOptions, ServerError> {
    let options = PgConnectOptions::from_str(url).map_err(|_| {
        ServerError::UnsupportedConfig(
            "IRON_CONTROL_DATABASE_URL is not a valid PostgreSQL URL".to_owned(),
        )
    })?;
    Ok(match database_name {
        Some(name) => options.database(name),
        None => options,
    })
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

// `centaur-api-server migrate` is parsed before, and independently of, the
// server arguments, so it needs none of the server's configuration and reads
// nothing from the environment.
#[derive(Debug, Parser)]
#[command(
    bin_name = "centaur-api-server migrate",
    about = "Apply database migrations and exit without starting the server"
)]
pub(crate) struct MigrateArgs {
    /// Postgres URL of the database to migrate. Leave the password out and
    /// supply it through PGPASSWORD or a passfile (~/.pgpass) to keep it out of
    /// the process list.
    #[arg(long)]
    pub(crate) database_url: String,
    /// Keyword search backend to install: `paradedb` (requires the pg_search
    /// extension) or `postgres` (built-in full-text search). It must match the
    /// backend the database was first migrated with.
    #[arg(long, value_parser = TextSearchBackend::from_str)]
    pub(crate) text_search: TextSearchBackend,
}

impl MigrateArgs {
    /// Parse `migrate` arguments when the command line starts with `migrate`.
    pub(crate) fn from_command_line() -> Option<Self> {
        if env::args_os().nth(1)? != "migrate" {
            return None;
        }
        Some(Self::parse_from(env::args_os().skip(1)))
    }
}

#[derive(Debug, ClapArgs)]
pub(crate) struct ServerArgs {
    #[arg(long, env = "DATABASE_URL")]
    pub(crate) database_url: String,
    #[arg(long, env = "BIND_ADDR", default_value = "127.0.0.1:8080")]
    pub(crate) bind_addr: SocketAddr,
    #[arg(long, env = "RUN_MIGRATIONS", default_value_t = false)]
    pub(crate) run_migrations: bool,
    /// Keyword search backend that migrations install: `paradedb` (requires
    /// the pg_search extension) or `postgres` (built-in full-text search). A
    /// database keeps the backend it was first migrated with.
    #[arg(
        long,
        env = "DATABASE_TEXT_SEARCH",
        default_value = "paradedb",
        value_parser = TextSearchBackend::from_str
    )]
    pub(crate) text_search: TextSearchBackend,
    /// How long shutdown waits for in-flight executions to finish before
    /// releasing their stdout-owner leases for adoption by a peer. Keep
    /// below the pod's terminationGracePeriodSeconds (35s in the chart) so
    /// the release happens before SIGKILL. 0 releases immediately.
    #[arg(
        long = "shutdown-execution-drain-timeout-secs",
        env = "SHUTDOWN_EXECUTION_DRAIN_TIMEOUT_SECS",
        default_value_t = 20,
        value_parser = clap::value_parser!(u64).range(0..=600)
    )]
    shutdown_execution_drain_timeout_secs: u64,
    /// How often to re-run the orphaned-execution adoption scan after the
    /// startup pass. Executions orphaned while the process is already
    /// running (e.g. a rolling deploy terminating the previous pod mid-turn
    /// after this pod's startup scan) are only recovered by these re-scans,
    /// so the interval bounds how long a handed-off turn stays frozen. A
    /// steady-state tick is a single SELECT (executions with a live
    /// stdout-owner lease are skipped before any session or sandbox reads).
    /// 0 disables re-scans and keeps the startup-only behavior.
    #[arg(
        long = "session-execution-adoption-interval-secs",
        env = "SESSION_EXECUTION_ADOPTION_INTERVAL_SECS",
        default_value_t = 15
    )]
    execution_adoption_interval_secs: u64,
    /// How often to prune expired Absurd checkpoints (7d across all queues) and
    /// expired operational tasks (7d for schedules, 30d for company-context).
    /// Workflow tasks, runs, and idempotency keys in `centaur_workflows` are
    /// preserved. 0 disables cleanup.
    #[arg(
        long = "absurd-cleanup-interval-secs",
        env = "ABSURD_CLEANUP_INTERVAL_SECS",
        default_value_t = 3600
    )]
    absurd_cleanup_interval_secs: u64,
}

#[derive(Debug, ClapArgs)]
struct HandsArgs {
    /// Serve the hand lease API and keep a warm pool of hand pods.
    #[arg(
        id = "hands_enabled",
        long = "hands-enabled",
        env = "CENTAUR_HANDS_ENABLED",
        default_value_t = false,
        action = clap::ArgAction::Set
    )]
    enabled: bool,
    /// Hand image. Users extend the base image and select it here.
    #[arg(id = "hands_image", long = "hands-image", env = "CENTAUR_HANDS_IMAGE")]
    image: Option<String>,
    /// Ready hands the replenisher keeps.
    #[arg(
        id = "hands_pool_size",
        long = "hands-pool-size",
        env = "CENTAUR_HANDS_POOL_SIZE",
        default_value_t = 0
    )]
    pool_size: usize,
    /// Hand container resources as a JSON Kubernetes `ResourceRequirements`
    /// object.
    #[arg(
        id = "hands_resources",
        long = "hands-resources",
        env = "CENTAUR_HANDS_RESOURCES"
    )]
    resources_json: Option<String>,
    /// Shared multi-tenant iron-proxy URL for hands and workflow pods.
    #[arg(
        id = "egress_proxy_url",
        long = "egress-proxy-url",
        env = "CENTAUR_EGRESS_PROXY_URL"
    )]
    egress_proxy_url: Option<String>,
    /// Extra environment variables rendered onto the hand container, as a JSON
    /// object of string key/value pairs.
    #[arg(
        id = "hands_extra_env",
        long = "hands-extra-env",
        env = "CENTAUR_HANDS_EXTRA_ENV"
    )]
    extra_env_json: Option<String>,
    #[arg(
        id = "hands_lease_seconds",
        long = "hands-lease-seconds",
        env = "CENTAUR_HANDS_LEASE_SECONDS",
        default_value_t = 259_200,
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    lease_seconds: u64,
    /// Cap on warming + ready + leased hands. 0 leaves it unbounded.
    #[arg(
        id = "hands_max_hands",
        long = "hands-max-hands",
        env = "CENTAUR_HANDS_MAX_HANDS",
        default_value_t = 20
    )]
    max_hands: usize,
}

impl HandsArgs {
    fn extra_env(&self) -> Result<BTreeMap<String, String>, ServerError> {
        let Some(raw) = self
            .extra_env_json
            .as_deref()
            .map(str::trim)
            .filter(|raw| !raw.is_empty())
        else {
            return Ok(BTreeMap::new());
        };
        let map = serde_json::from_str::<BTreeMap<String, String>>(raw).map_err(|error| {
            ServerError::UnsupportedConfig(format!(
                "CENTAUR_HANDS_EXTRA_ENV must be a JSON object of string key/value pairs: {error}"
            ))
        })?;
        for name in map.keys() {
            if is_reserved_hand_env(name) {
                return Err(ServerError::UnsupportedConfig(format!(
                    "CENTAUR_HANDS_EXTRA_ENV cannot override reserved hand variable `{name}`"
                )));
            }
        }
        Ok(map)
    }
}

fn is_reserved_hand_env(name: &str) -> bool {
    name.starts_with("CENTAUR_HAND_")
        || matches!(
            name,
            "HTTP_PROXY"
                | "HTTPS_PROXY"
                | "http_proxy"
                | "https_proxy"
                | "NO_PROXY"
                | "no_proxy"
                | "HOME"
        )
}

#[derive(Debug, ClapArgs)]
struct SandboxArgs {
    /// The default harness for warm sandboxes. Per-session sandboxes always
    /// run their session's harness (pinned via container args); this only
    /// decides what the warm pool boots ahead of time. Defaults to codex
    /// to match the sandbox image's CMD.
    #[arg(
        long = "session-sandbox-harness",
        env = "SESSION_SANDBOX_HARNESS",
        default_value = "codex"
    )]
    default_harness: HarnessType,
    /// Base HTTP URL of the out-of-sandbox `nanocode` brain
    /// (`centaur-brain`). When set, sessions whose harness is `nanocode` run in
    /// the brain instead of a sandbox; when unset, creating one is rejected.
    #[arg(long = "brain-url", env = "CENTAUR_BRAIN_URL")]
    brain_url: Option<String>,
    #[arg(long = "centaur-default-persona", env = "CENTAUR_DEFAULT_PERSONA")]
    default_persona: Option<String>,
    #[arg(
        long = "session-sandbox-k8s-namespace",
        env = "SESSION_SANDBOX_K8S_NAMESPACE",
        default_value = "centaur-sandbox-e2e"
    )]
    k8s_namespace: String,
    #[arg(long = "session-sandbox-image", env = "SESSION_SANDBOX_IMAGE")]
    agent_image: Option<String>,
    /// Full image reference for MCP Code Mode sandboxes. Defaults to
    /// `centaur-codemode:latest`.
    #[arg(long = "codemode-image", env = "CENTAUR_CODEMODE_IMAGE")]
    codemode_image: Option<String>,
    #[arg(
        long = "session-sandbox-image-pull-policy",
        env = "SESSION_SANDBOX_IMAGE_PULL_POLICY"
    )]
    agent_image_pull_policy: Option<String>,
    #[arg(
        long = "session-sandbox-image-pull-secrets",
        env = "SESSION_SANDBOX_IMAGE_PULL_SECRETS",
        value_delimiter = ','
    )]
    image_pull_secrets: Vec<String>,
    /// Session sandbox container resources as a JSON Kubernetes
    /// `ResourceRequirements` object. The chart renders `sandbox.resources`
    /// into this because api-rs creates these pods at runtime.
    #[arg(long = "session-sandbox-resources", env = "SESSION_SANDBOX_RESOURCES")]
    sandbox_resources_json: Option<String>,
    #[arg(
        long = "session-sandbox-state-volume-enabled",
        env = "SESSION_SANDBOX_STATE_VOLUME_ENABLED",
        default_value_t = false,
        action = clap::ArgAction::Set
    )]
    state_volume_enabled: bool,
    #[arg(
        long = "session-sandbox-state-volume-size",
        env = "SESSION_SANDBOX_STATE_VOLUME_SIZE",
        default_value = "10Gi"
    )]
    state_volume_size: String,
    #[arg(
        long = "session-sandbox-state-volume-storage-class-name",
        env = "SESSION_SANDBOX_STATE_VOLUME_STORAGE_CLASS_NAME"
    )]
    state_volume_storage_class_name: Option<String>,
    #[arg(
        long = "session-sandbox-ready-timeout-secs",
        env = "SESSION_SANDBOX_READY_TIMEOUT_SECS",
        default_value_t = 90
    )]
    ready_timeout_secs: u64,
    #[arg(
        long = "session-sandbox-warm-pool-size",
        env = "SESSION_SANDBOX_WARM_POOL_SIZE",
        default_value_t = 0
    )]
    warm_pool_size: usize,
    /// Warm pools as a JSON list of `{"harness", "repoCache", "persona"?,
    /// "size"}` objects, one per harness, repo-cache access, and persona. A
    /// pool without `persona` serves only sessions without one. Replaces
    /// `SESSION_SANDBOX_WARM_POOL_SIZE` when set.
    #[arg(
        long = "session-sandbox-warm-pools",
        env = "SESSION_SANDBOX_WARM_POOLS"
    )]
    warm_pools_json: Option<String>,
    #[arg(
        long = "session-sandbox-warm-pool-replenish-interval-secs",
        env = "SESSION_SANDBOX_WARM_POOL_REPLENISH_INTERVAL_SECS",
        default_value_t = 5,
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    warm_pool_replenish_interval_secs: u64,
    /// Best-effort admission limit for sandboxes observed as running,
    /// excluding ready warm sandboxes. The
    /// limit rejects new creates and resumes but never evicts existing work.
    /// 0 disables capacity admission.
    #[arg(
        long = "session-sandbox-running-limit",
        env = "SESSION_SANDBOX_RUNNING_LIMIT",
        default_value_t = 0
    )]
    sandbox_running_limit: usize,
    /// Stop any sandbox older than this; sessions replace reaped sandboxes on
    /// their next message. Warm-pool sandboxes age from their claim, and
    /// sandboxes with an active execution are skipped unless that execution
    /// outlived this too. 0 disables the max-lifetime sweep.
    #[arg(
        long = "session-sandbox-max-lifetime-secs",
        env = "SESSION_SANDBOX_MAX_LIFETIME_SECS",
        default_value_t = 259_200
    )]
    sandbox_max_lifetime_secs: u64,
    #[arg(
        long = "session-sandbox-reap-interval-secs",
        env = "SESSION_SANDBOX_REAP_INTERVAL_SECS",
        default_value_t = 300,
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    sandbox_reap_interval_secs: u64,
    /// Minimum age of an iron-proxy resource whose Sandbox no longer exists
    /// before the orphan sweep may delete it.
    #[arg(
        long = "session-sandbox-orphan-sweep-grace-secs",
        env = "SESSION_SANDBOX_ORPHAN_SWEEP_GRACE_SECS",
        default_value_t = 600,
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    sandbox_orphan_sweep_grace_secs: u64,
    #[arg(
        long = "session-sandbox-cleanup-interval-secs",
        env = "SESSION_SANDBOX_CLEANUP_INTERVAL_SECS",
        default_value_t = 300
    )]
    sandbox_cleanup_interval_secs: u64,
    #[arg(
        long = "session-sandbox-idle-cleanup-backstop-secs",
        env = "SESSION_SANDBOX_IDLE_CLEANUP_BACKSTOP_SECS",
        default_value_t = 21_600
    )]
    sandbox_idle_cleanup_backstop_secs: u64,
    #[arg(
        long = "session-sandbox-k8s-context",
        env = "SESSION_SANDBOX_K8S_CONTEXT"
    )]
    k8s_context: Option<String>,
    #[arg(
        long = "session-sandbox-centaur-api-url",
        env = "SESSION_SANDBOX_CENTAUR_API_URL"
    )]
    centaur_api_url_override: Option<String>,
    #[arg(long, env = "CENTAUR_API_URL")]
    centaur_api_url: Option<String>,
    #[arg(long = "repos-path", env = "REPOS_PATH")]
    repos_path: Option<String>,
    #[arg(long = "repos-pvc", env = "REPOS_PVC")]
    repos_pvc: Option<String>,
    #[arg(
        long = "session-sandbox-passthrough-env",
        env = "SESSION_SANDBOX_PASSTHROUGH_ENV",
        value_delimiter = ','
    )]
    passthrough_env: Vec<String>,
    /// Operator-supplied sandbox env as a JSON list of `{"name","value"}`
    /// objects — the chart renders `sandbox.extraEnv` into this (the same
    /// contract as the Python control plane's `KUBERNETES_SANDBOX_EXTRA_ENV`).
    /// Carries the harness OTLP wiring (`OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`,
    /// `OTEL_SERVICE_NAME`, NO_PROXY extras) into every codex sandbox.
    #[arg(long = "session-sandbox-extra-env", env = "SESSION_SANDBOX_EXTRA_ENV")]
    extra_env_json: Option<String>,
    /// Node steering for sandbox **and** iron-proxy pods, as a JSON object of
    /// label key/value pairs. The chart renders `sandbox.nodeSelector` into
    /// this. Sandbox pods are created at runtime rather than by the chart, so a
    /// Helm or kustomize patch cannot reach them — this is the only path.
    ///
    /// Unlike `SESSION_SANDBOX_EXTRA_ENV`, malformed input here is a hard error
    /// rather than a warning: silently dropping node steering would place
    /// sandboxes on whatever the default scheduler picks, which is exactly the
    /// outcome an operator setting it is trying to prevent.
    #[arg(
        long = "session-sandbox-node-selector",
        env = "SESSION_SANDBOX_NODE_SELECTOR"
    )]
    node_selector_json: Option<String>,
    /// Extra metadata annotations for sandbox **and** iron-proxy pods, as a
    /// JSON object of string key/value pairs. The chart renders
    /// `sandbox.podAnnotations` into this. Like the node selector, these reach
    /// the pods through the control plane rather than the chart, because api-rs
    /// creates those pods at runtime and nothing the chart renders can reach
    /// them.
    ///
    /// The motivating case is `karpenter.sh/do-not-disrupt: "true"` (or the
    /// cluster-autoscaler equivalent) so a node consolidation or drift
    /// replacement does not evict a pod while it is serving a turn. Malformed
    /// JSON is a hard error rather than being silently ignored.
    #[arg(
        long = "session-sandbox-pod-annotations",
        env = "SESSION_SANDBOX_POD_ANNOTATIONS"
    )]
    pod_annotations_json: Option<String>,
    /// `hostUsers` for sandbox pods only. Set false to request Kubernetes Pod
    /// user namespaces; unset preserves the cluster default.
    #[arg(
        long = "session-sandbox-host-users",
        env = "SESSION_SANDBOX_HOST_USERS",
        action = clap::ArgAction::Set
    )]
    host_users: Option<bool>,
    /// Kubernetes SecurityContext JSON applied to the agent container only.
    #[arg(
        long = "session-sandbox-container-security-context",
        env = "SESSION_SANDBOX_CONTAINER_SECURITY_CONTEXT"
    )]
    container_security_context_json: Option<String>,
    /// Sandbox/proxy pod tolerations as a JSON array in the Kubernetes
    /// toleration shape. The chart renders `sandbox.tolerations` into this.
    #[arg(
        long = "session-sandbox-tolerations",
        env = "SESSION_SANDBOX_TOLERATIONS"
    )]
    tolerations_json: Option<String>,
    /// `runtimeClassName` for sandbox and iron-proxy pods, e.g. a gVisor class.
    /// The chart renders `sandbox.runtimeClassName` into this.
    #[arg(
        long = "session-sandbox-runtime-class-name",
        env = "SESSION_SANDBOX_RUNTIME_CLASS_NAME"
    )]
    runtime_class_name: Option<String>,
    /// `serviceAccountName` for sandbox pods, e.g. for cloud workload
    /// identity. The chart renders `sandbox.serviceAccountName` into this.
    #[arg(
        long = "session-sandbox-service-account-name",
        env = "SESSION_SANDBOX_SERVICE_ACCOUNT_NAME"
    )]
    service_account_name: Option<String>,
    /// `priorityClassName` for sandbox and iron-proxy pods. Giving sandbox
    /// workloads a dedicated (low) PriorityClass lets the cluster scope a
    /// ResourceQuota to them and evict/preempt them before the control plane.
    /// The chart renders `sandbox.priorityClassName` into this.
    #[arg(
        long = "session-sandbox-priority-class-name",
        env = "SESSION_SANDBOX_PRIORITY_CLASS_NAME"
    )]
    priority_class_name: Option<String>,
    #[command(flatten)]
    tools: ToolDiscoveryArgs,
    #[command(flatten)]
    iron_proxy: IronProxyArgs,
    #[command(flatten)]
    iron_control: IronControlArgs,
    #[arg(
        long = "iron-control-sync-infra-secrets",
        env = "IRON_CONTROL_SYNC_INFRA_SECRETS",
        default_value_t = true,
        action = clap::ArgAction::Set
    )]
    iron_control_sync_infra_secrets: bool,
    /// Base URL of the workflow discovery service, which imports workflow
    /// modules on api-rs's behalf.
    #[arg(long = "workflow-discovery-url", env = "WORKFLOW_DISCOVERY_URL")]
    workflow_discovery_url: Option<String>,
    #[arg(long = "workflow-host-image", env = "WORKFLOW_HOST_IMAGE")]
    workflow_host_image: Option<String>,
    #[arg(
        long = "workflow-host-image-pull-policy",
        env = "WORKFLOW_HOST_IMAGE_PULL_POLICY"
    )]
    workflow_host_image_pull_policy: Option<String>,
    #[arg(long = "workflow-host-command", env = "WORKFLOW_HOST_COMMAND")]
    workflow_host_command: Option<String>,
    /// Workflow-host container resources as a JSON Kubernetes
    /// `ResourceRequirements` object.
    #[arg(long = "workflow-host-resources", env = "WORKFLOW_HOST_RESOURCES")]
    workflow_host_resources_json: Option<String>,
    #[arg(long = "kubernetes-workflow-dirs", env = "KUBERNETES_WORKFLOW_DIRS")]
    kubernetes_workflow_dirs: Option<String>,
    #[command(flatten)]
    tools_source: ToolsArgs,
}

impl SandboxArgs {
    /// Build the iron-control registrar. The warm-pool bootstrap principal
    /// stays roleless until claim-time reassignment binds the session principal.
    async fn iron_control_runtime(&self) -> Result<IronControlRuntime, ServerError> {
        let client = self.iron_control.required_client()?;
        if self.iron_control_sync_infra_secrets {
            let policy = self.iron_proxy.source_policy();
            let roles = self.iron_proxy.roles_to_register()?;
            for (spec, fragment) in &roles {
                register_role_with_retry(&client, spec, fragment, &policy).await?;
            }
        } else {
            let spec = RoleSpec::infra();
            client
                .upsert_role(&IdentityInput {
                    foreign_id: spec.foreign_id,
                    name: spec.name,
                    labels: BTreeMap::from([("managed-by".to_owned(), "centaur".to_owned())]),
                })
                .await?;
        }
        let bootstrap = client
            .upsert_principal(&PrincipalInput {
                foreign_id: "warm-pool-bootstrap".to_owned(),
                name: "Warm pool bootstrap".to_owned(),
                labels: BTreeMap::from([
                    ("managed-by".to_owned(), "centaur".to_owned()),
                    ("purpose".to_owned(), "warm-pool-bootstrap".to_owned()),
                ]),
                kind: None,
                slack_user_id: None,
                slack_channel_id: None,
                slack_team_id: None,
                slack_email: None,
            })
            .await?;
        let workflow_host = client
            .upsert_principal(&PrincipalInput {
                foreign_id: "workflow-host".to_owned(),
                name: "Workflow host".to_owned(),
                labels: BTreeMap::from([
                    ("managed-by".to_owned(), "centaur".to_owned()),
                    ("purpose".to_owned(), "workflow-host".to_owned()),
                ]),
                kind: None,
                slack_user_id: None,
                slack_channel_id: None,
                slack_team_id: None,
                slack_email: None,
            })
            .await?;
        Ok(IronControlRuntime {
            registrar: SessionRegistrar::new(client.clone()),
            warm_pool_bootstrap_principal: bootstrap.id,
            workflow_host_principal: workflow_host.id,
            workflow_principal_registrar: WorkflowPrincipalRegistrar::new(client),
        })
    }

    fn persona_registry(&self) -> Result<PersonaRegistry, ServerError> {
        let default_persona_id = clean_optional_value(self.default_persona.as_deref());
        let public_source_roots = self
            .tools
            .resolve_public_tool_dirs()
            .into_iter()
            .map(|path| path.display().to_string());
        let registry =
            discover_persona_registry(&self.tools.resolve_tool_dirs()?, default_persona_id)?;
        Ok(registry.with_public_source_roots(public_source_roots))
    }

    async fn runtime(&self) -> Result<SandboxRuntime, ServerError> {
        let backend = Arc::new(AgentSandboxBackend::new(
            self.kube_client().await?,
            AgentSandboxConfig::try_from(self)?,
        ));
        let stopped = backend.drain_pod_config_mismatches().await?;
        if !stopped.is_empty() {
            info!(
                stopped_count = stopped.len(),
                "drained sandboxes with stale pod identity or agent security contexts before enabling reuse"
            );
        }
        Ok(SandboxRuntime::backend_with_workload(
            backend,
            self.container_workload_mode()?,
        ))
    }

    fn brain_url(&self) -> Option<String> {
        clean_optional_value(self.brain_url.as_deref())
    }

    async fn workflow_host_sandbox_runtime(
        &self,
        bootstrap_iron_control_principal: &str,
        codemode_token_signer: Option<Arc<TurnTokenSigner>>,
        egress_proxy_url: Option<String>,
    ) -> Result<WorkflowHostSandboxRuntime, ServerError> {
        let egress_proxy_url = clean_optional_value(egress_proxy_url.as_deref());
        let spec =
            self.workflow_host_spec(bootstrap_iron_control_principal, egress_proxy_url.is_some())?;
        let config = self.workflow_job_config(codemode_token_signer, egress_proxy_url)?;
        info!(
            namespace = %config.namespace,
            egress_proxy = config.egress_proxy_url.as_deref().unwrap_or("none"),
            "Python workflows run in single-container Kubernetes Jobs"
        );
        let backend = centaur_api_server::workflow_job_backend::workflow_job_backend(
            self.kube_client().await?,
            config,
        );
        let runtime = SandboxRuntime::backend(backend, spec.clone());
        Ok(WorkflowHostSandboxRuntime::new(runtime, spec))
    }

    fn workflow_job_config(
        &self,
        codemode_token_signer: Option<Arc<TurnTokenSigner>>,
        egress_proxy_url: Option<String>,
    ) -> Result<centaur_api_server::workflow_job_backend::WorkflowJobConfig, ServerError> {
        let mut config = centaur_api_server::workflow_job_backend::WorkflowJobConfig::new(
            self.k8s_namespace.clone(),
        );
        config.image_pull_policy =
            clean_optional_value(self.workflow_host_image_pull_policy.as_deref())
                .or_else(|| self.agent_image_pull_policy.clone());
        config.image_pull_secrets = self
            .image_pull_secrets
            .iter()
            .map(|secret| secret.trim())
            .filter(|secret| !secret.is_empty())
            .map(str::to_owned)
            .collect();
        config.node_selector = self.node_selector()?;
        config.tolerations = self.tolerations()?;
        config.runtime_class_name = clean_optional_value(self.runtime_class_name.as_deref());
        config.priority_class_name = clean_optional_value(self.priority_class_name.as_deref());
        config.host_users = self.host_users;
        config.pod_annotations = self.pod_annotations()?;
        config.egress_proxy_url = egress_proxy_url;
        config.ca_cert_secret_name =
            clean_optional_value(self.iron_proxy.ca.cert_secret_name.as_deref());
        config.ca_cert_secret_key = self.iron_proxy.ca.cert_secret_key.clone();
        config.token_signer = codemode_token_signer;
        config.ready_timeout = Duration::from_secs(self.ready_timeout_secs);
        Ok(config)
    }

    fn workflow_host_spec(
        &self,
        bootstrap_iron_control_principal: &str,
        include_placeholder_env: bool,
    ) -> Result<SandboxSpec, ServerError> {
        let image = self
            .workflow_host_image
            .clone()
            .or_else(|| self.agent_image.clone())
            .unwrap_or_else(|| "centaur-agent:latest".to_owned());
        let command = self.workflow_host_command.clone().unwrap_or_else(|| {
            let interpreter =
                env::var("PYTHON_WORKFLOW_HOST_PYTHON").unwrap_or_else(|_| "python3".to_owned());
            format!("exec {interpreter} {WORKFLOW_HOST_PATH}")
        });
        let mut spec = SandboxSpec::new(image)
            .label("centaur.ai/component", "workflow-run")
            .env("CENTAUR_WORKLOAD", "workflow-host");
        if let Some(resources) = resource_requirements(
            self.workflow_host_resources_json.as_deref(),
            "WORKFLOW_HOST_RESOURCES",
        )? {
            spec = spec.resources(resources);
        }
        spec = spec.command(["/entrypoint.sh"]).args([
            "/bin/sh".to_owned(),
            "-lc".to_owned(),
            command,
        ]);
        spec = spec.env("WORKFLOW_DIRS", self.agent_k8s_workflow_dirs());
        if let Ok(value) =
            env::var("WORKFLOW_HOST_DATABASE_URL").or_else(|_| env::var("DATABASE_URL"))
        {
            spec = spec.env("DATABASE_URL", value);
        }
        if let Ok(value) = env::var("PYTHON_WORKFLOW_HOST_PYTHON") {
            spec = spec.env("PYTHON_WORKFLOW_HOST_PYTHON", value);
        }
        if let Some(repos_path) = clean_optional_value(self.repos_path.as_deref()) {
            spec = spec.mount(
                Mount::new(self.repos_mount_kind(repos_path), SANDBOX_REPOS_MOUNT_PATH).read_only(),
            );
        }
        for (name, value) in self.workflow_host_env_template(include_placeholder_env)? {
            upsert_spec_env(&mut spec, name, value);
        }
        spec = spec.iron_control_principal(bootstrap_iron_control_principal);
        Ok(spec)
    }

    fn agent_k8s_workflow_dirs(&self) -> String {
        if let Some(value) = clean_optional_value(self.kubernetes_workflow_dirs.as_deref()) {
            return value;
        }
        let source_repos = self.tools_source.source_repos();
        if !source_repos.is_empty() {
            return source_repos
                .into_iter()
                .map(|repo| format!("{SANDBOX_REPOS_MOUNT_PATH}/{repo}/workflows"))
                .collect::<Vec<_>>()
                .join(":");
        }
        "/opt/centaur/workflows".to_owned()
    }

    async fn kube_client(&self) -> Result<kube::Client, ServerError> {
        if let Some(context) = self.k8s_context.as_deref() {
            let kube_config = kube::Config::from_kubeconfig(&kube::config::KubeConfigOptions {
                context: Some(context.to_owned()),
                ..kube::config::KubeConfigOptions::default()
            })
            .await?;
            Ok(kube::Client::try_from(kube_config)?)
        } else {
            Ok(kube::Client::try_default().await?)
        }
    }

    fn container_workload_mode(&self) -> Result<SandboxWorkloadMode, ServerError> {
        let image = self
            .agent_image
            .clone()
            .unwrap_or_else(|| DEFAULT_SANDBOX_IMAGE.to_owned());
        let mut workload = SandboxWorkloadMode::codex_app_server(
            image,
            self.codex_app_server_env_template()?,
            self.default_harness.clone(),
        );
        if let Some(resources) = resource_requirements(
            self.sandbox_resources_json.as_deref(),
            "SESSION_SANDBOX_RESOURCES",
        )? {
            workload = workload.resources(resources);
        }
        if let Some(repos_path) = clean_optional_value(self.repos_path.as_deref()) {
            workload = workload.mount(
                Mount::new(self.repos_mount_kind(repos_path), SANDBOX_REPOS_MOUNT_PATH).read_only(),
            );
        }
        Ok(workload)
    }

    fn repos_mount_kind(&self, repos_path: String) -> MountKind {
        if let Some(claim_name) = clean_optional_value(self.repos_pvc.as_deref()) {
            return MountKind::NamedVolume(claim_name);
        }
        MountKind::Bind {
            source_path: repos_path,
        }
    }

    fn codex_app_server_env_template(&self) -> Result<Vec<(String, String)>, ServerError> {
        let mut envs = vec![("CENTAUR_API_URL".to_owned(), self.centaur_api_url())];

        // Single source of truth: propagate this control plane's harness auth
        // modes into the sandbox so the agent's auth.json matches the
        // credential the egress proxy injects — api-rs reads the same
        // CODEX_AUTH_MODE to register the iron-control fragment. Codex defaults
        // to api_key so the agent never silently falls back to the ChatGPT
        // auth.json; CLAUDE_CODE_AUTH_MODE rides along when set.
        let codex_auth_mode = clean_optional_value(env::var("CODEX_AUTH_MODE").ok().as_deref())
            .unwrap_or_else(|| "api_key".to_owned());
        envs.push(("CODEX_AUTH_MODE".to_owned(), codex_auth_mode.clone()));
        if codex_auth_mode == "api_key"
            && let Some(base_url) =
                clean_optional_value(env::var("OPENAI_BASE_URL").ok().as_deref())
        {
            envs.push(("OPENAI_BASE_URL".to_owned(), base_url));
        }
        if let Some(mode) = clean_optional_value(env::var("CLAUDE_CODE_AUTH_MODE").ok().as_deref())
        {
            envs.push(("CLAUDE_CODE_AUTH_MODE".to_owned(), mode));
        }

        // Inject the infra/harness placeholder credentials so env-based
        // consumers send the proxy_value iron-proxy replaces with the real
        // secret: codex's OPENAI_API_KEY (api_key mode -> codex logs in and
        // hits OPENAI_BASE_URL (api.openai.com by default) instead of falling
        // back to the ChatGPT auth.json), git/gh's GITHUB_TOKEN, the slack tool's
        // SLACK_BOT_TOKEN, and the rest of the infra set.
        for (name, value) in self.iron_proxy.sandbox_placeholder_env()? {
            if !envs.iter().any(|(existing, _)| existing == &name) {
                envs.push((name, value));
            }
        }
        if codex_auth_mode == "api_key"
            && !envs
                .iter()
                .any(|(existing, _)| existing == "OPENAI_API_KEY")
        {
            envs.push(("OPENAI_API_KEY".to_owned(), "OPENAI_API_KEY".to_owned()));
        }
        if !envs
            .iter()
            .any(|(existing, _)| existing == "OPENROUTER_API_KEY")
        {
            envs.push((
                "OPENROUTER_API_KEY".to_owned(),
                "OPENROUTER_API_KEY".to_owned(),
            ));
        }
        if !envs
            .iter()
            .any(|(existing, _)| existing == "META_AI_API_KEY")
        {
            envs.push(("META_AI_API_KEY".to_owned(), "META_AI_API_KEY".to_owned()));
        }
        // When Bedrock is enabled, codex's `amazon-bedrock` provider signs with
        // these placeholder AWS credentials and iron-proxy re-signs (SigV4) with
        // the real IAM keys. `aws_auth` is not a `secrets` transform, so the
        // placeholders are injected here rather than via sandbox_placeholder_env.
        for (name, value) in centaur_iron_proxy::bedrock_sandbox_env() {
            if !envs.iter().any(|(existing, _)| existing == &name) {
                envs.push((name, value));
            }
        }

        // OTLP trace wiring rides from this process into every sandbox (the
        // same hardcoded set the Python control plane forwarded). The harness
        // wrapper needs the endpoint + auth header to configure codex's OTLP
        // export — codex's `session_task.turn` spans carry the token usage
        // Laminar prices into cost. The headers value is a secret (Laminar
        // ingest key, ideally ingest-only): it reaches the api-rs process via
        // the chart's secret envFrom, never via values.
        for name in SANDBOX_OTLP_PASSTHROUGH_ENV_KEYS {
            if let Some(value) = clean_optional_value(env::var(name).ok().as_deref())
                && !envs.iter().any(|(existing, _)| existing == name)
            {
                envs.push((name.to_owned(), value));
            }
        }

        for name in self.passthrough_env_names() {
            if let Ok(value) = env::var(name) {
                if let Some((_, existing_value)) = envs
                    .iter_mut()
                    .find(|(existing_name, _)| existing_name == name)
                {
                    *existing_value = value;
                } else {
                    envs.push((name.to_owned(), value));
                }
            }
        }

        // Operator extra env wins over template defaults (same precedence as
        // the Python control plane). Proxy wiring stays safe: the backend's
        // `apply_proxy_env` overrides the pinned proxy vars at create time and
        // merges NO_PROXY instead of replacing it.
        for (name, value) in self.sandbox_extra_env() {
            if let Some((_, existing_value)) = envs
                .iter_mut()
                .find(|(existing_name, _)| existing_name == &name)
            {
                *existing_value = value;
            } else {
                envs.push((name, value));
            }
        }

        Ok(envs)
    }

    /// `SESSION_SANDBOX_NODE_SELECTOR` parsed as a JSON object of label
    /// key/value pairs. Empty or unset yields no selector.
    ///
    /// Invalid input fails startup rather than warning, unlike
    /// [`Self::sandbox_extra_env`]: an ignored node selector silently schedules
    /// sandboxes wherever the default scheduler chooses, and an operator setting
    /// this is trying to prevent exactly that.
    fn node_selector(&self) -> Result<BTreeMap<String, String>, ServerError> {
        let Some(raw) = self
            .node_selector_json
            .as_deref()
            .map(str::trim)
            .filter(|raw| !raw.is_empty())
        else {
            return Ok(BTreeMap::new());
        };
        serde_json::from_str::<BTreeMap<String, String>>(raw).map_err(|error| {
            ServerError::UnsupportedConfig(format!(
                "SESSION_SANDBOX_NODE_SELECTOR must be a JSON object of string \
                 key/value pairs: {error}"
            ))
        })
    }

    /// `SESSION_SANDBOX_POD_ANNOTATIONS` parsed as a JSON object of annotation
    /// key/value pairs. Empty or unset yields no annotations.
    fn pod_annotations(&self) -> Result<BTreeMap<String, String>, ServerError> {
        let Some(raw) = self
            .pod_annotations_json
            .as_deref()
            .map(str::trim)
            .filter(|raw| !raw.is_empty())
        else {
            return Ok(BTreeMap::new());
        };
        serde_json::from_str::<BTreeMap<String, String>>(raw).map_err(|error| {
            ServerError::UnsupportedConfig(format!(
                "SESSION_SANDBOX_POD_ANNOTATIONS must be a JSON object of string \
                 key/value pairs: {error}"
            ))
        })
    }

    /// Parse the agent container's security context. Invalid JSON or wrongly
    /// typed fields fail startup; unknown keys are ignored by the typed parse.
    /// Empty or unset preserves the existing behavior.
    fn container_security_context(&self) -> Result<Option<SecurityContext>, ServerError> {
        let Some(raw) = self
            .container_security_context_json
            .as_deref()
            .map(str::trim)
            .filter(|raw| !raw.is_empty())
        else {
            return Ok(None);
        };
        serde_json::from_str::<SecurityContext>(raw)
            .map(Some)
            .map_err(|error| {
                ServerError::UnsupportedConfig(format!(
                    "SESSION_SANDBOX_CONTAINER_SECURITY_CONTEXT must be a Kubernetes \
                     SecurityContext JSON object: {error}"
                ))
            })
    }

    /// `SESSION_SANDBOX_TOLERATIONS` parsed as a JSON array of Kubernetes
    /// tolerations. Invalid input fails startup for the same reason as
    /// [`Self::node_selector`].
    fn tolerations(&self) -> Result<Vec<Toleration>, ServerError> {
        let Some(raw) = self
            .tolerations_json
            .as_deref()
            .map(str::trim)
            .filter(|raw| !raw.is_empty())
        else {
            return Ok(Vec::new());
        };
        serde_json::from_str::<Vec<Toleration>>(raw).map_err(|error| {
            ServerError::UnsupportedConfig(format!(
                "SESSION_SANDBOX_TOLERATIONS must be a JSON array of tolerations: {error}"
            ))
        })
    }

    /// `SESSION_SANDBOX_EXTRA_ENV` parsed as a JSON list of `{"name","value"}`
    /// objects. Invalid JSON or shapes are ignored (with a warning) rather than
    /// failing startup, matching the Python control plane's behavior.
    fn sandbox_extra_env(&self) -> Vec<(String, String)> {
        let Some(raw) = self
            .extra_env_json
            .as_deref()
            .map(str::trim)
            .filter(|raw| !raw.is_empty())
        else {
            return Vec::new();
        };
        let parsed: serde_json::Value = match serde_json::from_str(raw) {
            Ok(parsed) => parsed,
            Err(error) => {
                warn!(%error, "SESSION_SANDBOX_EXTRA_ENV is not valid JSON; ignoring");
                return Vec::new();
            }
        };
        let Some(items) = parsed.as_array() else {
            warn!("SESSION_SANDBOX_EXTRA_ENV is not a JSON array; ignoring");
            return Vec::new();
        };
        items
            .iter()
            .filter_map(|item| {
                let name = item.get("name")?.as_str()?.trim();
                if name.is_empty() || name.contains('=') {
                    return None;
                }
                let value = match item.get("value") {
                    None | Some(serde_json::Value::Null) => String::new(),
                    Some(serde_json::Value::String(value)) => value.clone(),
                    Some(other) => other.to_string(),
                };
                Some((name.to_owned(), value))
            })
            .collect()
    }

    /// Per-sandbox proxy OTLP egress NetworkPolicy target, derived from the
    /// OTLP endpoint the codex sandbox env will carry. Only in-cluster service
    /// DNS endpoints (`<service>.<namespace>.svc[...]`) map to a namespace
    /// selector.
    fn sandbox_otlp_egress_target(&self) -> Result<Option<OtlpEgressTarget>, ServerError> {
        let envs = self.codex_app_server_env_template()?;
        let endpoint = [
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            "OTEL_EXPORTER_OTLP_ENDPOINT",
        ]
        .into_iter()
        .find_map(|key| {
            envs.iter()
                .find(|(name, value)| name == key && !value.trim().is_empty())
                .map(|(_, value)| value.trim().to_owned())
        });
        let Some(endpoint) = endpoint else {
            return Ok(None);
        };
        match parse_otlp_egress_target(&endpoint) {
            Some(target) => {
                info!(
                    namespace = %target.namespace,
                    port = target.port,
                    endpoint = %endpoint,
                    "sandbox proxy OTLP egress enabled"
                );
                Ok(Some(target))
            }
            None => {
                warn!(
                    endpoint = %endpoint,
                    "sandbox OTLP endpoint is not an in-cluster service DNS name; \
                     no proxy egress NetworkPolicy rule will be created for it"
                );
                Ok(None)
            }
        }
    }

    fn workflow_host_env_template(
        &self,
        include_placeholder_env: bool,
    ) -> Result<Vec<(String, String)>, ServerError> {
        let mut envs = vec![("CENTAUR_API_URL".to_owned(), self.centaur_api_url())];

        if let Some(value) = clean_optional_value(env::var("OPENAI_BASE_URL").ok().as_deref()) {
            envs.push(("OPENAI_BASE_URL".to_owned(), value));
        }

        if include_placeholder_env {
            for (name, value) in self.iron_proxy.sandbox_placeholder_env()? {
                envs.push((name, value));
            }
        }

        if let Some(value) = clean_optional_value(self.tools.tool_dirs.as_deref()) {
            envs.push(("TOOL_DIRS".to_owned(), value));
        }
        if let Some(value) = self
            .tools
            .tools_path
            .as_deref()
            .map(|path| path.to_string_lossy().to_string())
            .and_then(|value| clean_optional_value(Some(value.as_str())))
        {
            envs.push(("TOOLS_PATH".to_owned(), value));
        }
        if let Some(value) = self
            .tools
            .tools_overlay_path
            .as_deref()
            .map(|path| path.to_string_lossy().to_string())
            .and_then(|value| clean_optional_value(Some(value.as_str())))
        {
            envs.push(("TOOLS_OVERLAY_PATH".to_owned(), value));
        }

        for name in self.passthrough_env_names() {
            if let Ok(value) = env::var(name) {
                if let Some((_, existing_value)) = envs
                    .iter_mut()
                    .find(|(existing_name, _)| existing_name == name)
                {
                    *existing_value = value;
                } else {
                    envs.push((name.to_owned(), value));
                }
            }
        }

        Ok(envs)
    }

    fn centaur_api_url(&self) -> String {
        self.centaur_api_url_override
            .as_deref()
            .or(self.centaur_api_url.as_deref())
            .unwrap_or("http://api:8000")
            .to_owned()
    }

    /// The `SESSION_SANDBOX_PASSTHROUGH_ENV` values workflow-host sandboxes
    /// get. Discovery receives the same values, so a module that reads config
    /// at import (for example to enable a schedule) sees what runs see.
    fn passthrough_env(&self) -> BTreeMap<String, String> {
        self.passthrough_env_names()
            .filter_map(|name| env::var(name).ok().map(|value| (name.to_owned(), value)))
            .collect()
    }

    /// The env a discovery pass imports workflows with: the passthrough env,
    /// plus the enablement policy so the host skips disabled modules before
    /// importing them, as it does in api-rs's own filtering.
    fn discovery_env(&self) -> BTreeMap<String, String> {
        let mut discovery_env = self.passthrough_env();
        for name in ["WORKFLOW_ENABLE_MODE", "WORKFLOW_ALLOWED_NAMES"] {
            if let Some(value) = clean_optional_value(env::var(name).ok().as_deref()) {
                discovery_env.insert(name.to_owned(), value);
            }
        }
        discovery_env
    }

    fn passthrough_env_names(&self) -> impl Iterator<Item = &str> {
        self.passthrough_env
            .iter()
            .flat_map(|entry| entry.split(','))
            .map(str::trim)
            .filter(|name| !name.is_empty())
    }

    fn discover_tool_proxy_fragment(
        &self,
    ) -> Result<Option<DiscoveredToolProxyFragment>, ServerError> {
        let tool_dirs = self.tool_proxy_dirs()?;
        let discovered = discover_tool_proxy_fragment(&tool_dirs)?;
        if discovered.secret_count == 0 {
            return Ok(None);
        }
        info!(
            tool_count = discovered.tool_count,
            secret_count = discovered.secret_count,
            "api-rs tool proxy fragment enabled"
        );
        Ok(Some(discovered))
    }

    fn tool_proxy_dirs(&self) -> Result<Vec<PathBuf>, ServerError> {
        if let Some(tools) = self.tools_source.to_config() {
            let sources = ToolGitSource::from_config(&tools);
            let mut dirs = Vec::with_capacity(sources.len());
            for source in sources {
                source.sync()?;
                let tools_dir = source.tools_dir();
                // Skip sources without a tools tree (chart-defaulted subdirs
                // make this a normal case for non-tool overlay repos).
                if !tools_dir.is_dir() {
                    continue;
                }
                dirs.push(tools_dir);
            }
            return Ok(dirs);
        }
        self.tools.resolve_tool_dirs()
    }

    /// `SESSION_SANDBOX_WARM_POOLS`, or a single pool of
    /// `SESSION_SANDBOX_WARM_POOL_SIZE` default-harness sandboxes with full
    /// repo-cache access when unset.
    fn warm_pool_targets(&self) -> Result<Vec<WarmPoolTarget>, ServerError> {
        let Some(raw) = self
            .warm_pools_json
            .as_deref()
            .map(str::trim)
            .filter(|raw| !raw.is_empty())
        else {
            return Ok(vec![WarmPoolTarget {
                harness: self.default_harness.clone(),
                repo_cache: SandboxRepoCacheAccess::All,
                persona: None,
                size: self.warm_pool_size,
            }]);
        };
        let targets: Vec<WarmPoolTarget> = serde_json::from_str(raw).map_err(|error| {
            ServerError::UnsupportedConfig(format!(
                "SESSION_SANDBOX_WARM_POOLS must be a JSON list of \
                 {{\"harness\", \"repoCache\", \"persona\"?, \"size\"}} objects: {error}"
            ))
        })?;
        for (index, target) in targets.iter().enumerate() {
            if targets[..index].iter().any(|earlier| {
                earlier.harness == target.harness
                    && earlier.repo_cache == target.repo_cache
                    && earlier.persona == target.persona
            }) {
                return Err(ServerError::UnsupportedConfig(format!(
                    "SESSION_SANDBOX_WARM_POOLS lists harness {} with repoCache {} and persona {} more than once",
                    target.harness,
                    target.repo_cache.as_str(),
                    target.persona.as_deref().unwrap_or("(none)")
                )));
            }
        }
        Ok(targets)
    }

    fn warm_pool_config(&self, bootstrap_iron_control_principal: &str) -> WarmPoolConfig {
        WarmPoolConfig {
            replenish_interval: Duration::from_secs(self.warm_pool_replenish_interval_secs),
            bootstrap_iron_control_principal: bootstrap_iron_control_principal.to_owned(),
            max_running_sandboxes: (self.sandbox_running_limit > 0)
                .then_some(self.sandbox_running_limit),
        }
    }

    fn sandbox_capacity_config(&self) -> Option<SandboxCapacityConfig> {
        (self.sandbox_running_limit > 0).then_some(SandboxCapacityConfig {
            max_running: self.sandbox_running_limit,
        })
    }

    fn sandbox_reaper_config(&self) -> SandboxReaperConfig {
        let ttl = |secs: u64| (secs > 0).then(|| Duration::from_secs(secs));
        SandboxReaperConfig {
            interval: Duration::from_secs(self.sandbox_reap_interval_secs),
            orphan_sweep_grace: Duration::from_secs(self.sandbox_orphan_sweep_grace_secs),
            max_lifetime: ttl(self.sandbox_max_lifetime_secs),
        }
    }

    fn sandbox_cleanup_config(&self) -> SessionSandboxCleanupConfig {
        let duration = |secs: u64| (secs > 0).then(|| Duration::from_secs(secs));
        SessionSandboxCleanupConfig {
            interval: duration(self.sandbox_cleanup_interval_secs),
            idle_backstop: duration(self.sandbox_idle_cleanup_backstop_secs),
        }
    }
}

const IRON_CONTROL_REGISTER_MAX_ATTEMPTS: u32 = 5;
const IRON_CONTROL_REGISTER_INITIAL_BACKOFF: Duration = Duration::from_millis(250);

async fn register_role_with_retry(
    client: &IronControlClient,
    spec: &RoleSpec,
    fragment: &ProxyFragment,
    policy: &SourcePolicy,
) -> Result<String, RegisterError> {
    let mut backoff = IRON_CONTROL_REGISTER_INITIAL_BACKOFF;
    for attempt in 1..=IRON_CONTROL_REGISTER_MAX_ATTEMPTS {
        match register_role(client, spec, fragment, policy).await {
            Ok(role_id) => return Ok(role_id),
            Err(error)
                if attempt < IRON_CONTROL_REGISTER_MAX_ATTEMPTS
                    && should_retry_iron_control_register(&error) =>
            {
                warn!(
                    %error,
                    role = %spec.foreign_id,
                    attempt,
                    max_attempts = IRON_CONTROL_REGISTER_MAX_ATTEMPTS,
                    backoff_ms = backoff.as_millis(),
                    "iron-control role registration failed; retrying"
                );
                tokio::time::sleep(backoff).await;
                backoff *= 2;
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("iron-control registration retry loop always returns");
}

fn should_retry_iron_control_register(error: &RegisterError) -> bool {
    match error {
        RegisterError::Translate(_) => false,
        RegisterError::Control(IronControlError::PrincipalDerivation(_))
        | RegisterError::Control(IronControlError::SessionPrincipalNotPreapproved { .. }) => false,
        RegisterError::Control(IronControlError::NotFound { .. })
        | RegisterError::Control(IronControlError::InProcess { .. }) => false,
        RegisterError::Control(IronControlError::ConsoleDb(error)) => {
            matches!(error, centaur_console_db::Error::Database(_))
        }
    }
}

#[derive(Debug, ClapArgs)]
struct ToolDiscoveryArgs {
    #[arg(long = "tool-dirs", env = "TOOL_DIRS")]
    tool_dirs: Option<String>,
    #[arg(long = "public-tool-dirs", env = "KUBERNETES_PUBLIC_TOOL_DIRS")]
    public_tool_dirs: Option<String>,
    #[arg(long = "tools-path", env = "TOOLS_PATH")]
    tools_path: Option<PathBuf>,
    #[arg(long = "tools-overlay-path", env = "TOOLS_OVERLAY_PATH")]
    tools_overlay_path: Option<PathBuf>,
    #[arg(long = "plugins-dir", env = "PLUGINS_DIR")]
    plugins_dir: Option<PathBuf>,
    #[arg(long = "tools-config", env = "TOOLS_CONFIG")]
    tools_config: Option<PathBuf>,
}

impl ToolDiscoveryArgs {
    fn resolve_tool_dirs(&self) -> Result<Vec<PathBuf>, ServerError> {
        Ok(ToolDiscoveryConfig {
            tool_dirs: self.tool_dirs.clone(),
            public_tool_dirs: self.public_tool_dirs.clone(),
            tools_path: self.tools_path.clone(),
            tools_overlay_path: self.tools_overlay_path.clone(),
            plugins_dir: self.plugins_dir.clone(),
            tools_config: self.tools_config.clone(),
        }
        .resolve_tool_dirs()?)
    }

    fn resolve_public_tool_dirs(&self) -> Vec<PathBuf> {
        ToolDiscoveryConfig {
            tool_dirs: self.tool_dirs.clone(),
            public_tool_dirs: self.public_tool_dirs.clone(),
            tools_path: self.tools_path.clone(),
            tools_overlay_path: self.tools_overlay_path.clone(),
            plugins_dir: self.plugins_dir.clone(),
            tools_config: self.tools_config.clone(),
        }
        .resolve_public_tool_dirs()
    }
}

impl TryFrom<&SandboxArgs> for AgentSandboxConfig {
    type Error = ServerError;

    fn try_from(args: &SandboxArgs) -> Result<Self, Self::Error> {
        let mut config =
            AgentSandboxConfig::new(args.k8s_namespace.clone(), args.iron_control.settings()?);
        config.image_pull_policy = args.agent_image_pull_policy.clone();
        if args.state_volume_enabled {
            // The sandbox entrypoint persists native harness state here.
            let mut state_volume =
                StateVolumeConfig::new("/home/agent/state", args.state_volume_size.clone());
            state_volume.storage_class_name =
                clean_optional_value(args.state_volume_storage_class_name.as_deref());
            config = config.state_volume(state_volume);
        }
        config.image_pull_secrets = args
            .image_pull_secrets
            .iter()
            .map(|secret| secret.trim())
            .filter(|secret| !secret.is_empty())
            .map(str::to_owned)
            .collect();
        config.node_selector = args.node_selector()?;
        // `Some(empty)` means resume should remove resources retained from an
        // older configuration; `None` is reserved for backend users that do
        // not want resource reconciliation.
        config.default_resources = Some(
            resource_requirements(
                args.sandbox_resources_json.as_deref(),
                "SESSION_SANDBOX_RESOURCES",
            )?
            .unwrap_or_default(),
        );
        config.pod_annotations = args.pod_annotations()?;
        config.host_users = args.host_users;
        config.container_security_context = args.container_security_context()?;
        config.validate()?;
        config.tolerations = args.tolerations()?;
        config.runtime_class_name = args
            .runtime_class_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        config.service_account_name = args
            .service_account_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        config.priority_class_name = args
            .priority_class_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        config.ready_timeout = Duration::from_secs(args.ready_timeout_secs);
        let mut proxy = args.iron_proxy.to_config()?;
        let mut fragments = vec![args.iron_proxy.infra_fragment()?];
        if let Some(tool_fragment) = args.discover_tool_proxy_fragment()? {
            fragments.push(tool_fragment.fragment);
        }
        fragments.append(&mut proxy.fragments);
        proxy.fragments = fragments;
        config.iron_proxy = Some(proxy);
        config.tools = args.tools_source.to_config();
        // The chart label policy handles sandbox OTLP egress; keep the
        // per-sandbox proxy's own in-cluster OTLP egress explicit.
        config.otlp_egress = args.sandbox_otlp_egress_target()?;
        Ok(config)
    }
}

#[derive(Debug, ClapArgs)]
struct ToolsArgs {
    // Tools are git-cloned into each sandbox at boot by a `tools-bootstrap` init
    // container (repo-cache-style) rather than baked into an image, so adding a
    // tool needs no image rebuild. Explicit `id`s avoid clap arg-id collisions
    // with sibling flattened structs.
    #[arg(
        id = "tools_source_repo",
        long = "kubernetes-tools-repo",
        env = "KUBERNETES_TOOLS_REPO"
    )]
    repo: Option<String>,
    #[arg(
        id = "tools_source_ref",
        long = "kubernetes-tools-ref",
        env = "KUBERNETES_TOOLS_REF"
    )]
    git_ref: Option<String>,
    #[arg(
        id = "tools_source_subdir",
        long = "kubernetes-tools-subdir",
        env = "KUBERNETES_TOOLS_SUBDIR",
        default_value = "tools"
    )]
    source_subdir: String,
    // Git-capable image the clone init container runs (the sandbox image carries git).
    #[arg(
        id = "tools_runner_image",
        long = "kubernetes-tools-runner-image",
        env = "KUBERNETES_TOOLS_RUNNER_IMAGE"
    )]
    image: Option<String>,
    #[arg(
        id = "tools_runner_image_pull_policy",
        long = "kubernetes-tools-runner-image-pull-policy",
        env = "KUBERNETES_TOOLS_RUNNER_IMAGE_PULL_POLICY"
    )]
    image_pull_policy: Option<String>,
    // Secret + key holding a GitHub token for private-repo clones (optional).
    #[arg(
        id = "tools_github_token_secret",
        long = "kubernetes-tools-github-token-secret",
        env = "KUBERNETES_TOOLS_GITHUB_TOKEN_SECRET"
    )]
    github_token_secret: Option<String>,
    #[arg(
        id = "tools_github_token_secret_key",
        long = "kubernetes-tools-github-token-secret-key",
        env = "KUBERNETES_TOOLS_GITHUB_TOKEN_SECRET_KEY",
        default_value = "token"
    )]
    github_token_secret_key: String,
    // Optional mounted repo-cache root. When present, sandboxes and api-rs copy
    // tools from `<path>/<repo>/<subdir>` instead of fetching GitHub directly.
    #[arg(
        id = "tools_repo_cache_path",
        long = "kubernetes-tools-repo-cache-path",
        env = "KUBERNETES_TOOLS_REPO_CACHE_PATH"
    )]
    repo_cache_path: Option<String>,
    // Optional PVC claim backing the repo-cache root. When set, sandbox pods mount
    // the repo cache from this PVC instead of using a hostPath.
    #[arg(
        id = "tools_repo_cache_pvc",
        long = "kubernetes-tools-repo-cache-pvc",
        env = "KUBERNETES_TOOLS_REPO_CACHE_PVC"
    )]
    repo_cache_pvc: Option<String>,
    #[arg(
        id = "tools_visibility",
        long = "kubernetes-tools-visibility",
        env = "KUBERNETES_TOOLS_VISIBILITY",
        default_value = "private"
    )]
    visibility: Option<String>,
    #[arg(
        id = "tools_auto_reload",
        long = "kubernetes-tools-auto-reload",
        env = "KUBERNETES_TOOLS_AUTO_RELOAD",
        default_value_t = true,
        action = clap::ArgAction::Set
    )]
    auto_reload: bool,
    #[arg(
        id = "tools_extra_sources",
        long = "kubernetes-tools-extra-sources",
        env = "KUBERNETES_TOOLS_EXTRA_SOURCES"
    )]
    extra_sources: Option<String>,
}

impl ToolsArgs {
    fn source_repos(&self) -> Vec<String> {
        let Some(repo) = clean_optional_value(self.repo.as_deref()) else {
            return Vec::new();
        };
        let mut repos = vec![repo];
        repos.extend(self.extra_sources().into_iter().map(|source| source.repo));
        repos
    }

    fn extra_sources(&self) -> Vec<ToolSource> {
        let Some(value) = clean_optional_value(self.extra_sources.as_deref()) else {
            return Vec::new();
        };
        match serde_json::from_str::<Vec<ToolSourceArg>>(&value) {
            Ok(sources) => sources
                .into_iter()
                .filter_map(ToolSourceArg::into_source)
                .collect(),
            Err(err) => {
                tracing::warn!(error = %err, "invalid KUBERNETES_TOOLS_EXTRA_SOURCES; ignoring extra tool sources");
                Vec::new()
            }
        }
    }

    /// `None` when no repo or runner image is configured (tools disabled).
    fn to_config(&self) -> Option<ToolsConfig> {
        let repo = clean_optional_value(self.repo.as_deref())?;
        let image = clean_optional_value(self.image.as_deref())?;
        let mut config = ToolsConfig::new(repo, image);
        config.image_pull_policy = self.image_pull_policy.clone();
        config.git_ref = clean_optional_value(self.git_ref.as_deref());
        config.visibility = repository_visibility(self.visibility.as_deref());
        if let Some(subdir) = clean_optional_value(Some(self.source_subdir.as_str())) {
            config.source_subdir = subdir;
        }
        if let Some(secret_name) = clean_optional_value(self.github_token_secret.as_deref()) {
            config.github_token = Some(GitHubTokenRef {
                secret_name,
                secret_key: clean_optional_value(Some(self.github_token_secret_key.as_str()))
                    .unwrap_or_else(|| "token".to_owned()),
            });
        }
        config.repo_cache_path = clean_optional_value(self.repo_cache_path.as_deref());
        config.repo_cache_pvc = clean_optional_value(self.repo_cache_pvc.as_deref());
        config.auto_reload = self.auto_reload;
        config.extra_sources = self.extra_sources();
        Some(config)
    }
}

#[derive(Debug, serde::Deserialize)]
struct ToolSourceArg {
    repo: String,
    #[serde(default, rename = "ref")]
    git_ref: Option<String>,
    #[serde(default)]
    subdir: Option<String>,
    #[serde(default)]
    visibility: Option<String>,
}

impl ToolSourceArg {
    fn into_source(self) -> Option<ToolSource> {
        Some(ToolSource {
            repo: clean_optional_value(Some(self.repo.as_str()))?,
            git_ref: self
                .git_ref
                .as_deref()
                .and_then(|value| clean_optional_value(Some(value))),
            source_subdir: self
                .subdir
                .as_deref()
                .and_then(|value| clean_optional_value(Some(value)))
                .unwrap_or_else(|| "tools".to_owned()),
            visibility: repository_visibility(self.visibility.as_deref()),
        })
    }
}

fn repository_visibility(value: Option<&str>) -> String {
    match value.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("public") => "public".to_owned(),
        _ => "private".to_owned(),
    }
}

#[derive(Debug, ClapArgs)]
struct IronProxyArgs {
    #[arg(
        long = "kubernetes-iron-proxy-ssh-enabled",
        env = "KUBERNETES_IRON_PROXY_SSH_ENABLED",
        default_value_t = false
    )]
    ssh_enabled: bool,
    #[arg(
        long = "kubernetes-iron-proxy-ssh-workspace",
        env = "KUBERNETES_IRON_PROXY_SSH_WORKSPACE",
        default_value = "/workspace"
    )]
    ssh_workspace: String,
    /// Stable secret every sandbox's disposable SSH keys are derived from.
    /// Required when SSH is enabled; at least 32 bytes.
    #[arg(
        long = "kubernetes-iron-proxy-ssh-seed",
        env = "CENTAUR_SSH_SEED",
        hide_env_values = true
    )]
    ssh_seed: Option<String>,
    #[arg(
        long = "kubernetes-iron-proxy-image",
        env = "KUBERNETES_IRON_PROXY_IMAGE",
        default_value = "centaur-iron-proxy:latest"
    )]
    image: String,
    #[arg(
        long = "kubernetes-iron-proxy-image-pull-policy",
        env = "KUBERNETES_IRON_PROXY_IMAGE_PULL_POLICY"
    )]
    image_pull_policy: Option<String>,
    #[arg(
        long = "kubernetes-iron-proxy-upstream-deny-cidrs",
        env = "KUBERNETES_IRON_PROXY_UPSTREAM_DENY_CIDRS",
        value_delimiter = ','
    )]
    upstream_deny_cidrs: Vec<String>,
    /// Address ranges of an external core database. Per-sandbox iron-proxy
    /// NetworkPolicies allow egress to them on the database port.
    #[arg(
        long = "kubernetes-iron-proxy-database-cidrs",
        env = "KUBERNETES_IRON_PROXY_DATABASE_CIDRS",
        value_delimiter = ','
    )]
    database_cidrs: Vec<String>,
    /// Pod labels of an in-cluster core database. Per-sandbox iron-proxy
    /// NetworkPolicies allow egress to these pods on the database port.
    #[arg(
        long = "kubernetes-iron-proxy-database-pod-label-selector",
        env = "KUBERNETES_IRON_PROXY_DATABASE_POD_LABEL_SELECTOR",
        value_parser = parse_label_selector_arg
    )]
    database_pod_label_selector: Option<BTreeMap<String, String>>,
    /// Namespace of the in-cluster core database's pods. Defaults to the
    /// sandbox namespace.
    #[arg(
        long = "kubernetes-iron-proxy-database-namespace",
        env = "KUBERNETES_IRON_PROXY_DATABASE_NAMESPACE"
    )]
    database_namespace: Option<String>,
    #[arg(
        long = "kubernetes-iron-proxy-database-port",
        env = "KUBERNETES_IRON_PROXY_DATABASE_PORT",
        default_value_t = 5432
    )]
    database_port: u16,
    /// Per-sandbox iron-proxy container resources as a JSON Kubernetes
    /// `ResourceRequirements` object.
    #[arg(
        long = "kubernetes-iron-proxy-resources",
        env = "KUBERNETES_IRON_PROXY_RESOURCES"
    )]
    resources_json: Option<String>,
    /// Extra environment variables for per-sandbox iron-proxy containers as a
    /// JSON array of Kubernetes `EnvVar` objects.
    #[arg(
        long = "kubernetes-iron-proxy-extra-env",
        env = "KUBERNETES_IRON_PROXY_EXTRA_ENV"
    )]
    iron_proxy_extra_env_json: Option<String>,
    /// Extra `envFrom` sources for per-sandbox iron-proxy containers as a
    /// JSON array of Kubernetes `EnvFromSource` objects.
    #[arg(
        long = "kubernetes-iron-proxy-env-from",
        env = "KUBERNETES_IRON_PROXY_ENV_FROM"
    )]
    iron_proxy_env_from_json: Option<String>,
    #[command(flatten)]
    ca: IronProxyCaArgs,
    #[command(flatten)]
    source: IronProxySourceArgs,
    #[command(flatten)]
    harness: IronProxyHarnessArgs,
    #[arg(
        long = "kubernetes-secret-env-name",
        env = "KUBERNETES_SECRET_ENV_NAME"
    )]
    secret_env_name: Option<String>,
    #[arg(
        long = "kubernetes-bootstrap-secret-name",
        env = "KUBERNETES_BOOTSTRAP_SECRET_NAME"
    )]
    bootstrap_secret_name: Option<String>,
    #[arg(long = "kubernetes-api-pod-label-selector", env = "KUBERNETES_API_POD_LABEL_SELECTOR", value_parser = parse_label_selector_arg)]
    api_pod_label_selector: Option<BTreeMap<String, String>>,
    /// Pod labels for the proxy-sync service that per-sandbox proxies contact.
    #[arg(
        long = "kubernetes-iron-proxy-sync-pod-label-selector",
        env = "KUBERNETES_IRON_PROXY_SYNC_POD_LABEL_SELECTOR",
        value_parser = parse_label_selector_arg
    )]
    proxy_sync_pod_label_selector: Option<BTreeMap<String, String>>,
    /// In-cluster company-context API URL that per-sandbox proxies may reach.
    #[arg(
        long = "kubernetes-iron-proxy-company-context-url",
        env = "KUBERNETES_IRON_PROXY_COMPANY_CONTEXT_URL"
    )]
    company_context_url: Option<String>,
    /// Pod labels for the company-context service.
    #[arg(
        long = "kubernetes-iron-proxy-company-context-pod-label-selector",
        env = "KUBERNETES_IRON_PROXY_COMPANY_CONTEXT_POD_LABEL_SELECTOR",
        value_parser = parse_label_selector_arg
    )]
    company_context_pod_label_selector: Option<BTreeMap<String, String>>,
    /// In-cluster chart-renderer API URL that per-sandbox proxies may reach.
    #[arg(
        long = "kubernetes-iron-proxy-chart-renderer-url",
        env = "KUBERNETES_IRON_PROXY_CHART_RENDERER_URL"
    )]
    chart_renderer_url: Option<String>,
    /// Pod labels for the chart-renderer service.
    #[arg(
        long = "kubernetes-iron-proxy-chart-renderer-pod-label-selector",
        env = "KUBERNETES_IRON_PROXY_CHART_RENDERER_POD_LABEL_SELECTOR",
        value_parser = parse_label_selector_arg
    )]
    chart_renderer_pod_label_selector: Option<BTreeMap<String, String>>,
}

impl IronProxyArgs {
    /// Fails at startup, not at the first sandbox, when SSH is misconfigured.
    fn ssh_config(&self) -> Result<Option<SshProxyConfig>, ServerError> {
        if !self.ssh_enabled {
            return Ok(None);
        }
        let seed = self.ssh_seed.as_deref().ok_or_else(|| {
            ServerError::UnsupportedConfig(
                "KUBERNETES_IRON_PROXY_SSH_ENABLED requires CENTAUR_SSH_SEED".to_owned(),
            )
        })?;
        SshProxyConfig::new(seed, self.ssh_workspace.clone())
            .map(Some)
            .map_err(ServerError::UnsupportedConfig)
    }

    fn to_config(&self) -> Result<IronProxyConfig, ServerError> {
        let (ca_cert_secret_name, ca_key_secret_name) = self.ca.secrets()?;

        let harness_fragments = self.harness.fragments()?;
        let mut config =
            IronProxyConfig::new(self.image.clone(), ca_cert_secret_name, ca_key_secret_name);
        config.ca_cert_secret_key = self.ca.cert_secret_key.clone();
        config.ca_key_secret_key = self.ca.key_secret_key.clone();
        config.image_pull_policy = self.image_pull_policy.clone();
        config.resources = resource_requirements(
            self.resources_json.as_deref(),
            "KUBERNETES_IRON_PROXY_RESOURCES",
        )?;
        config.upstream_deny_cidrs = self
            .upstream_deny_cidrs
            .iter()
            .filter_map(|cidr| non_empty(Some(cidr.as_str())))
            .map(ToOwned::to_owned)
            .collect();
        config.database_cidrs = self
            .database_cidrs
            .iter()
            .filter_map(|cidr| non_empty(Some(cidr.as_str())))
            .map(|cidr| {
                validate_cidr(cidr, "KUBERNETES_IRON_PROXY_DATABASE_CIDRS")?;
                Ok(cidr.to_owned())
            })
            .collect::<Result<_, ServerError>>()?;
        config.database_pod_labels = self.database_pod_label_selector.clone().unwrap_or_default();
        config.database_namespace =
            non_empty(self.database_namespace.as_deref()).map(ToOwned::to_owned);
        config.database_port = self.database_port;
        config.ssh = self.ssh_config()?;

        self.source.apply_to_config(&mut config);
        self.append_source_secret_env(&mut config);
        config.extra_env.extend(iron_proxy_extra_env(
            self.iron_proxy_extra_env_json.as_deref(),
            "KUBERNETES_IRON_PROXY_EXTRA_ENV",
        )?);
        config.env_from = iron_proxy_env_from(
            self.iron_proxy_env_from_json.as_deref(),
            "KUBERNETES_IRON_PROXY_ENV_FROM",
        )?;
        config.fragments = harness_fragments;
        if let Some(labels) = self
            .api_pod_label_selector
            .as_ref()
            .filter(|labels| !labels.is_empty())
        {
            config.api_pod_labels = labels.clone();
        }
        if let Some(labels) = self
            .proxy_sync_pod_label_selector
            .as_ref()
            .filter(|labels| !labels.is_empty())
        {
            config.proxy_sync_pod_labels = labels.clone();
        }
        config.company_context_url =
            non_empty(self.company_context_url.as_deref()).map(ToOwned::to_owned);
        if let Some(labels) = self
            .company_context_pod_label_selector
            .as_ref()
            .filter(|labels| !labels.is_empty())
        {
            config.company_context_pod_labels = labels.clone();
        }
        config.chart_renderer_url =
            non_empty(self.chart_renderer_url.as_deref()).map(ToOwned::to_owned);
        if let Some(labels) = self
            .chart_renderer_pod_label_selector
            .as_ref()
            .filter(|labels| !labels.is_empty())
        {
            config.chart_renderer_pod_labels = labels.clone();
        }
        Ok(config)
    }

    fn source_policy(&self) -> SourcePolicy {
        self.source.policy()
    }

    /// The role to register in iron-control. The shared `infra` role contains
    /// infra and harness secrets, and every session principal is granted that
    /// role (see [`SessionRegistrar`]).
    fn roles_to_register(&self) -> Result<Vec<(RoleSpec, ProxyFragment)>, ServerError> {
        let infra = self.infra_fragment()?;
        Ok(vec![(RoleSpec::infra(), infra)])
    }

    /// The full infra fragment: the shared infra secrets plus every available
    /// harness auth fragment (also infra), selected by auth mode.
    fn infra_fragment(&self) -> Result<ProxyFragment, ServerError> {
        let mut infra = infra_fragment()?;
        for fragment in self.harness.fragments()? {
            merge_fragment(&mut infra, fragment);
        }
        Ok(infra)
    }

    /// Placeholder env (`PLACEHOLDER=PLACEHOLDER`) for the infra/harness
    /// secrets, whose consumers read credentials straight from the environment
    /// (for example codex's `OPENAI_API_KEY`). Discovered tool
    /// secrets contribute nothing here: tools read credentials through the SDK,
    /// whose `StubBackend` already returns the key name iron-proxy matches on,
    /// and the cloudwatch tool embeds its own throwaway SigV4 credentials.
    fn sandbox_placeholder_env(&self) -> Result<BTreeMap<String, String>, ServerError> {
        let mut env = centaur_iron_proxy::placeholder_env(&[self.infra_fragment()?]);
        env.entry(GITHUB_TOKEN_ENV.to_owned())
            .or_insert_with(|| GITHUB_TOKEN_ENV.to_owned());
        env.entry(SLACK_BOT_TOKEN_ENV.to_owned())
            .or_insert_with(|| SLACK_BOT_TOKEN_ENV.to_owned());
        Ok(env)
    }

    /// Auto-inject only the single 1Password auth token required by the active
    /// `secretSource` via `secretKeyRef`, instead of mounting the entire infra
    /// Secret via `envFrom`. Operator `extra_env` is appended after this so
    /// explicit overrides win.
    fn append_source_secret_env(&self, config: &mut IronProxyConfig) {
        let (var_name, secret_name) = match self.source.source {
            SourceKind::OnePasswordConnect => (
                "OP_CONNECT_TOKEN",
                non_empty(self.secret_env_name.as_deref()),
            ),
            SourceKind::OnePassword => (
                "OP_SERVICE_ACCOUNT_TOKEN",
                non_empty(self.bootstrap_secret_name.as_deref())
                    .or_else(|| non_empty(self.secret_env_name.as_deref())),
            ),
            SourceKind::Env => return,
        };
        if let Some(secret_name) = secret_name {
            config
                .extra_env
                .push(secret_key_env(var_name, secret_name, var_name));
        }
    }
}

fn secret_key_env(name: &str, secret_name: &str, key: &str) -> EnvVar {
    EnvVar {
        name: name.to_owned(),
        value_from: Some(EnvVarSource {
            secret_key_ref: Some(SecretKeySelector {
                name: secret_name.to_owned(),
                key: key.to_owned(),
                optional: None,
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn iron_proxy_extra_env(raw: Option<&str>, env_name: &str) -> Result<Vec<EnvVar>, ServerError> {
    let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok(Vec::new());
    };
    let vars = serde_json::from_str::<Vec<EnvVar>>(raw).map_err(|error| {
        ServerError::UnsupportedConfig(format!(
            "{env_name} must be a JSON array of Kubernetes EnvVar objects: {error}"
        ))
    })?;
    for var in &vars {
        if var.name.trim().is_empty() {
            return Err(ServerError::UnsupportedConfig(format!(
                "{env_name} entries must have a non-empty name"
            )));
        }
    }
    Ok(vars)
}

fn iron_proxy_env_from(
    raw: Option<&str>,
    env_name: &str,
) -> Result<Vec<EnvFromSource>, ServerError> {
    let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok(Vec::new());
    };
    serde_json::from_str::<Vec<EnvFromSource>>(raw).map_err(|error| {
        ServerError::UnsupportedConfig(format!(
            "{env_name} must be a JSON array of Kubernetes EnvFromSource objects: {error}"
        ))
    })
}

/// Reject malformed CIDRs at startup; otherwise every per-sandbox proxy
/// NetworkPolicy would fail Kubernetes validation at claim time.
fn validate_cidr(cidr: &str, env_name: &str) -> Result<(), ServerError> {
    let valid = cidr.split_once('/').is_some_and(|(address, prefix)| {
        let max_prefix = match address.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V4(_)) => 32,
            Ok(std::net::IpAddr::V6(_)) => 128,
            Err(_) => return false,
        };
        prefix
            .parse::<u8>()
            .is_ok_and(|prefix| prefix <= max_prefix)
    });
    if valid {
        Ok(())
    } else {
        Err(ServerError::UnsupportedConfig(format!(
            "{env_name} entry {cidr:?} is not a CIDR such as 10.0.0.0/16"
        )))
    }
}

fn resource_requirements(
    raw: Option<&str>,
    env_name: &str,
) -> Result<Option<ResourceRequirements>, ServerError> {
    let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok(None);
    };
    let resources = serde_json::from_str::<ResourceRequirements>(raw).map_err(|error| {
        ServerError::UnsupportedConfig(format!(
            "{env_name} must be a JSON Kubernetes ResourceRequirements object: {error}"
        ))
    })?;
    Ok((!resources.is_empty()).then_some(resources))
}

#[derive(Debug, ClapArgs)]
struct IronProxyCaArgs {
    #[arg(
        long = "kubernetes-firewall-ca-secret-name",
        env = "KUBERNETES_FIREWALL_CA_SECRET_NAME"
    )]
    cert_secret_name: Option<String>,
    #[arg(
        long = "kubernetes-firewall-ca-secret-key",
        env = "KUBERNETES_FIREWALL_CA_SECRET_KEY",
        default_value = "ca-cert.pem"
    )]
    cert_secret_key: String,
    #[arg(
        long = "kubernetes-firewall-ca-key-secret-name",
        env = "KUBERNETES_FIREWALL_CA_KEY_SECRET_NAME"
    )]
    key_secret_name: Option<String>,
    #[arg(
        long = "kubernetes-firewall-ca-key-secret-key",
        env = "KUBERNETES_FIREWALL_CA_KEY_SECRET_KEY",
        default_value = "ca-key.pem"
    )]
    key_secret_key: String,
}

impl IronProxyCaArgs {
    fn secrets(&self) -> Result<(String, String), ServerError> {
        match (&self.cert_secret_name, &self.key_secret_name) {
            (Some(cert), Some(key)) => Ok((cert.clone(), key.clone())),
            (None, None) => Ok((
                "centaur-firewall-ca".to_owned(),
                "centaur-firewall-ca-key".to_owned(),
            )),
            _ => Err(ServerError::MissingIronProxyCaSecret),
        }
    }
}

#[derive(Debug, ClapArgs)]
struct IronProxySourceArgs {
    #[arg(
        long = "kubernetes-firewall-manager-secret-source",
        env = "FIREWALL_MANAGER_SECRET_SOURCE",
        default_value = "env"
    )]
    source: SourceKind,
    #[arg(long = "op-vault", env = "OP_VAULT", default_value = "ai-agents")]
    op_vault: String,
    #[arg(
        long = "kubernetes-firewall-manager-secret-ttl",
        env = "FIREWALL_MANAGER_SECRET_TTL",
        default_value = "10m"
    )]
    secret_ttl: String,
    #[arg(
        long = "kubernetes-op-connect-host",
        env = "KUBERNETES_OP_CONNECT_HOST"
    )]
    op_connect_host: Option<String>,
    #[arg(
        long = "kubernetes-op-connect-app-name",
        env = "KUBERNETES_OP_CONNECT_APP_NAME"
    )]
    op_connect_app_name: Option<String>,
    #[arg(
        long = "kubernetes-op-connect-port",
        env = "KUBERNETES_OP_CONNECT_PORT"
    )]
    op_connect_port: Option<u16>,
}

impl IronProxySourceArgs {
    fn policy(&self) -> SourcePolicy {
        SourcePolicy {
            kind: self.source,
            op_vault: self.op_vault.clone(),
            ttl: self.secret_ttl.clone(),
        }
    }

    fn apply_to_config(&self, config: &mut IronProxyConfig) {
        config.source_policy = self.policy();
        if let Some(app_name) = &self.op_connect_app_name {
            config.op_connect_app_name = app_name.clone();
        }
        if let Some(port) = self
            .op_connect_port
            .or_else(|| self.op_connect_host.as_deref().and_then(parse_host_port))
        {
            config.op_connect_port = port;
        }
        if let Some(host) = non_empty(self.op_connect_host.as_deref()) {
            config.extra_env.push(EnvVar {
                name: "OP_CONNECT_HOST".to_owned(),
                value: Some(host.to_owned()),
                ..Default::default()
            });
        }
    }
}

#[derive(Debug, ClapArgs)]
struct IronProxyHarnessArgs {
    #[arg(
        long = "kubernetes-iron-proxy-harness-engine",
        env = "KUBERNETES_IRON_PROXY_HARNESS_ENGINE",
        default_value = "codex"
    )]
    engine: HarnessType,
    #[arg(
        long = "kubernetes-iron-proxy-harness-auth-mode",
        env = "KUBERNETES_IRON_PROXY_HARNESS_AUTH_MODE"
    )]
    auth_mode: Option<String>,
}

impl IronProxyHarnessArgs {
    fn resolved_auth_mode(&self) -> String {
        self.auth_mode
            .clone()
            .or_else(|| harness_auth_mode_env(&self.engine))
            .unwrap_or_else(|| "api_key".to_owned())
    }

    /// The harness auth fragment — infra, baked in and selected by auth mode.
    /// Carries the harness credential secret(s) and, for access_token, the
    /// token-broker credential.
    fn fragment(&self) -> Result<ProxyFragment, ServerError> {
        let engine = harness_fragment_engine_name(&self.engine);
        let auth_mode = self.resolved_auth_mode();
        // Pi and OMP read placeholder API keys from the environment; they have
        // no subscription (access_token) credential path.
        if matches!(self.engine, HarnessType::Pi | HarnessType::Omp)
            && auth_mode.replace('-', "_") != "api_key"
        {
            let engine = &self.engine;
            return Err(ServerError::UnsupportedConfig(format!(
                "the {engine} harness supports only api_key auth, not {auth_mode}"
            )));
        }
        harness_auth_fragment(engine, &auth_mode)?.ok_or_else(|| {
            ServerError::UnsupportedConfig(format!(
                "no harness auth fragment for engine {engine} auth-mode {auth_mode}"
            ))
        })
    }

    /// Every harness auth fragment to register. The configured engine's
    /// fragment is required (startup fails without it, as before); the other
    /// engines' fragments are added when their engine/auth-mode pair has one,
    /// so sessions restarted onto another harness still get working
    /// credentials through the proxy.
    fn fragments(&self) -> Result<Vec<ProxyFragment>, ServerError> {
        let mut fragments = vec![self.fragment()?];
        for engine in [
            HarnessType::Codex,
            HarnessType::ClaudeCode,
            HarnessType::Amp,
        ] {
            if harness_fragment_engine_name(&engine) == harness_fragment_engine_name(&self.engine) {
                continue;
            }
            let auth_mode = harness_auth_mode_env(&engine).unwrap_or_else(|| "api_key".to_owned());
            if let Some(fragment) =
                harness_auth_fragment(harness_fragment_engine_name(&engine), &auth_mode)?
            {
                fragments.push(fragment);
            }
        }
        if let Some(fragment) = harness_auth_fragment("openrouter", "api_key")? {
            fragments.push(fragment);
        }
        if let Some(fragment) = harness_auth_fragment("meta-ai", "api_key")? {
            fragments.push(fragment);
        }
        // Pi's `google` provider (Gemini through the Generative Language API).
        if let Some(fragment) = harness_auth_fragment("google", "api_key")? {
            fragments.push(fragment);
        }
        if let Ok(raw) = env::var("CODEX_CUSTOM_PROVIDERS") {
            fragments.extend(custom_provider_auth_fragments(&raw)?);
        }
        // Bedrock is opt-in (not the default codex provider): only register its
        // SigV4 re-signing fragment when the operator has set CODEX_BEDROCK_REGION,
        // since the fragment expects AWS keys in the secrets backend.
        if bedrock_enabled()
            && let Some(fragment) = harness_auth_fragment("amazon-bedrock", "api_key")?
        {
            fragments.push(fragment);
        }
        Ok(fragments)
    }
}

const DEFAULT_SANDBOX_IMAGE: &str = "centaur-agent:latest";
const DEFAULT_CODEMODE_IMAGE: &str = "centaur-codemode:latest";
/// Where the sandbox image installs the Python workflow host.
const WORKFLOW_HOST_PATH: &str = "/usr/local/bin/workflow-host";

fn harness_fragment_engine_name(engine: &HarnessType) -> &'static str {
    match engine {
        HarnessType::Codex => "codex",
        HarnessType::Amp => "amp",
        HarnessType::ClaudeCode => "claude-code",
        // nanocode uses OpenAI credentials, like Codex.
        HarnessType::Nanocode => "codex",
        HarnessType::Hermes => "hermes",
        // Pi and OMP default to Anthropic when its key is present.
        HarnessType::Pi | HarnessType::Omp => "claude-code",
    }
}

/// Fold ``source`` into ``target`` so several fragments register under one
/// role: concatenate transforms and postgres listeners, and merge top-level
/// keys (later fragments win on conflict).
fn merge_fragment(target: &mut ProxyFragment, source: ProxyFragment) {
    target.transforms.extend(source.transforms);
    target.postgres.extend(source.postgres);
    target.top_level.extend(source.top_level);
}

fn harness_auth_mode_env(engine: &HarnessType) -> Option<String> {
    match engine {
        HarnessType::Codex | HarnessType::Nanocode => env::var("CODEX_AUTH_MODE").ok(),
        HarnessType::ClaudeCode | HarnessType::Pi | HarnessType::Omp => {
            env::var("CLAUDE_CODE_AUTH_MODE").ok()
        }
        HarnessType::Amp => None,
        // Hermes resolves providers through its own credential store /
        // iron-proxy placeholder injection; no dedicated auth-mode env.
        HarnessType::Hermes => None,
    }
}

fn parse_host_port(value: &str) -> Option<u16> {
    value.rsplit_once(':')?.1.parse().ok()
}

/// Map an OTLP endpoint URL onto a NetworkPolicy egress target. Only
/// in-cluster service DNS hosts (`<service>.<namespace>.svc[...]`) are mapped;
/// the namespace label is the policy's `kubernetes.io/metadata.name`
/// selector. Ports default by scheme when absent.
fn parse_otlp_egress_target(endpoint: &str) -> Option<OtlpEgressTarget> {
    let trimmed = endpoint.trim();
    let (scheme, rest) = trimmed.split_once("://").unwrap_or(("http", trimmed));
    let authority = rest.split('/').next()?.trim();
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, host_port)| host_port)
        .unwrap_or(authority);
    let (host, port) = match host_port.rsplit_once(':') {
        Some((host, port)) => (host, port.parse().ok()?),
        None => (host_port, if scheme == "https" { 443 } else { 80 }),
    };
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 3 || labels[2] != "svc" || labels[0].is_empty() || labels[1].is_empty() {
        return None;
    }
    Some(OtlpEgressTarget {
        namespace: labels[1].to_owned(),
        port,
    })
}

fn clean_optional_value(value: Option<&str>) -> Option<String> {
    non_empty(value).map(ToOwned::to_owned)
}

fn upsert_spec_env(spec: &mut SandboxSpec, name: String, value: String) {
    if let Some(existing) = spec.env.iter_mut().find(|env| env.name == name) {
        existing.value = value;
    } else {
        spec.env
            .push(centaur_sandbox_core::EnvVar::new(name, value));
    }
}

fn parse_label_selector_arg(value: &str) -> Result<BTreeMap<String, String>, String> {
    let mut labels = BTreeMap::new();
    for item in value
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
    {
        let Some((key, value)) = item.split_once('=') else {
            return Err(format!("label selector item {item:?} must be key=value"));
        };
        let key = key.trim();
        let value = value.trim();
        if key.is_empty() || value.is_empty() {
            return Err(format!("label selector item {item:?} must be key=value"));
        }
        labels.insert(key.to_owned(), value.to_owned());
    }
    Ok(labels)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct EnvGuard {
        saved: Vec<(&'static str, Option<String>)>,
    }

    impl EnvGuard {
        fn set(vars: &[(&'static str, &'static str)]) -> Self {
            let saved = vars
                .iter()
                .map(|(name, _)| (*name, env::var(name).ok()))
                .collect();
            for (name, value) in vars {
                // SAFETY: tests that mutate process env hold ENV_LOCK for the
                // duration of the guard, so concurrent tests in this module
                // cannot observe partial mutations.
                unsafe {
                    env::set_var(name, value);
                }
            }
            Self { saved }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (name, value) in self.saved.drain(..) {
                // SAFETY: see EnvGuard::set; the lock outlives the guard.
                unsafe {
                    if let Some(value) = value {
                        env::set_var(name, value);
                    } else {
                        env::remove_var(name);
                    }
                }
            }
        }
    }

    #[test]
    fn migrate_takes_its_database_and_backend_only_from_flags() {
        let _lock = ENV_LOCK.lock().expect("env lock poisoned");
        let _env = EnvGuard::set(&[
            ("DATABASE_URL", "postgres://env.example/centaur"),
            ("DATABASE_TEXT_SEARCH", "postgres"),
        ]);

        let args = MigrateArgs::try_parse_from([
            "migrate",
            "--database-url",
            "postgres://flag.example/centaur",
            "--text-search",
            "paradedb",
        ])
        .expect("migrate flags parse");
        assert_eq!(args.database_url, "postgres://flag.example/centaur");
        assert_eq!(args.text_search, TextSearchBackend::Paradedb);

        for missing in [
            vec!["migrate", "--text-search", "postgres"],
            vec![
                "migrate",
                "--database-url",
                "postgres://flag.example/centaur",
            ],
        ] {
            assert!(
                MigrateArgs::try_parse_from(&missing).is_err(),
                "{missing:?} must fail without falling back to the environment"
            );
        }
    }

    #[test]
    fn iron_control_registration_retry_policy_is_transient_only() {
        assert!(should_retry_iron_control_register(&RegisterError::Control(
            IronControlError::ConsoleDb(centaur_console_db::Error::Database(
                sqlx::Error::PoolTimedOut
            ))
        )));
        assert!(!should_retry_iron_control_register(
            &RegisterError::Control(IronControlError::InProcess {
                operation: "upsert static secret",
                message: "validation failed".to_owned(),
            })
        ));
        assert!(!should_retry_iron_control_register(
            &RegisterError::Control(IronControlError::NotFound {
                resource: "role",
                ident: "missing".to_owned(),
            })
        ));
        assert!(!should_retry_iron_control_register(
            &RegisterError::Translate(centaur_iron_control::TranslateError::Unsupported {
                what: "unsupported transform".to_owned(),
            })
        ));
    }

    #[test]
    fn console_initial_admin_requires_an_email() {
        let parse = |extra: &[&str]| {
            let mut argv = vec![
                "centaur-api-server",
                "--database-url",
                "postgres://postgres:postgres@localhost/centaur",
            ];
            argv.extend_from_slice(extra);
            Args::try_parse_from(argv).unwrap().console_initial_admin()
        };
        assert!(parse(&[]).is_none());
        assert!(parse(&["--console-initial-user-email", " "]).is_none());
        let admin = parse(&[
            "--console-initial-user-email",
            "admin@example.com",
            "--console-initial-user-password",
            "correct horse battery",
        ])
        .expect("an email configures the initial admin");
        assert_eq!(admin.email, "admin@example.com");
        assert_eq!(admin.password, "correct horse battery");
    }

    #[test]
    fn session_principal_admission_defaults_to_automatic_and_accepts_preapproved() {
        let default_args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
        ])
        .unwrap();
        assert_eq!(
            default_args.session_principal_admission(),
            SessionPrincipalAdmission::Automatic
        );

        let restricted_args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--session-principal-admission",
            "preapproved",
        ])
        .unwrap();
        assert_eq!(
            restricted_args.session_principal_admission(),
            SessionPrincipalAdmission::Preapproved
        );
    }

    #[test]
    fn session_event_retention_is_disabled_by_default() {
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
        ])
        .unwrap();

        assert!(args.session_event_retention_config().is_none());
    }

    #[test]
    fn session_event_retention_days_are_bounded() {
        for days in ["0", "3650"] {
            let args = Args::try_parse_from([
                "centaur-api-server",
                "--database-url",
                "postgres://postgres:postgres@localhost/centaur",
                "--session-events-retention-days",
                days,
            ])
            .expect("accept retention boundary");
            let config = args.session_event_retention_config();
            if days == "0" {
                assert!(config.is_none());
            } else {
                assert_eq!(
                    config.expect("retention enabled").retention,
                    Duration::from_secs(3650 * 24 * 60 * 60)
                );
            }
        }
        for days in ["3651", "4294967295"] {
            let error = Args::try_parse_from([
                "centaur-api-server",
                "--database-url",
                "postgres://postgres:postgres@localhost/centaur",
                "--session-events-retention-days",
                days,
            ])
            .expect_err("reject excessive retention");
            assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation);
        }
    }

    #[test]
    fn session_event_retention_has_an_independent_sweep_interval() {
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--session-events-retention-days",
            "7",
            "--session-events-retention-sweep-interval-secs",
            "45",
            "--session-sandbox-cleanup-interval-secs",
            "0",
        ])
        .unwrap();

        let config = args.session_event_retention_config().unwrap();
        assert_eq!(config.retention, Duration::from_secs(7 * 24 * 60 * 60));
        assert_eq!(config.interval, Duration::from_secs(45));
        assert!(!args.sandbox_cleanup_config().is_enabled());
    }

    #[test]
    fn activity_summary_uses_direct_openai_key_by_default() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _env = EnvGuard::set(&[
            ("OPENAI_API_KEY", "sk-test"),
            ("FIREWALL_MANAGER_SECRET_SOURCE", "env"),
            ("KUBERNETES_OP_CONNECT_HOST", ""),
            ("OP_CONNECT_TOKEN", ""),
            ("OP_VAULT", ""),
        ]);
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--session-activity-summary-enabled",
            "true",
        ])
        .unwrap();

        let config = args.activity_summary_config().unwrap();
        assert_eq!(config.api_key, "sk-test");
    }

    #[test]
    fn progress_updates_require_their_feature_flag() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _env = EnvGuard::set(&[("OPENAI_API_KEY", "sk-test")]);
        let parse = |extra: &[&str]| {
            let mut argv = vec![
                "centaur-api-server",
                "--database-url",
                "postgres://postgres:postgres@localhost/centaur",
                "--session-activity-summary-enabled",
                "true",
            ];
            argv.extend_from_slice(extra);
            Args::try_parse_from(argv)
                .unwrap()
                .activity_summary_config()
                .unwrap()
                .progress
        };

        assert!(parse(&[]).is_none());
        let progress = parse(&["--session-progress-update-enabled", "true"]).unwrap();
        assert_eq!(progress.after, Duration::from_secs(60));
        assert_eq!(progress.interval, Duration::from_secs(120));
    }

    #[test]
    fn activity_summary_defaults_to_openai_api_when_global_url_is_unset() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _env = EnvGuard::set(&[("OPENAI_API_KEY", "sk-test"), ("OPENAI_BASE_URL", "")]);
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--session-activity-summary-enabled",
            "true",
        ])
        .unwrap();

        let config = args.activity_summary_config().unwrap();
        assert_eq!(config.base_url, "https://api.openai.com/v1");
    }

    #[test]
    fn activity_summary_uses_global_openai_base_url() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _env = EnvGuard::set(&[
            ("OPENAI_API_KEY", "sk-test"),
            ("OPENAI_BASE_URL", "https://global-compatible.example/v1/"),
        ]);
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--session-activity-summary-enabled",
            "true",
        ])
        .unwrap();

        let config = args.activity_summary_config().unwrap();
        assert_eq!(config.base_url, "https://global-compatible.example/v1");
    }

    #[test]
    fn activity_summary_uses_mounted_openai_key_even_with_onepassword_connect_source() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _env = EnvGuard::set(&[
            ("OPENAI_API_KEY", "sk-mounted"),
            ("FIREWALL_MANAGER_SECRET_SOURCE", "onepassword-connect"),
            (
                "KUBERNETES_OP_CONNECT_HOST",
                "http://onepassword-connect:8080",
            ),
            ("OP_CONNECT_TOKEN", "op-token"),
            ("OP_VAULT", "centaur-agent"),
        ]);
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--session-activity-summary-enabled",
            "true",
        ])
        .unwrap();

        let config = args.activity_summary_config().unwrap();
        assert_eq!(config.api_key, "sk-mounted");
    }

    #[test]
    fn codemode_image_defaults_when_missing_or_blank() {
        let base = [
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
        ];
        for (flags, expected) in [
            (vec![], "centaur-codemode:latest"),
            (vec!["--codemode-image", "   "], "centaur-codemode:latest"),
            (
                vec!["--codemode-image", "registry.local/centaur-codemode:tag"],
                "registry.local/centaur-codemode:tag",
            ),
        ] {
            let args = Args::try_parse_from(base.into_iter().chain(flags)).unwrap();
            assert_eq!(args.codemode_image(), expected);
        }
    }

    #[tokio::test]
    async fn session_sandbox_state_volume_requires_opt_in() {
        for flags in [
            vec![],
            vec![
                "--session-sandbox-state-volume-enabled",
                "false",
                "--session-sandbox-state-volume-size",
                "2Gi",
                "--session-sandbox-state-volume-storage-class-name",
                "fast",
            ],
        ] {
            let args = Args::try_parse_from(
                [
                    "centaur-api-server",
                    "--database-url",
                    "postgres://postgres:postgres@localhost/centaur",
                    "--iron-control-url",
                    "http://console.local",
                    "--iron-control-proxy-sync-url",
                    "http://proxy-sync.local:8080",
                    "--iron-control-database-url",
                    "postgres://console@localhost/console",
                ]
                .into_iter()
                .chain(flags),
            )
            .unwrap();

            let config = AgentSandboxConfig::try_from(&args.sandbox).unwrap();
            assert_eq!(config.state_volume, None);
        }
    }

    #[tokio::test]
    async fn parses_session_sandbox_state_volume() {
        for (storage_class, expected) in [("", None), ("fast", Some("fast"))] {
            let args = Args::try_parse_from([
                "centaur-api-server",
                "--database-url",
                "postgres://postgres:postgres@localhost/centaur",
                "--iron-control-url",
                "http://console.local",
                "--iron-control-proxy-sync-url",
                "http://proxy-sync.local:8080",
                "--iron-control-database-url",
                "postgres://console@localhost/console",
                "--session-sandbox-state-volume-enabled",
                "true",
                "--session-sandbox-state-volume-size",
                "2Gi",
                "--session-sandbox-state-volume-storage-class-name",
                storage_class,
            ])
            .unwrap();

            let config = AgentSandboxConfig::try_from(&args.sandbox).unwrap();
            assert_eq!(
                config.state_volume,
                Some(StateVolumeConfig {
                    mount_path: "/home/agent/state".to_owned(),
                    size: "2Gi".to_owned(),
                    storage_class_name: expected.map(str::to_owned),
                })
            );
        }
    }

    #[test]
    fn execution_adoption_interval_zero_disables_rescans() {
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--session-execution-adoption-interval-secs",
            "0",
        ])
        .unwrap();

        assert_eq!(args.execution_adoption_interval(), None);
    }

    #[test]
    fn absurd_cleanup_defaults_to_hourly_and_zero_disables() {
        let default_args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
        ])
        .unwrap();
        assert_eq!(
            default_args.absurd_cleanup_interval(),
            Some(Duration::from_secs(3600))
        );

        for (secs, expected) in [
            ("0", None),
            ("1", Some(Duration::from_secs(1))),
            ("900", Some(Duration::from_secs(900))),
        ] {
            let args = Args::try_parse_from([
                "centaur-api-server",
                "--database-url",
                "postgres://postgres:postgres@localhost/centaur",
                "--absurd-cleanup-interval-secs",
                secs,
            ])
            .unwrap();
            assert_eq!(args.absurd_cleanup_interval(), expected);
        }
    }

    #[test]
    fn sandbox_reaper_defaults_delete_after_max_lifetime() {
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
        ])
        .unwrap();

        let config = args.sandbox_reaper_config();
        assert_eq!(config.max_lifetime, Some(Duration::from_secs(259_200)));
        assert_eq!(config.orphan_sweep_grace, Duration::from_secs(600));
    }

    #[tokio::test]
    async fn agent_k8s_config_converts_from_sandbox_args() {
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--session-sandbox-k8s-namespace",
            "centaur-test",
            "--session-sandbox-image-pull-policy",
            "IfNotPresent",
            "--session-sandbox-image-pull-secrets",
            "github-access-token-read-packages, extra-secret ",
            "--session-sandbox-ready-timeout-secs",
            "42",
            "--iron-control-url",
            "http://console.local",
            "--iron-control-proxy-sync-url",
            "http://proxy-sync.local:8080",
            "--iron-control-database-url",
            "postgres://console@localhost/console",
        ])
        .unwrap();

        let config = AgentSandboxConfig::try_from(&args.sandbox).unwrap();
        assert_eq!(config.namespace, "centaur-test");
        assert_eq!(config.image_pull_policy.as_deref(), Some("IfNotPresent"));
        assert_eq!(
            config.image_pull_secrets,
            vec!["github-access-token-read-packages", "extra-secret"]
        );
        assert_eq!(config.ready_timeout, Duration::from_secs(42));
        assert!(config.iron_proxy.is_some());
    }

    #[tokio::test]
    async fn proxy_sync_url_is_separate_from_console_url_and_egress_selector() {
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--iron-control-url",
            "http://console.local:3000",
            "--iron-control-proxy-sync-url",
            "http://proxy-sync.local:8080",
            "--iron-control-database-url",
            "postgres://console@localhost/console",
        ])
        .unwrap();

        let settings = args.sandbox.iron_control.settings().unwrap();
        assert_eq!(settings.console_url, "http://console.local:3000");
        assert_eq!(settings.control_url, "http://proxy-sync.local:8080");
        let proxy = args.sandbox.iron_proxy.to_config().unwrap();
        assert_eq!(
            proxy
                .control_plane_pod_labels
                .get("app.kubernetes.io/component"),
            Some(&"console".to_owned())
        );
    }

    #[test]
    fn console_pool_needs_at_least_two_connections() {
        let parse = |max: &str| {
            Args::try_parse_from([
                "centaur-api-server",
                "--database-url",
                "postgres://postgres:postgres@localhost/centaur",
                "--iron-control-database-max-connections",
                max,
            ])
        };
        assert!(parse("1").is_err());
        assert!(parse("2").is_ok());
    }

    #[tokio::test]
    async fn iron_control_requires_the_console_database() {
        let parse = |extra: &[&str]| {
            let mut argv = vec![
                "centaur-api-server",
                "--database-url",
                "postgres://postgres:postgres@localhost/centaur",
            ];
            argv.extend_from_slice(extra);
            Args::try_parse_from(argv).unwrap()
        };
        assert!(
            parse(&[
                "--iron-control-database-url",
                "postgres://console@localhost/console"
            ])
            .sandbox
            .iron_control
            .required_client()
            .is_ok()
        );
        assert!(parse(&[]).sandbox.iron_control.required_client().is_err());
    }

    #[test]
    fn console_database_sessions_are_read_only() {
        let options = console_db_options(
            "postgresql://console:secret@postgres.example:5432",
            Some("console_production"),
        )
        .unwrap();

        assert_eq!(options.get_database(), Some("console_production"));
        assert!(
            options
                .get_options()
                .is_some_and(|options| options.contains("default_transaction_read_only=on")),
            "{:?}",
            options.get_options()
        );
        assert!(console_db_options("not a url", None).is_err());
    }

    #[tokio::test]
    async fn agent_sandboxes_require_the_console_database() {
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--iron-control-url",
            "http://console.local:3000",
            "--iron-control-proxy-sync-url",
            "http://proxy-sync.local:8080",
        ])
        .unwrap();

        assert!(matches!(
            args.sandbox.iron_control.settings(),
            Err(ServerError::UnsupportedConfig(message)) if message.contains("IRON_CONTROL_DATABASE_URL")
        ));
    }

    #[tokio::test]
    async fn agent_sandboxes_require_proxy_sync_url() {
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--iron-control-url",
            "http://console.local:3000",
            "--iron-control-database-url",
            "postgres://console@localhost/console",
        ])
        .unwrap();

        assert!(matches!(
            args.sandbox.iron_control.settings(),
            Err(ServerError::UnsupportedConfig(message)) if message.contains("IRON_CONTROL_PROXY_SYNC_URL")
        ));
    }

    #[tokio::test]
    async fn tools_config_read_from_flags() {
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--iron-control-url",
            "http://console.local",
            "--iron-control-proxy-sync-url",
            "http://proxy-sync.local:8080",
            "--iron-control-database-url",
            "postgres://console@localhost/console",
            "--kubernetes-tools-repo",
            "paradigmxyz/centaur",
            "--kubernetes-tools-ref",
            "main",
            "--kubernetes-tools-runner-image",
            "centaur-agent:test",
            "--kubernetes-tools-repo-cache-path",
            "/var/lib/centaur/repos",
            "--kubernetes-tools-visibility",
            "public",
            "--kubernetes-tools-github-token-secret",
            "centaur-repo-cache-github-token",
        ])
        .unwrap();
        let config = AgentSandboxConfig::try_from(&args.sandbox).unwrap();
        let tools = config.tools.expect("tools should be Some");
        assert_eq!(tools.repo, "paradigmxyz/centaur");
        assert_eq!(tools.git_ref.as_deref(), Some("main"));
        assert_eq!(tools.source_subdir, "tools");
        assert_eq!(tools.visibility, "public");
        assert_eq!(tools.image, "centaur-agent:test");
        assert_eq!(
            tools.repo_cache_path.as_deref(),
            Some("/var/lib/centaur/repos")
        );
        assert!(tools.auto_reload);
        let token = tools.github_token.expect("token should be Some");
        assert_eq!(token.secret_name, "centaur-repo-cache-github-token");
        assert_eq!(token.secret_key, "token");
    }

    #[test]
    fn agent_k8s_workflow_dirs_fan_out_across_extra_sources() {
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--kubernetes-tools-repo",
            "paradigmxyz/centaur",
            "--kubernetes-tools-runner-image",
            "centaur-agent:test",
            "--kubernetes-tools-extra-sources",
            r#"[{"repo":"acme/overlay"},{"repo":"acme/other","subdir":"packages/tools"}]"#,
        ])
        .unwrap();

        // Every source contributes its repo-root `workflows/` tree, base first,
        // colon-joined. The tools `subdir` does not affect the workflows path.
        assert_eq!(
            args.sandbox.agent_k8s_workflow_dirs(),
            "/home/agent/github/paradigmxyz/centaur/workflows:\
             /home/agent/github/acme/overlay/workflows:\
             /home/agent/github/acme/other/workflows",
        );
    }

    #[test]
    fn agent_k8s_workflow_dirs_falls_back_when_tools_disabled() {
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
        ])
        .unwrap();

        assert_eq!(
            args.sandbox.agent_k8s_workflow_dirs(),
            "/opt/centaur/workflows"
        );
    }

    #[test]
    fn agent_k8s_workflow_host_mounts_repos_and_tool_env() {
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--repos-path",
            "/var/lib/centaur/repos",
            "--tools-path",
            "/home/agent/github/paradigmxyz/centaur/tools",
            "--tools-overlay-path",
            "/home/agent/github/tempoxyz/centaur-tempo/tools",
            "--kubernetes-workflow-dirs",
            "/home/agent/github/paradigmxyz/centaur/workflows:/home/agent/github/tempoxyz/centaur-tempo/workflows",
            "--session-sandbox-passthrough-env",
            "TOOLS_PATH,TOOLS_OVERLAY_PATH",
        ])
        .unwrap();

        let spec = args.sandbox.workflow_host_spec("prn_test", true).unwrap();

        assert!(spec.mounts.iter().any(|mount| {
            mount.target_path == SANDBOX_REPOS_MOUNT_PATH
                && mount.read_only
                && mount.kind
                    == MountKind::Bind {
                        source_path: "/var/lib/centaur/repos".to_owned(),
                    }
        }));
        assert_eq!(
            spec.env
                .iter()
                .find(|env| env.name == "TOOLS_PATH")
                .map(|env| env.value.as_str()),
            Some("/home/agent/github/paradigmxyz/centaur/tools")
        );
        assert_eq!(
            spec.env
                .iter()
                .find(|env| env.name == "TOOLS_OVERLAY_PATH")
                .map(|env| env.value.as_str()),
            Some("/home/agent/github/tempoxyz/centaur-tempo/tools")
        );
        assert_eq!(
            spec.env
                .iter()
                .find(|env| env.name == "WORKFLOW_DIRS")
                .map(|env| env.value.as_str()),
            Some(
                "/home/agent/github/paradigmxyz/centaur/workflows:/home/agent/github/tempoxyz/centaur-tempo/workflows"
            )
        );
    }

    #[test]
    fn agent_k8s_workflow_host_mounts_repos_pvc_read_only() {
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--repos-path",
            "/var/lib/centaur/repos",
            "--repos-pvc",
            "centaur-repo-cache",
        ])
        .unwrap();

        let spec = args.sandbox.workflow_host_spec("prn_test", true).unwrap();

        assert!(spec.mounts.iter().any(|mount| {
            mount.target_path == SANDBOX_REPOS_MOUNT_PATH
                && mount.read_only
                && mount.kind == MountKind::NamedVolume("centaur-repo-cache".to_owned())
        }));
    }

    #[test]
    fn discovery_gets_the_passthrough_env_and_enablement_policy() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _env = EnvGuard::set(&[
            (
                "SESSION_SANDBOX_PASSTHROUGH_ENV",
                "ENABLE_FOO_WORKFLOW, UNSET_FLAG",
            ),
            ("ENABLE_FOO_WORKFLOW", "false"),
            ("SLACK_BOT_TOKEN", "xoxb-real"),
            ("WORKFLOW_ENABLE_MODE", "allowlist"),
            ("WORKFLOW_ALLOWED_NAMES", "foo"),
        ]);
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
        ])
        .unwrap();

        assert_eq!(
            args.sandbox.discovery_env(),
            BTreeMap::from([
                ("ENABLE_FOO_WORKFLOW".to_owned(), "false".to_owned()),
                ("WORKFLOW_ALLOWED_NAMES".to_owned(), "foo".to_owned()),
                ("WORKFLOW_ENABLE_MODE".to_owned(), "allowlist".to_owned()),
            ])
        );
        let spec = args.sandbox.workflow_host_spec("prn_test", true).unwrap();
        assert!(
            spec.env
                .iter()
                .any(|env| env.name == "ENABLE_FOO_WORKFLOW" && env.value == "false")
        );
    }

    #[test]
    fn workflow_host_env_template_splits_passthrough_env_from_environment() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _env = EnvGuard::set(&[
            (
                "SESSION_SANDBOX_PASSTHROUGH_ENV",
                "SLACK_ETL_ENABLED,SLACK_BACKFILL_ENABLED",
            ),
            ("SLACK_ETL_ENABLED", "true"),
            ("SLACK_BACKFILL_ENABLED", "true"),
            ("OPENAI_BASE_URL", "https://openai.example.test/v1"),
        ]);
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--session-sandbox-centaur-api-url",
            "http://centaur-api-rs:8080",
        ])
        .unwrap();

        let spec = args.sandbox.workflow_host_spec("prn_test", true).unwrap();

        assert_eq!(
            spec.env
                .iter()
                .find(|env| env.name == "CENTAUR_API_URL")
                .map(|env| env.value.as_str()),
            Some("http://centaur-api-rs:8080")
        );
        assert_eq!(
            spec.env
                .iter()
                .find(|env| env.name == "SLACK_ETL_ENABLED")
                .map(|env| env.value.as_str()),
            Some("true")
        );
        assert_eq!(
            spec.env
                .iter()
                .find(|env| env.name == "OPENAI_BASE_URL")
                .map(|env| env.value.as_str()),
            Some("https://openai.example.test/v1")
        );
        assert_eq!(
            spec.env
                .iter()
                .find(|env| env.name == "SLACK_BACKFILL_ENABLED")
                .map(|env| env.value.as_str()),
            Some("true")
        );
        assert_eq!(
            spec.env
                .iter()
                .find(|env| env.name == GITHUB_TOKEN_ENV)
                .map(|env| env.value.as_str()),
            Some(GITHUB_TOKEN_ENV)
        );
        assert_eq!(
            spec.env
                .iter()
                .find(|env| env.name == SLACK_BOT_TOKEN_ENV)
                .map(|env| env.value.as_str()),
            Some(SLACK_BOT_TOKEN_ENV)
        );

        let no_proxy_spec = args.sandbox.workflow_host_spec("prn_test", false).unwrap();
        assert!(
            !no_proxy_spec
                .env
                .iter()
                .any(|env| env.name == GITHUB_TOKEN_ENV)
        );
        assert!(
            !no_proxy_spec
                .env
                .iter()
                .any(|env| env.name == SLACK_BOT_TOKEN_ENV)
        );
        assert_eq!(
            no_proxy_spec
                .env
                .iter()
                .find(|env| env.name == "CENTAUR_API_URL")
                .map(|env| env.value.as_str()),
            Some("http://centaur-api-rs:8080")
        );
    }

    #[test]
    fn workflow_job_config_uses_ready_timeout_secs() {
        let default_args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
        ])
        .unwrap();
        let default_config = default_args
            .sandbox
            .workflow_job_config(None, None)
            .unwrap();
        assert_eq!(default_config.ready_timeout, Duration::from_secs(90));

        let custom_args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--session-sandbox-ready-timeout-secs",
            "42",
        ])
        .unwrap();
        let custom_config = custom_args.sandbox.workflow_job_config(None, None).unwrap();
        assert_eq!(custom_config.ready_timeout, Duration::from_secs(42));
    }

    #[test]
    fn codex_app_server_env_template_injects_auth_mode_and_placeholder() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _env = EnvGuard::set(&[("OPENAI_BASE_URL", "https://compatible-api.example/v1")]);
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--session-sandbox-centaur-api-url",
            "http://host.docker.internal:8080",
        ])
        .unwrap();

        let env = args.sandbox.codex_app_server_env_template().unwrap();
        // CENTAUR_API_URL is always first.
        assert_eq!(
            env[0],
            (
                "CENTAUR_API_URL".to_owned(),
                "http://host.docker.internal:8080".to_owned()
            )
        );
        // The codex auth mode is propagated so the sandbox agent matches the
        // proxy's registered credential.
        assert!(env.iter().any(|(name, _)| name == "CODEX_AUTH_MODE"));
        assert!(env.iter().any(|(name, value)| {
            name == "OPENAI_BASE_URL" && value == "https://compatible-api.example/v1"
        }));
        // api_key mode (the default) injects the placeholder the egress proxy
        // replaces, so codex logs in and hits api.openai.com instead of
        // falling back to the ChatGPT auth.json.
        assert!(
            env.iter()
                .any(|(name, value)| name == "OPENAI_API_KEY" && value == "OPENAI_API_KEY")
        );
        assert!(
            env.iter()
                .any(|(name, value)| name == GITHUB_TOKEN_ENV && value == GITHUB_TOKEN_ENV)
        );
        assert!(
            env.iter()
                .any(|(name, value)| name == SLACK_BOT_TOKEN_ENV && value == SLACK_BOT_TOKEN_ENV)
        );
        assert!(
            env.iter()
                .any(|(name, value)| name == "OPENROUTER_API_KEY" && value == "OPENROUTER_API_KEY")
        );
        assert!(
            env.iter()
                .any(|(name, value)| name == "META_AI_API_KEY" && value == "META_AI_API_KEY")
        );
        assert!(env.iter().all(|(name, _)| name != "NOUS_API_KEY"));
    }

    #[test]
    fn codex_app_server_env_template_applies_extra_env_last() {
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--session-sandbox-extra-env",
            r#"[
                {"name":"OTEL_EXPORTER_OTLP_TRACES_ENDPOINT","value":"http://laminar-app-server.laminar.svc.cluster.local:8000/v1/traces"},
                {"name":"OTEL_SERVICE_NAME","value":"codex"},
                {"name":"CODEX_AUTH_MODE","value":"chatgpt"},
                {"name":" TOOL_ALLOWLIST ","value":123},
                {"name":"NULL_VALUE"},
                {"name":"  ","value":"skipped"},
                {"name":"BAD=NAME","value":"skipped"}
            ]"#,
        ])
        .unwrap();

        let env = args.sandbox.codex_app_server_env_template().unwrap();
        let value = |key: &str| {
            env.iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.as_str())
        };

        assert_eq!(
            value("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT"),
            Some("http://laminar-app-server.laminar.svc.cluster.local:8000/v1/traces")
        );
        assert_eq!(value("OTEL_SERVICE_NAME"), Some("codex"));
        // Operator extra env overrides template defaults.
        assert_eq!(value("CODEX_AUTH_MODE"), Some("chatgpt"));
        // Names are trimmed and non-string values use their JSON representation.
        assert_eq!(value("TOOL_ALLOWLIST"), Some("123"));
        // Null values become empty strings; invalid names are dropped.
        assert_eq!(value("NULL_VALUE"), Some(""));
        assert!(!env.iter().any(|(name, _)| name == "BAD=NAME"));
        // No duplicate entries for overridden names.
        assert_eq!(
            env.iter()
                .filter(|(name, _)| name == "CODEX_AUTH_MODE")
                .count(),
            1
        );
    }

    #[test]
    fn sandbox_extra_env_ignores_invalid_json() {
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--session-sandbox-extra-env",
            "not-json",
        ])
        .unwrap();

        assert!(args.sandbox.sandbox_extra_env().is_empty());
    }

    #[test]
    fn sandbox_otlp_egress_target_derived_from_extra_env_endpoint() {
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--session-sandbox-extra-env",
            r#"[{"name":"OTEL_EXPORTER_OTLP_TRACES_ENDPOINT","value":"http://laminar-app-server.laminar.svc.cluster.local:8000/v1/traces"}]"#,
        ])
        .unwrap();

        assert_eq!(
            args.sandbox.sandbox_otlp_egress_target().unwrap(),
            Some(OtlpEgressTarget {
                namespace: "laminar".to_owned(),
                port: 8000,
            })
        );
    }

    #[test]
    fn sandbox_security_context_rejects_malformed_json_and_types() {
        for raw in ["not-json", "[]", "null", r#"{"runAsUser":"root"}"#] {
            let args = Args::try_parse_from([
                "centaur-api-server",
                "--database-url",
                "postgres://postgres:postgres@localhost/centaur",
                "--session-sandbox-container-security-context",
                raw,
            ])
            .unwrap();
            assert!(args.sandbox.container_security_context().is_err(), "{raw}");
        }
    }

    #[tokio::test]
    async fn sandbox_security_options_parse_into_backend_config() {
        let parse = |flags: Vec<&str>| {
            Args::try_parse_from(
                [
                    "centaur-api-server",
                    "--database-url",
                    "postgres://postgres:postgres@localhost/centaur",
                    "--iron-control-url",
                    "http://console.local",
                    "--iron-control-proxy-sync-url",
                    "http://proxy-sync.local:8080",
                    "--iron-control-database-url",
                    "postgres://console@localhost/console",
                ]
                .into_iter()
                .chain(flags),
            )
            .unwrap()
        };
        let defaults = parse(vec![]);
        let config = AgentSandboxConfig::try_from(&defaults.sandbox).unwrap();
        assert_eq!(config.host_users, None);
        assert_eq!(config.container_security_context, None);

        for raw in ["", "  ", "{}"] {
            let args = parse(vec!["--session-sandbox-container-security-context", raw]);
            assert!(AgentSandboxConfig::try_from(&args.sandbox).is_ok());
        }

        for host_users in ["true", "false"] {
            let args = parse(vec![
                "--session-sandbox-host-users",
                host_users,
                "--session-sandbox-container-security-context",
                r#"{"runAsNonRoot":true,"runAsUser":1001}"#,
            ]);
            let config = AgentSandboxConfig::try_from(&args.sandbox).unwrap();
            assert_eq!(config.host_users, Some(host_users == "true"));
            let security = config.container_security_context.unwrap();
            assert_eq!(security.run_as_non_root, Some(true));
            assert_eq!(security.run_as_user, Some(1001));
        }

        for host_flags in [
            vec![],
            vec!["--session-sandbox-host-users", "true"],
            vec!["--session-sandbox-host-users", "false"],
        ] {
            let isolated = host_flags.last() == Some(&"false");
            let args = parse(
                host_flags
                    .into_iter()
                    .chain([
                        "--session-sandbox-container-security-context",
                        r#"{"procMount":"Unmasked"}"#,
                    ])
                    .collect(),
            );
            assert_eq!(
                AgentSandboxConfig::try_from(&args.sandbox).is_ok(),
                isolated
            );
        }
    }

    #[test]
    fn node_steering_parses_from_json() {
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--session-sandbox-node-selector",
            r#"{"workload":"centaur-sandbox"}"#,
            "--session-sandbox-tolerations",
            r#"[{"key":"example.com/sandbox","operator":"Exists","effect":"NoSchedule"}]"#,
            "--session-sandbox-runtime-class-name",
            "gvisor",
            "--session-sandbox-service-account-name",
            "centaur-sandbox",
            "--session-sandbox-priority-class-name",
            "centaur-sandbox",
            "--session-sandbox-pod-annotations",
            r#"{"karpenter.sh/do-not-disrupt":"true"}"#,
        ])
        .unwrap();

        assert_eq!(
            args.sandbox.node_selector().unwrap().get("workload"),
            Some(&"centaur-sandbox".to_owned())
        );
        assert_eq!(
            args.sandbox
                .pod_annotations()
                .unwrap()
                .get("karpenter.sh/do-not-disrupt"),
            Some(&"true".to_owned())
        );
        assert_eq!(args.sandbox.tolerations().unwrap().len(), 1);
        assert_eq!(args.sandbox.runtime_class_name.as_deref(), Some("gvisor"));
        assert_eq!(
            args.sandbox.service_account_name.as_deref(),
            Some("centaur-sandbox")
        );
        assert_eq!(
            args.sandbox.priority_class_name.as_deref(),
            Some("centaur-sandbox")
        );
    }

    #[test]
    fn warm_pools_parse_per_harness_and_repo_cache() {
        let parse = |extra: &[&str]| {
            let mut argv = vec![
                "centaur-api-server",
                "--database-url",
                "postgres://postgres:postgres@localhost/centaur",
                "--session-sandbox-harness",
                "claudecode",
                "--session-sandbox-warm-pool-size",
                "3",
            ];
            argv.extend_from_slice(extra);
            Args::try_parse_from(argv)
                .unwrap()
                .sandbox
                .warm_pool_targets()
        };

        assert_eq!(
            parse(&[]).unwrap(),
            vec![WarmPoolTarget {
                harness: HarnessType::ClaudeCode,
                repo_cache: SandboxRepoCacheAccess::All,
                persona: None,
                size: 3,
            }],
            "the legacy size configures one default-harness pool"
        );
        assert_eq!(
            parse(&[
                "--session-sandbox-warm-pools",
                r#"[{"harness":"codex","repoCache":"all","size":2},
                    {"harness":"codex","repoCache":"public","size":1}]"#,
            ])
            .unwrap(),
            vec![
                WarmPoolTarget {
                    harness: HarnessType::Codex,
                    repo_cache: SandboxRepoCacheAccess::All,
                    persona: None,
                    size: 2,
                },
                WarmPoolTarget {
                    harness: HarnessType::Codex,
                    repo_cache: SandboxRepoCacheAccess::Public,
                    persona: None,
                    size: 1,
                },
            ]
        );
        assert_eq!(
            parse(&[
                "--session-sandbox-warm-pools",
                r#"[{"harness":"codex","repoCache":"all","size":2},
                    {"harness":"codex","repoCache":"all","persona":"eng","size":1}]"#,
            ])
            .unwrap()[1],
            WarmPoolTarget {
                harness: HarnessType::Codex,
                repo_cache: SandboxRepoCacheAccess::All,
                persona: Some("eng".to_owned()),
                size: 1,
            },
            "a persona splits a pool from its harness and repo-cache pool"
        );
        assert!(
            parse(&[
                "--session-sandbox-warm-pools",
                r#"[{"harness":"codex","repoCache":"all","persona":"eng","size":2},
                    {"harness":"codex","repoCache":"all","persona":"eng","size":1}]"#,
            ])
            .is_err(),
            "duplicate persona pools are rejected"
        );
        assert!(
            parse(&[
                "--session-sandbox-warm-pools",
                r#"[{"harness":"codex","repoCache":"all","size":2},
                    {"harness":"codex","repoCache":"all","size":1}]"#,
            ])
            .is_err(),
            "duplicate pools are rejected"
        );
        assert!(
            parse(&[
                "--session-sandbox-warm-pools",
                r#"[{"harness":"codex","repoCache":"some","size":1}]"#,
            ])
            .is_err()
        );
    }

    /// Unlike `SESSION_SANDBOX_EXTRA_ENV`, bad node steering fails startup:
    /// silently ignoring it would schedule sandboxes wherever the default
    /// scheduler chooses, which is what setting it is meant to prevent.
    #[test]
    fn invalid_node_steering_is_rejected() {
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--session-sandbox-node-selector",
            "not-json",
        ])
        .unwrap();
        assert!(args.sandbox.node_selector().is_err());

        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--session-sandbox-tolerations",
            r#"{"not":"an array"}"#,
        ])
        .unwrap();
        assert!(args.sandbox.tolerations().is_err());
    }

    #[test]
    fn pod_annotations_parse_string_map() {
        let parse = |raw: &str| {
            Args::try_parse_from([
                "centaur-api-server",
                "--database-url",
                "postgres://postgres:postgres@localhost/centaur",
                "--session-sandbox-pod-annotations",
                raw,
            ])
            .unwrap()
            .sandbox
            .pod_annotations()
        };

        assert!(parse("not-json").is_err());
        assert!(parse(r#"["karpenter.sh/do-not-disrupt"]"#).is_err());
        assert!(parse(r#"{"karpenter.sh/do-not-disrupt": true}"#).is_err());

        assert!(parse("").unwrap().is_empty());
        assert!(parse("{}").unwrap().is_empty());
        let multiline = "line\nbreak";
        let large = "v".repeat(4097);
        let raw = serde_json::json!({
            "karpenter.sh/do-not-disrupt": "true",
            "example.com/multiline": multiline,
            "example.com/large": large,
        })
        .to_string();
        let parsed = parse(&raw).unwrap();
        assert_eq!(parsed["karpenter.sh/do-not-disrupt"], "true");
        assert_eq!(parsed["example.com/multiline"], multiline);
        assert_eq!(parsed["example.com/large"], large);
    }

    /// The only test that mutates the process-level OTLP env keys: keeps all
    /// assertions that depend on their presence or absence sequential so
    /// parallel tests never race on them.
    #[test]
    fn codex_app_server_env_template_forwards_process_otlp_env() {
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
        ])
        .unwrap();

        unsafe {
            for key in SANDBOX_OTLP_PASSTHROUGH_ENV_KEYS {
                env::remove_var(key);
            }
        }
        let envs = args.sandbox.codex_app_server_env_template().unwrap();
        assert!(!envs.iter().any(|(name, _)| name.starts_with("OTEL_")));
        assert_eq!(args.sandbox.sandbox_otlp_egress_target().unwrap(), None);

        unsafe {
            env::set_var(
                "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                "http://laminar-app-server.laminar.svc.cluster.local:8000/v1/traces",
            );
            env::set_var("OTEL_EXPORTER_OTLP_HEADERS", "authorization=Bearer test");
        }
        let envs = args.sandbox.codex_app_server_env_template().unwrap();
        let value = |key: &str| {
            envs.iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.as_str())
        };
        // The harness wrapper reads these to configure codex's OTLP export
        // (endpoint + Laminar ingest auth header).
        assert_eq!(
            value("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT"),
            Some("http://laminar-app-server.laminar.svc.cluster.local:8000/v1/traces")
        );
        assert_eq!(
            value("OTEL_EXPORTER_OTLP_HEADERS"),
            Some("authorization=Bearer test")
        );
        // The egress target derives from the same forwarded endpoint.
        assert_eq!(
            args.sandbox.sandbox_otlp_egress_target().unwrap(),
            Some(OtlpEgressTarget {
                namespace: "laminar".to_owned(),
                port: 8000,
            })
        );
        unsafe {
            for key in SANDBOX_OTLP_PASSTHROUGH_ENV_KEYS {
                env::remove_var(key);
            }
        }
    }

    #[test]
    fn parse_otlp_egress_target_accepts_only_in_cluster_service_dns() {
        assert_eq!(
            parse_otlp_egress_target(
                "http://laminar-app-server.laminar.svc.cluster.local:8000/v1/traces"
            ),
            Some(OtlpEgressTarget {
                namespace: "laminar".to_owned(),
                port: 8000,
            })
        );
        assert_eq!(
            parse_otlp_egress_target("http://collector.observability.svc:4318"),
            Some(OtlpEgressTarget {
                namespace: "observability".to_owned(),
                port: 4318,
            })
        );
        assert_eq!(
            parse_otlp_egress_target("https://collector.observability.svc.cluster.local"),
            Some(OtlpEgressTarget {
                namespace: "observability".to_owned(),
                port: 443,
            })
        );
        // External hosts and bare service names never map to a namespace rule.
        assert_eq!(parse_otlp_egress_target("https://api.honeycomb.io"), None);
        assert_eq!(parse_otlp_egress_target("http://laminar:8000"), None);
        assert_eq!(
            parse_otlp_egress_target("http://laminar-app-server.laminar:8000"),
            None
        );
    }

    #[test]
    fn iron_proxy_secret_sources_never_mount_infra_secret_via_env_from() {
        let _lock = ENV_LOCK.lock().unwrap();
        let base = [
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--kubernetes-firewall-ca-secret-name",
            "centaur-firewall-ca",
            "--kubernetes-firewall-ca-key-secret-name",
            "centaur-firewall-ca-key",
            "--kubernetes-secret-env-name",
            "centaur-secret-env",
        ];

        // env mode: nothing auto-mounted from centaur-secret-env.
        let env_cfg = Args::try_parse_from(
            base.iter()
                .copied()
                .chain(["--kubernetes-firewall-manager-secret-source", "env"]),
        )
        .unwrap()
        .sandbox
        .iron_proxy
        .to_config()
        .unwrap();
        assert!(env_cfg.env_from.is_empty());
        assert!(env_cfg.extra_env.is_empty());

        // onepassword mode: only OP_SERVICE_ACCOUNT_TOKEN via secretKeyRef,
        // preferring bootstrap_secret_name when set.
        let op_cfg = Args::try_parse_from(base.iter().copied().chain([
            "--kubernetes-firewall-manager-secret-source",
            "onepassword",
            "--kubernetes-bootstrap-secret-name",
            "centaur-bootstrap",
        ]))
        .unwrap()
        .sandbox
        .iron_proxy
        .to_config()
        .unwrap();
        assert!(op_cfg.env_from.is_empty());
        assert_eq!(
            op_cfg.extra_env,
            vec![secret_key_env(
                "OP_SERVICE_ACCOUNT_TOKEN",
                "centaur-bootstrap",
                "OP_SERVICE_ACCOUNT_TOKEN",
            )]
        );

        // onepassword-connect mode: only OP_CONNECT_TOKEN via secretKeyRef.
        let connect_cfg = Args::try_parse_from(base.iter().copied().chain([
            "--kubernetes-firewall-manager-secret-source",
            "onepassword-connect",
        ]))
        .unwrap()
        .sandbox
        .iron_proxy
        .to_config()
        .unwrap();
        assert!(connect_cfg.env_from.is_empty());
        assert_eq!(
            connect_cfg.extra_env,
            vec![secret_key_env(
                "OP_CONNECT_TOKEN",
                "centaur-secret-env",
                "OP_CONNECT_TOKEN",
            )]
        );
    }

    #[test]
    fn iron_proxy_extra_env_and_env_from_parse_k8s_objects() {
        let _lock = ENV_LOCK.lock().unwrap();
        let cfg = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--kubernetes-firewall-ca-secret-name",
            "centaur-firewall-ca",
            "--kubernetes-firewall-ca-key-secret-name",
            "centaur-firewall-ca-key",
            "--kubernetes-firewall-manager-secret-source",
            "env",
            "--kubernetes-iron-proxy-extra-env",
            r#"[{"name":"SSL_CERT_FILE","value":"/etc/iron-proxy-ca/ca-cert.pem"},{"name":"OPENAI_API_KEY","valueFrom":{"secretKeyRef":{"name":"my-secrets","key":"OPENAI_API_KEY"}}}]"#,
            "--kubernetes-iron-proxy-env-from",
            r#"[{"secretRef":{"name":"dedicated-proxy-env"}}]"#,
        ])
        .unwrap()
        .sandbox
        .iron_proxy
        .to_config()
        .unwrap();

        assert_eq!(cfg.extra_env.len(), 2);
        assert_eq!(cfg.extra_env[0].name, "SSL_CERT_FILE");
        assert_eq!(
            cfg.extra_env[0].value.as_deref(),
            Some("/etc/iron-proxy-ca/ca-cert.pem")
        );
        assert_eq!(
            cfg.extra_env[1],
            secret_key_env("OPENAI_API_KEY", "my-secrets", "OPENAI_API_KEY")
        );
        assert_eq!(cfg.env_from.len(), 1);
        assert_eq!(
            cfg.env_from[0].secret_ref.as_ref().map(|r| r.name.as_str()),
            Some("dedicated-proxy-env")
        );
    }

    #[test]
    fn iron_proxy_database_cidrs_are_parsed_and_validated() {
        let parse = |cidrs: &str| {
            Args::try_parse_from([
                "centaur-api-server",
                "--database-url",
                "postgres://postgres:postgres@localhost/centaur",
                "--kubernetes-firewall-ca-secret-name",
                "centaur-firewall-ca",
                "--kubernetes-firewall-ca-key-secret-name",
                "centaur-firewall-ca-key",
                "--kubernetes-iron-proxy-database-cidrs",
                cidrs,
                "--kubernetes-iron-proxy-database-port",
                "6432",
            ])
            .unwrap()
            .sandbox
            .iron_proxy
            .to_config()
        };

        let config = parse("10.0.32.0/20,fd00:1::/64").unwrap();
        assert_eq!(
            config.database_cidrs,
            vec!["10.0.32.0/20".to_owned(), "fd00:1::/64".to_owned()]
        );
        assert_eq!(config.database_port, 6432);

        for invalid in ["db.example.com", "10.0.32.0", "10.0.32.0/33"] {
            assert!(parse(invalid).is_err(), "{invalid} must be rejected");
        }
    }

    #[test]
    fn iron_proxy_database_pod_selector_is_parsed() {
        let config = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--kubernetes-firewall-ca-secret-name",
            "centaur-firewall-ca",
            "--kubernetes-firewall-ca-key-secret-name",
            "centaur-firewall-ca-key",
            "--kubernetes-iron-proxy-database-pod-label-selector",
            "cnpg.io/cluster=core-db,cnpg.io/instanceRole=primary",
            "--kubernetes-iron-proxy-database-namespace",
            "databases",
        ])
        .unwrap()
        .sandbox
        .iron_proxy
        .to_config()
        .unwrap();

        assert_eq!(
            config.database_pod_labels,
            BTreeMap::from([
                ("cnpg.io/cluster".to_owned(), "core-db".to_owned()),
                ("cnpg.io/instanceRole".to_owned(), "primary".to_owned()),
            ])
        );
        assert_eq!(config.database_namespace.as_deref(), Some("databases"));
    }

    #[test]
    fn iron_proxy_ssh_requires_a_valid_seed_at_startup() {
        let parse = |extra: &[&str]| {
            let mut argv = vec![
                "centaur-api-server",
                "--database-url",
                "postgres://postgres:postgres@localhost/centaur",
                "--kubernetes-firewall-ca-secret-name",
                "centaur-firewall-ca",
                "--kubernetes-firewall-ca-key-secret-name",
                "centaur-firewall-ca-key",
            ];
            argv.extend_from_slice(extra);
            Args::try_parse_from(argv).unwrap()
        };

        let off = parse(&[]).sandbox.iron_proxy.to_config().unwrap();
        assert!(off.ssh.is_none());
        assert!(
            !off.extra_env
                .iter()
                .any(|var| var.name.starts_with("IRON_SSH"))
        );

        for extra in [
            &["--kubernetes-iron-proxy-ssh-enabled"][..],
            &[
                "--kubernetes-iron-proxy-ssh-enabled",
                "--kubernetes-iron-proxy-ssh-seed",
                "too-short",
            ][..],
        ] {
            assert!(parse(extra).sandbox.iron_proxy.to_config().is_err());
        }

        let on = parse(&[
            "--kubernetes-iron-proxy-ssh-enabled",
            "--kubernetes-iron-proxy-ssh-seed",
            "test-only-seed-with-at-least-32-bytes",
        ])
        .sandbox
        .iron_proxy
        .to_config()
        .unwrap();
        let ssh = on.ssh.expect("SSH enabled");
        assert!(!format!("{ssh:?}").contains("test-only-seed"));
        assert!(
            !on.extra_env
                .iter()
                .any(|var| var.name.starts_with("IRON_SSH"))
        );
    }

    #[test]
    fn iron_proxy_upstream_deny_cidrs_are_parsed() {
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--kubernetes-firewall-ca-secret-name",
            "centaur-firewall-ca",
            "--kubernetes-firewall-ca-key-secret-name",
            "centaur-firewall-ca-key",
            "--kubernetes-iron-proxy-upstream-deny-cidrs",
            "127.0.0.0/8,10.42.0.0/16,10.43.0.0/16",
        ])
        .unwrap();

        let config = args.sandbox.iron_proxy.to_config().unwrap();
        assert_eq!(
            config.upstream_deny_cidrs,
            vec![
                "127.0.0.0/8".to_owned(),
                "10.42.0.0/16".to_owned(),
                "10.43.0.0/16".to_owned(),
            ]
        );
    }

    #[test]
    fn codex_workload_mounts_repos_path_read_only() {
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--repos-path",
            "/var/lib/centaur/repos",
        ])
        .unwrap();

        let workload = args.sandbox.container_workload_mode().unwrap();
        let SandboxWorkloadMode {
            harness, mounts, ..
        } = workload;

        assert_eq!(harness, HarnessType::Codex);
        assert!(mounts.iter().any(|mount| {
            mount.target_path == SANDBOX_REPOS_MOUNT_PATH
                && mount.read_only
                && mount.kind
                    == (MountKind::Bind {
                        source_path: "/var/lib/centaur/repos".to_owned(),
                    })
        }));
    }

    #[test]
    fn codex_workload_mounts_repos_pvc_read_only() {
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--repos-path",
            "/var/lib/centaur/repos",
            "--repos-pvc",
            "centaur-repo-cache",
        ])
        .unwrap();

        let workload = args.sandbox.container_workload_mode().unwrap();
        let SandboxWorkloadMode { mounts, .. } = workload;

        assert!(mounts.iter().any(|mount| {
            mount.target_path == SANDBOX_REPOS_MOUNT_PATH
                && mount.read_only
                && mount.kind == MountKind::NamedVolume("centaur-repo-cache".to_owned())
        }));
    }

    #[tokio::test]
    async fn parses_pod_resource_json_for_all_managed_pods() {
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--session-sandbox-resources",
            r#"{"requests":{"cpu":0.5,"ephemeral-storage":"2Gi"},"limits":{"memory":"4Gi","example.com/gpu":1}}"#,
            "--workflow-host-resources",
            r#"{"requests":{"memory":"1Gi"},"limits":{"memory":"1Gi"}}"#,
            "--kubernetes-iron-proxy-resources",
            r#"{"requests":{"cpu":"50m"}}"#,
            "--iron-control-url",
            "http://console.local",
            "--iron-control-proxy-sync-url",
            "http://proxy-sync.local:8080",
            "--iron-control-database-url",
            "postgres://console@localhost/console",
        ])
        .unwrap();

        let workload = args.sandbox.container_workload_mode().unwrap();
        let SandboxWorkloadMode { resources, .. } = workload;
        assert_eq!(
            resources,
            Some(
                ResourceRequirements::new()
                    .request("cpu", "0.5")
                    .request("ephemeral-storage", "2Gi")
                    .limit("memory", "4Gi")
                    .limit("example.com/gpu", "1")
            )
        );

        let spec = args.sandbox.workflow_host_spec("prn_test", false).unwrap();
        assert_eq!(
            spec.resources,
            Some(
                ResourceRequirements::new()
                    .request("memory", "1Gi")
                    .limit("memory", "1Gi")
            )
        );

        let proxy = args.sandbox.iron_proxy.to_config().unwrap();
        assert_eq!(
            proxy.resources,
            Some(ResourceRequirements::new().request("cpu", "50m"))
        );

        let backend = AgentSandboxConfig::try_from(&args.sandbox).unwrap();
        assert_eq!(
            backend.default_resources,
            Some(
                ResourceRequirements::new()
                    .request("cpu", "0.5")
                    .request("ephemeral-storage", "2Gi")
                    .limit("memory", "4Gi")
                    .limit("example.com/gpu", "1")
            )
        );
    }

    #[tokio::test]
    async fn treats_blank_pod_resource_values_as_unset() {
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--session-sandbox-resources",
            "",
            "--iron-control-url",
            "http://console.local",
            "--iron-control-proxy-sync-url",
            "http://proxy-sync.local:8080",
            "--iron-control-database-url",
            "postgres://console@localhost/console",
        ])
        .unwrap();

        let workload = args.sandbox.container_workload_mode().unwrap();
        let SandboxWorkloadMode { resources, .. } = workload;
        assert_eq!(resources, None);

        assert_eq!(
            args.sandbox
                .workflow_host_spec("prn_test", false)
                .unwrap()
                .resources,
            None
        );
        assert_eq!(
            AgentSandboxConfig::try_from(&args.sandbox)
                .unwrap()
                .default_resources,
            Some(ResourceRequirements::default())
        );
    }

    #[test]
    fn rejects_malformed_pod_resource_json() {
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--session-sandbox-resources",
            r#"{"request":{"cpu":"500m"}}"#,
        ])
        .unwrap();

        let error = args.sandbox.container_workload_mode().unwrap_err();
        assert!(error.to_string().contains("SESSION_SANDBOX_RESOURCES"));
        assert!(error.to_string().contains("unknown field `request`"));
    }

    #[test]
    fn parses_harness_type_enum_for_iron_proxy() {
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--kubernetes-iron-proxy-harness-engine",
            "claudecode",
        ])
        .unwrap();

        assert_eq!(
            args.sandbox.iron_proxy.harness.engine,
            HarnessType::ClaudeCode
        );
    }

    #[test]
    fn nanocode_reuses_the_codex_proxy_fragment() {
        let _guard = ENV_LOCK.lock().unwrap();
        let _env = EnvGuard::set(&[("CODEX_AUTH_MODE", "access_token")]);

        assert_eq!(
            harness_fragment_engine_name(&HarnessType::Nanocode),
            harness_fragment_engine_name(&HarnessType::Codex)
        );
        assert_eq!(
            harness_auth_mode_env(&HarnessType::Nanocode).as_deref(),
            Some("access_token")
        );
    }

    #[test]
    fn pi_uses_anthropic_api_key_placeholder_and_rejects_access_token() {
        let _guard = ENV_LOCK.lock().unwrap();
        let _env = EnvGuard::set(&[("CLAUDE_CODE_AUTH_MODE", "api_key")]);
        for engine in [HarnessType::Pi, HarnessType::Omp] {
            let pi = |auth_mode: Option<&str>| IronProxyHarnessArgs {
                engine: engine.clone(),
                auth_mode: auth_mode.map(str::to_owned),
            };

            let fragment = pi(None).fragment().unwrap();
            let replaced: Vec<_> = fragment
                .transforms
                .iter()
                .flat_map(|transform| &transform.config.secrets)
                .filter_map(|secret| secret.replace.as_ref()?.proxy_value.as_deref())
                .collect();
            assert_eq!(replaced, ["ANTHROPIC_API_KEY"]);
            pi(Some("api-key")).fragment().unwrap();

            let error = pi(Some("access_token")).fragment().unwrap_err();
            assert!(error.to_string().contains("only api_key"), "{error}");
        }
    }

    #[test]
    fn hermes_default_has_a_native_provider_proxy_fragment() {
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--kubernetes-iron-proxy-harness-engine",
            "hermes",
            "--kubernetes-iron-proxy-harness-auth-mode",
            "api_key",
        ])
        .unwrap();

        let fragment = args.sandbox.iron_proxy.harness.fragment().unwrap();
        let placeholders = centaur_iron_proxy::placeholder_env(&[fragment]);
        assert_eq!(
            placeholders.get("NOUS_API_KEY").map(String::as_str),
            Some("NOUS_API_KEY")
        );
    }

    #[test]
    fn hands_defaults_to_72h_lease_and_parses_extra_env() {
        let args = Args::try_parse_from([
            "centaur-api-server",
            "--database-url",
            "postgres://postgres:postgres@localhost/centaur",
            "--hands-extra-env",
            r#"{"FOO":"bar","GITHUB_TOKEN":"GITHUB_TOKEN"}"#,
        ])
        .unwrap();

        assert_eq!(args.hands.lease_seconds, 259_200);
        assert_eq!(
            args.hands.extra_env().unwrap(),
            BTreeMap::from([
                ("FOO".to_owned(), "bar".to_owned()),
                ("GITHUB_TOKEN".to_owned(), "GITHUB_TOKEN".to_owned()),
            ])
        );
    }

    #[test]
    fn hands_extra_env_rejects_reserved_daemon_and_proxy_vars() {
        for reserved in [
            "CENTAUR_HAND_LISTEN",
            "CENTAUR_HAND_HEALTH_LISTEN",
            "CENTAUR_HAND_TOKEN_FILE",
            "CENTAUR_HAND_WORKSPACE",
            "CENTAUR_HAND_CUSTOM",
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "http_proxy",
            "https_proxy",
            "NO_PROXY",
            "no_proxy",
            "HOME",
        ] {
            let json = format!(r#"{{"{reserved}":"override"}}"#);
            let args = Args::try_parse_from([
                "centaur-api-server",
                "--database-url",
                "postgres://postgres:postgres@localhost/centaur",
                "--hands-extra-env",
                &json,
            ])
            .unwrap();
            let err = args
                .hands
                .extra_env()
                .expect_err(&format!("expected {reserved} to be rejected"));
            let msg = err.to_string();
            assert!(
                msg.contains("CENTAUR_HANDS_EXTRA_ENV") && msg.contains(reserved),
                "unexpected error for {reserved}: {msg}"
            );
        }
    }
}
