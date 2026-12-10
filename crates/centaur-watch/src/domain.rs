//! Domain types, validation, authorization seam, and deterministic wake formatting
//! for `centaur-watch`.

use std::{collections::BTreeSet, fmt, str::FromStr};

use async_trait::async_trait;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use thiserror::Error;
use time::OffsetDateTime;

/// Default watch lifetime when the caller does not specify `ttl_seconds` (24 hours).
pub const DEFAULT_TTL_SECS: i64 = 24 * 60 * 60;
/// Minimum allowed watch TTL (1 minute).
pub const MIN_TTL_SECS: i64 = 60;
/// Maximum allowed watch TTL (7 days).
pub const MAX_TTL_SECS: i64 = 7 * 24 * 60 * 60;
/// Default fallback reconciliation interval (15 minutes).
pub const DEFAULT_FALLBACK_SECS: i64 = 15 * 60;
/// Maximum allowed coalescing debounce window for an inbound signal (5 minutes).
pub const MAX_DEBOUNCE_SECS: i64 = 300;
/// Default worker lease duration while preparing/submitting a dispatch (60 seconds).
pub const DEFAULT_DISPATCH_LEASE_SECS: i64 = 60;
/// Default retry delay when the target session is already running another turn.
pub const DEFAULT_BUSY_DEFER_SECS: i64 = 15;
/// Maximum failed submission attempts before pausing the watch.
pub const DEFAULT_MAX_ATTEMPTS: i32 = 5;
/// Default watch role when the caller omits `role`.
pub const DEFAULT_ROLE: &str = "default";

#[derive(Debug, Error)]
pub enum WatchError {
    #[error("invalid resource_key: {0}")]
    InvalidResourceKey(String),
    #[error("invalid role: {0}")]
    InvalidRole(String),
    #[error("invalid head_sha: {0}")]
    InvalidHeadSha(String),
    #[error("invalid signal: {0}")]
    InvalidSignal(String),
    #[error("invalid ttl_seconds: {0}")]
    InvalidTtl(String),
    #[error("watch not found")]
    NotFound,
    #[error("unauthorized: {0}")]
    Unauthorized(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
}

/// GitHub pull-request signal kinds under the `github.*` namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GithubSignalKind {
    PrSync,
    CiFailed,
    CiPassed,
    ReviewSubmitted,
    Comment,
    PrClosed,
}

impl GithubSignalKind {
    pub const ALL: [Self; 6] = [
        Self::PrSync,
        Self::CiFailed,
        Self::CiPassed,
        Self::ReviewSubmitted,
        Self::Comment,
        Self::PrClosed,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PrSync => "github.pr_sync",
            Self::CiFailed => "github.ci_failed",
            Self::CiPassed => "github.ci_passed",
            Self::ReviewSubmitted => "github.review_submitted",
            Self::Comment => "github.comment",
            Self::PrClosed => "github.pr_closed",
        }
    }

    pub const fn default_wake(self) -> bool {
        !matches!(self, Self::PrSync)
    }

    pub const fn default_terminal(self) -> bool {
        matches!(self, Self::PrClosed)
    }

    pub const fn default_debounce_secs(self) -> i64 {
        match self {
            Self::CiFailed | Self::CiPassed => 30,
            Self::ReviewSubmitted | Self::Comment => 5,
            Self::PrSync | Self::PrClosed => 0,
        }
    }
}

/// Engine-internal signal kinds under the `watch.*` namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WatchSystemSignalKind {
    Fallback,
}

impl WatchSystemSignalKind {
    pub const ALL: [Self; 1] = [Self::Fallback];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fallback => "watch.fallback",
        }
    }
}

/// Exhaustive, namespaced signal kind hierarchy shared across `crates/centaur-watch`
/// and `packages/watch-events` (`@centaur/watch-events`).
///
/// New signal sources add a namespaced sub-enum variant here and register the
/// same wire strings in `packages/watch-events/signal-kinds.json` (enforced by
/// cross-language parity tests).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SignalKind {
    Github(GithubSignalKind),
    Watch(WatchSystemSignalKind),
}

impl SignalKind {
    pub const FALLBACK: Self = Self::Watch(WatchSystemSignalKind::Fallback);

    pub const ALL: [Self; 7] = [
        Self::Github(GithubSignalKind::PrSync),
        Self::Github(GithubSignalKind::CiFailed),
        Self::Github(GithubSignalKind::CiPassed),
        Self::Github(GithubSignalKind::ReviewSubmitted),
        Self::Github(GithubSignalKind::Comment),
        Self::Github(GithubSignalKind::PrClosed),
        Self::Watch(WatchSystemSignalKind::Fallback),
    ];

    pub const fn namespace(self) -> &'static str {
        match self {
            Self::Github(_) => "github",
            Self::Watch(_) => "watch",
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Github(kind) => kind.as_str(),
            Self::Watch(kind) => kind.as_str(),
        }
    }

    pub const fn default_wake(self) -> bool {
        match self {
            Self::Github(kind) => kind.default_wake(),
            Self::Watch(WatchSystemSignalKind::Fallback) => true,
        }
    }

    pub const fn default_terminal(self) -> bool {
        match self {
            Self::Github(kind) => kind.default_terminal(),
            Self::Watch(WatchSystemSignalKind::Fallback) => false,
        }
    }

    pub const fn default_debounce_secs(self) -> i64 {
        match self {
            Self::Github(kind) => kind.default_debounce_secs(),
            Self::Watch(WatchSystemSignalKind::Fallback) => 0,
        }
    }

    /// Parses a canonical namespaced `<source>.<event>` signal kind.
    pub fn parse(raw: &str) -> Result<Self, WatchError> {
        let trimmed = raw.trim().to_ascii_lowercase();
        Self::ALL
            .into_iter()
            .find(|kind| kind.as_str() == trimmed)
            .ok_or_else(|| {
                WatchError::InvalidSignal(format!("unsupported signal kind '{trimmed}'"))
            })
    }
}

impl AsRef<str> for SignalKind {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for SignalKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SignalKind {
    type Err = WatchError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for SignalKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for SignalKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchStatus {
    Active,
    Paused,
    Released,
    Expired,
}

impl WatchStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Paused => "paused",
            Self::Released => "released",
            Self::Expired => "expired",
        }
    }
}

impl FromStr for WatchStatus {
    type Err = WatchError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "active" => Ok(Self::Active),
            "paused" => Ok(Self::Paused),
            "released" => Ok(Self::Released),
            "expired" => Ok(Self::Expired),
            other => Err(WatchError::InvalidSignal(format!(
                "unknown watch status '{other}'"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchPhase {
    Prepared,
    Submitted,
    Completed,
    Failed,
    Delivered,
}

impl DispatchPhase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Prepared => "prepared",
            Self::Submitted => "submitted",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Delivered => "delivered",
        }
    }
}

impl FromStr for DispatchPhase {
    type Err = WatchError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "prepared" => Ok(Self::Prepared),
            "submitted" => Ok(Self::Submitted),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "delivered" => Ok(Self::Delivered),
            other => Err(WatchError::InvalidSignal(format!(
                "unknown dispatch phase '{other}'"
            ))),
        }
    }
}

/// Durable session subscription row in `watch.session_watches`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionWatch {
    pub id: String,
    pub principal: String,
    pub resource_key: String,
    pub role: String,
    pub thread_key: String,
    pub requester_id: Option<String>,
    pub status: WatchStatus,
    pub head_sha: Option<String>,
    pub pending_kinds: Vec<SignalKind>,
    pub expire_on_dispatch: bool,
    #[serde(with = "time::serde::rfc3339::option")]
    pub not_before: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339")]
    pub fallback_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
}

/// Durable single-flight dispatch and delivery handoff row in `watch.watch_dispatches`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchDispatch {
    pub id: String,
    pub watch_id: String,
    pub thread_key: String,
    pub principal: String,
    pub requester_id: Option<String>,
    pub resource_key: String,
    pub role: String,
    pub kinds: Vec<SignalKind>,
    pub terminal: bool,
    pub prepared_input: Option<serde_json::Value>,
    pub execution_id: Option<String>,
    pub phase: DispatchPhase,
    pub attempts: i32,
    #[serde(with = "time::serde::rfc3339")]
    pub next_try_at: OffsetDateTime,
    pub lease_token: Option<String>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub lease_until: Option<OffsetDateTime>,
    pub last_error: Option<String>,
    pub provider_message_id: Option<String>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub delivery_lease_until: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub delivered_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
}

/// Input for creating or upserting a watch for `(principal, resource_key, role)`.
#[derive(Debug, Clone)]
pub struct ClaimWatchInput {
    pub principal: String,
    pub resource_key: String,
    pub role: String,
    pub thread_key: String,
    pub requester_id: Option<String>,
    pub head_sha: Option<String>,
    pub ttl_seconds: Option<i64>,
    pub fallback_seconds: Option<i64>,
}

/// Input for updating an existing watch owned by `principal`.
#[derive(Debug, Clone, Default)]
pub struct PatchWatchInput {
    pub head_sha: Option<String>,
    pub ttl_seconds: Option<i64>,
    pub resume: bool,
}

/// Pointer-only inbound signal relayed by a trusted ingress bot (`githubbot`, etc.).
#[derive(Debug, Clone, Deserialize)]
pub struct InboundSignal {
    /// Namespaced signal kind token (e.g. `github.ci_failed`).
    pub kind: SignalKind,
    /// Canonical resource key when known (e.g. `github:pr:org/repo#42`).
    #[serde(default)]
    pub resource_key: Option<String>,
    /// Repository slug (`owner/repo`) used alongside `head_sha` when a webhook
    /// (such as GitHub `status`) does not include PR numbers.
    #[serde(default)]
    pub repo: Option<String>,
    /// Commit SHA associated with the event (silent sync updates this; `status` matches by it).
    #[serde(default)]
    pub head_sha: Option<String>,
    /// Optional override for whether this signal schedules a wake turn;
    /// defaults to `self.kind.default_wake()`.
    #[serde(default)]
    pub wake: Option<bool>,
    /// Optional override for whether this signal marks a terminal resource state;
    /// defaults to `self.kind.default_terminal()`.
    #[serde(default)]
    pub terminal: Option<bool>,
    /// Optional override for coalescing debounce window in seconds (`0..=300`);
    /// defaults to `self.kind.default_debounce_secs()`.
    #[serde(default)]
    pub debounce_seconds: Option<i64>,
}

impl InboundSignal {
    pub fn effective_wake(&self) -> bool {
        self.wake.unwrap_or_else(|| self.kind.default_wake())
    }

    pub fn effective_terminal(&self) -> bool {
        self.terminal
            .unwrap_or_else(|| self.kind.default_terminal())
    }

    pub fn effective_debounce_secs(&self) -> i64 {
        self.debounce_seconds
            .unwrap_or_else(|| self.kind.default_debounce_secs())
            .clamp(0, MAX_DEBOUNCE_SECS)
    }
}

/// Result of applying an inbound signal against active watches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SignalApplyResult {
    pub matched_watches: u64,
}

/// Pluggable authorization seam checked before claiming a watch on a resource.
///
/// The default `AllowAllAuthorizer` keeps `centaur-api-server` free of provider
/// read credentials while allowing live provider read-permission checks to be
/// plugged in later without schema or API changes.
#[async_trait]
pub trait ResourceAuthorizer: Send + Sync {
    async fn authorize_claim(
        &self,
        principal: &str,
        resource_key: &str,
    ) -> Result<(), WatchError>;
}

/// Default no-op authorizer that relies on principal-scoped watch isolation,
/// verified session ownership, closed signal enums, and ingress repo filters.
#[derive(Debug, Default, Clone, Copy)]
pub struct AllowAllAuthorizer;

#[async_trait]
impl ResourceAuthorizer for AllowAllAuthorizer {
    async fn authorize_claim(
        &self,
        _principal: &str,
        _resource_key: &str,
    ) -> Result<(), WatchError> {
        Ok(())
    }
}

/// Validates and canonicalizes a resource key (e.g. `github:pr:org/repo#42`).
pub fn normalize_resource_key(raw: &str) -> Result<String, WatchError> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.len() < 3 || trimmed.len() > 256 {
        return Err(WatchError::InvalidResourceKey(
            "must be between 3 and 256 characters".into(),
        ));
    }
    if trimmed
        .bytes()
        .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err(WatchError::InvalidResourceKey(
            "must not contain whitespace or control characters".into(),
        ));
    }

    let mut parts = trimmed.splitn(3, ':');
    let (Some(provider), Some(kind), Some(identifier)) =
        (parts.next(), parts.next(), parts.next())
    else {
        return Err(WatchError::InvalidResourceKey(
            "expected '<provider>:<kind>:<identifier>'".into(),
        ));
    };

    if !is_slug(provider) || !is_slug(kind) || identifier.is_empty() {
        return Err(WatchError::InvalidResourceKey(
            "provider and kind must be [a-z0-9_-]+ and identifier must be non-empty".into(),
        ));
    }

    if provider == "github" && kind == "pr" {
        let Some((repo, pr_num)) = identifier.rsplit_once('#') else {
            return Err(WatchError::InvalidResourceKey(
                "github:pr key must match 'github:pr:<owner>/<repo>#<number>'".into(),
            ));
        };
        normalize_repo(repo).map_err(|err| WatchError::InvalidResourceKey(err.to_string()))?;
        let parsed: u64 = pr_num.parse().map_err(|_| {
            WatchError::InvalidResourceKey("pull request number must be a positive integer".into())
        })?;
        if parsed == 0 {
            return Err(WatchError::InvalidResourceKey(
                "pull request number must be positive".into(),
            ));
        }
    }

    Ok(trimmed)
}

/// Validates and canonicalizes a watch role (e.g. `pr-shepherd`, `reviewer`).
pub fn normalize_role(raw: &str) -> Result<String, WatchError> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err(WatchError::InvalidRole(
            "must be between 1 and 64 characters".into(),
        ));
    }
    if !is_slug(&trimmed) {
        return Err(WatchError::InvalidRole(
            "must contain only lowercase letters, digits, '-' or '_'".into(),
        ));
    }
    Ok(trimmed)
}

/// Validates and canonicalizes a repository slug (`owner/repo`).
pub fn normalize_repo(raw: &str) -> Result<String, WatchError> {
    let trimmed = raw.trim().to_ascii_lowercase();
    let mut parts = trimmed.split('/');
    let (Some(owner), Some(repo), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(WatchError::InvalidSignal(
            "repo must match '<owner>/<repo>'".into(),
        ));
    };
    if owner.is_empty()
        || repo.is_empty()
        || !is_repo_segment(owner)
        || !is_repo_segment(repo)
    {
        return Err(WatchError::InvalidSignal(
            "repo contains invalid owner or repository characters".into(),
        ));
    }
    Ok(trimmed)
}

/// Validates and canonicalizes a commit SHA (7..=64 hex characters).
pub fn normalize_head_sha(raw: &str) -> Result<String, WatchError> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.len() < 7 || trimmed.len() > 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(WatchError::InvalidHeadSha(
            "must be 7 to 64 hexadecimal characters".into(),
        ));
    }
    Ok(trimmed)
}

/// Validates watch TTL seconds against configured bounds.
pub fn validate_ttl_seconds(ttl_seconds: Option<i64>) -> Result<i64, WatchError> {
    let ttl = ttl_seconds.unwrap_or(DEFAULT_TTL_SECS);
    if !(MIN_TTL_SECS..=MAX_TTL_SECS).contains(&ttl) {
        return Err(WatchError::InvalidTtl(format!(
            "must be between {MIN_TTL_SECS} and {MAX_TTL_SECS} seconds"
        )));
    }
    Ok(ttl)
}

/// Deterministic prompt delivered to the woken session.
///
/// Contains only canonical resource key, role, and typed `<source>.<event>`
/// `SignalKind` tokens — never untrusted webhook payloads, comment text, or logs.
pub fn format_wake_prompt(
    resource_key: &str,
    role: &str,
    kinds: &[SignalKind],
    terminal: bool,
) -> String {
    let kinds_csv = format_kinds_csv(kinds);
    let lifecycle_note = if terminal {
        " The resource reached a terminal state, so this watch has been automatically expired."
    } else {
        " If no further follow-up is needed, release this watch; if you push a new commit, update the watch head_sha."
    };

    format!(
        "[centaur-watch] Signal received for {resource_key} (role: {role}): {kinds_csv}.\n\
         Inspect the current live state of {resource_key} directly with your tools (do not rely on cached state), \
         take the appropriate next step or update the user concisely.{lifecycle_note}"
    )
}

/// Compact summary recorded in `session_messages.metadata` for transcripts and UI.
pub fn format_wake_summary(resource_key: &str, role: &str, kinds: &[SignalKind]) -> String {
    let kinds_csv = format_kinds_csv(kinds);
    format!("Watch wake for {resource_key} ({role}): {kinds_csv}")
}

fn format_kinds_csv(kinds: &[SignalKind]) -> String {
    let ordered: BTreeSet<&str> = kinds.iter().map(|k| k.as_str()).collect();
    if ordered.is_empty() {
        SignalKind::FALLBACK.as_str().to_owned()
    } else {
        ordered.into_iter().collect::<Vec<_>>().join(", ")
    }
}

fn is_slug(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn is_repo_segment(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && value.bytes().all(|b| {
            b.is_ascii_lowercase()
                || b.is_ascii_digit()
                || b == b'-'
                || b == b'_'
                || b == b'.'
        })
}
