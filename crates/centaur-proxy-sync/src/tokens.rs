//! The single sandbox token proxy-sync mints per proxy, and the short-lived
//! variant the tenancy iron-proxy uses for Code Mode.
//!
//! One `Authorization: Bearer` injection, host-only for every api-rs host
//! (including the Console host), replaces the old `centaur-api` principal JWT
//! and the sandbox entitlement JWT. iron-proxy injects it once, so there is no
//! overlapping injection and no reliance on rule order.
//!
//! The token carries the principal's sandbox capability flags, its Slack
//! channel lists, the four sandbox API capabilities, and `console.delegate`
//! when the principal is a Slack DM in the bot's home workspace linked to an
//! active Console admin. api-rs still re-checks the proxy -> principal binding
//! and the delegated-admin rule on every request.
//!
//! A Code Mode tenant has no proxy, so its token carries `binding:
//! "codemode"`, an empty `proxy_id`, and `sandbox_id: "codemode"`. It lives 15
//! minutes from a per-principal ten-minute window start, so the config hash
//! iron-proxy sees stays stable inside the window instead of changing on every
//! refresh.

use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
};

use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::Digest as _;

use centaur_codemode_protocol::token::{SigningKey, TokenError};
use centaur_console_db::{models::Config, oid, slack_channels};

use crate::{
    ApiError,
    models::{AppState, ProxyRecord},
};

pub(crate) const SANDBOX_TOKEN_AUDIENCE: &str = "centaur-sandbox";
pub(crate) const SANDBOX_TOKEN_ISSUER: &str = "centaur-console";
pub(crate) const CENTAUR_ID_TOKEN_SIGNING_KEY_ENV: &str = "CENTAUR_ID_TOKEN_SIGNING_KEY";
pub(crate) const CENTAUR_ID_TOKEN_AUDIENCES_ENV: &str = "CENTAUR_ID_TOKEN_AUDIENCES";
pub(crate) const CENTAUR_ID_TOKEN_ISSUER: &str = "centaur-id-token";
const CENTAUR_ID_TOKEN_HEADER: &str = "X-Centaur-Id-Token";
const CENTAUR_ID_TOKEN_WINDOW: i64 = 600;
const CENTAUR_ID_TOKEN_LIFETIME: i64 = 900;
const RESERVED_CENTAUR_ID_TOKEN_AUDIENCES: [&str; 3] = [
    SANDBOX_TOKEN_AUDIENCE,
    centaur_codemode_protocol::token::AUDIENCE,
    centaur_codemode_protocol::token::BRAIN_AUDIENCE,
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CentaurIdTokenTarget {
    pub(crate) audience: String,
    pub(crate) host: String,
}
/// The `sandbox_id` and `binding` claim a Code Mode tenant token carries in
/// place of a proxy.
pub(crate) const CODEMODE_SANDBOX_ID: &str = "codemode";
pub(crate) const CODEMODE_SYNC_BINDING: &str = "codemode";
/// The Code Mode tenant token's lifetime; api-rs accepts a `codemode` binding
/// for at most this long.
pub(crate) const CODEMODE_TOKEN_LIFETIME: i64 = 900;
/// How long a Code Mode token's signing window lasts: a config hash stays
/// stable for one window so iron-proxy is not rebuilt on every refresh.
pub(crate) const CODEMODE_TOKEN_WINDOW: i64 = 600;
/// Capability names are shared with `centaur-api-server`; the token claim is
/// the wire contract between the two processes.
const SANDBOX_API_CAPABILITIES: [&str; 5] = [
    "slack.proxy",
    "sandbox.permissions",
    "sandbox.skills",
    "sandbox.tasks",
    "sandbox.oauth_apps",
];
const PROXY_TOKEN_WINDOW: i64 = 86_400;
const PROXY_TOKEN_LIFETIME: i64 = 259_200;

#[derive(Serialize)]
struct SandboxTokenClaims {
    iss: &'static str,
    aud: &'static str,
    iat: i64,
    exp: i64,
    sub: String,
    sandbox_id: String,
    proxy_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    binding: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    requester: Option<String>,
    capabilities: Vec<&'static str>,
    slack: SlackChannels,
    console_delegate: bool,
}

#[derive(Serialize)]
struct SlackChannels {
    upload_channels: Vec<String>,
    download_channels: Vec<String>,
    history_channels: Vec<String>,
}

/// The binding-specific identity fields of one sandbox token.
struct SandboxToken<'a> {
    sandbox_id: &'a str,
    proxy_id: String,
    binding: Option<&'static str>,
    requester: Option<String>,
    iat: i64,
    exp: i64,
}

#[derive(Serialize)]
struct CentaurIdTokenClaims<'a> {
    iss: &'static str,
    aud: &'a str,
    sub: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    email: Option<&'a str>,
    principal: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    requester: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    slack_team_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    slack_channel_id: Option<&'a str>,
    iat: i64,
    exp: i64,
}

const MAX_ID_TOKEN_CACHE_ENTRIES: usize = 4096;

/// Signs `X-Centaur-Id-Token` assertions and caches each signed JWT for its
/// rotation window so repeated polls avoid re-signing identical claims.
pub(crate) struct CentaurIdTokenSigner {
    key: SigningKey,
    cache: RwLock<HashMap<[u8; 32], (i64, String)>>,
}

impl CentaurIdTokenSigner {
    fn new(key: SigningKey) -> Self {
        Self {
            key,
            cache: RwLock::new(HashMap::new()),
        }
    }

    fn sign_cached(&self, claims: &CentaurIdTokenClaims<'_>, now: i64) -> Result<String, ApiError> {
        let serialized =
            serde_json::to_vec(&(self.key.algorithm().as_str(), "JWT", self.key.kid(), claims))
                .map_err(|_| {
                    ApiError::internal("Centaur ID token cache key serialization failed")
                })?;
        let cache_key: [u8; 32] = sha2::Sha256::digest(&serialized).into();
        if let Some((_, cached)) = self
            .cache
            .read()
            .unwrap_or_else(|lock| lock.into_inner())
            .get(&cache_key)
        {
            return Ok(cached.clone());
        }
        let token = self
            .key
            .encode_with_typ(Some("JWT"), claims)
            .map_err(|_| ApiError::internal("Centaur ID token encoding failed"))?;
        let window_end = claims.iat + CENTAUR_ID_TOKEN_WINDOW;
        let mut cache = self.cache.write().unwrap_or_else(|lock| lock.into_inner());
        cache.retain(|_, (entry_end, _)| *entry_end > now);
        if let Some((_, existing)) = cache.get(&cache_key) {
            return Ok(existing.clone());
        }
        if cache.len() < MAX_ID_TOKEN_CACHE_ENTRIES {
            cache.insert(cache_key, (window_end, token.clone()));
        }
        Ok(token)
    }
}

pub(crate) fn centaur_id_token_signing_key(
    pem: Option<&str>,
) -> Result<Option<Arc<CentaurIdTokenSigner>>, TokenError> {
    let Some(pem) = pem.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    SigningKey::from_pem(pem.as_bytes()).map(|key| Some(Arc::new(CentaurIdTokenSigner::new(key))))
}

pub(crate) fn parse_centaur_id_token_audiences(
    raw: Option<&str>,
    api_hosts: &[String],
) -> Result<Vec<CentaurIdTokenTarget>, String> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    let mut targets = Vec::new();
    for entry in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let host = validate_centaur_id_token_audience(entry, api_hosts)?;
        if targets
            .iter()
            .any(|existing: &CentaurIdTokenTarget| existing.host == host)
        {
            continue;
        }
        targets.push(CentaurIdTokenTarget {
            audience: format!("https://{host}"),
            host,
        });
    }
    Ok(targets)
}

fn validate_centaur_id_token_audience(
    audience: &str,
    api_hosts: &[String],
) -> Result<String, String> {
    let trimmed = audience.trim();
    if RESERVED_CENTAUR_ID_TOKEN_AUDIENCES
        .iter()
        .any(|reserved| trimmed.eq_ignore_ascii_case(reserved))
    {
        return Err(format!("uses reserved internal audience {trimmed:?}"));
    }
    let parsed = url::Url::parse(trimmed)
        .map_err(|_| format!("must be a bare https://<hostname> origin, got {trimmed:?}"))?;
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || (parsed.path() != "" && parsed.path() != "/")
        || trimmed.ends_with('/')
    {
        return Err(format!(
            "must be a bare https://<hostname> origin (no path, port, query, or userinfo), got {trimmed:?}"
        ));
    }
    let Some(url::Host::Domain(domain)) = parsed.host() else {
        return Err(format!(
            "must be a DNS hostname (not an IP), got {trimmed:?}"
        ));
    };
    let host = domain.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() || host.contains('*') {
        return Err(format!("invalid hostname in audience {trimmed:?}"));
    }
    if api_hosts.iter().any(|api_host| {
        api_host
            .trim()
            .trim_end_matches('.')
            .eq_ignore_ascii_case(&host)
    }) {
        return Err(format!(
            "audience host {host:?} matches a reserved Centaur API host"
        ));
    }
    Ok(host)
}

/// The rotation windows a synced config hash depends on.
#[derive(Clone, Copy, PartialEq)]
pub(crate) struct TokenWindows {
    pub(crate) sandbox: Option<i64>,
    pub(crate) centaur_id_token: Option<i64>,
}

fn has_centaur_id_token_identity(
    actor_email: Option<&str>,
    requester_principal_id: Option<i64>,
    autonomous_channel_turn: bool,
    slack_channel: Option<(&str, &str)>,
) -> bool {
    actor_email.is_some()
        || (autonomous_channel_turn && requester_principal_id.is_none() && slack_channel.is_some())
}

pub(crate) fn token_windows(state: &AppState, proxy: &ProxyRecord, now: i64) -> TokenWindows {
    let sandbox = proxy
        .principal_id
        .filter(|_| state.jwt_secret.is_some() && !state.api_hosts.is_empty())
        .map(|principal_id| window_start(&oid("prn", principal_id), now, PROXY_TOKEN_WINDOW));
    let centaur_id_token = proxy
        .principal_id
        .filter(|_| {
            state.centaur_id_token_key.is_some()
                && !state.centaur_id_token_targets.is_empty()
                && has_centaur_id_token_identity(
                    proxy.actor_email.as_deref(),
                    proxy.requester_principal_id,
                    proxy.autonomous_channel_turn,
                    proxy.centaur_id_token_slack_channel(),
                )
        })
        .map(|principal_id| window_start(&oid("prn", principal_id), now, CENTAUR_ID_TOKEN_WINDOW));
    TokenWindows {
        sandbox,
        centaur_id_token,
    }
}

/// Signs and appends an ES384 (or legacy Ed25519) Centaur ID token for each configured
/// `CENTAUR_ID_TOKEN_AUDIENCES` target when the signing key and either a
/// verified actor email or an autonomous workflow run on an active Slack
/// channel principal are available. Always prepends a wildcard clearing entry
/// for `X-Centaur-Id-Token` so no sandbox-supplied header can survive.
pub(crate) fn append_centaur_id_tokens(
    state: &AppState,
    proxy: &ProxyRecord,
    config: &mut Config,
    now: i64,
) -> Result<(), ApiError> {
    append_centaur_id_tokens_with_key(
        state.centaur_id_token_key.as_deref(),
        &state.centaur_id_token_targets,
        proxy.principal_id,
        proxy.requester_principal_id,
        proxy.actor_email.as_deref(),
        proxy.autonomous_channel_turn,
        proxy.centaur_id_token_slack_channel(),
        config,
        now,
    )
}

pub(crate) fn is_reserved_id_token_header(name: &str) -> bool {
    name.trim().eq_ignore_ascii_case(CENTAUR_ID_TOKEN_HEADER)
}

fn targets_centaur_id_token_header(entry: &Value) -> bool {
    let inject_matches = entry
        .get("inject")
        .and_then(|v| v.get("header"))
        .and_then(Value::as_str)
        .is_some_and(is_reserved_id_token_header);
    let replace_matches = entry
        .get("replace")
        .and_then(|v| v.get("match_headers"))
        .and_then(Value::as_array)
        .is_some_and(|headers| {
            headers
                .iter()
                .any(|h| h.as_str().is_some_and(is_reserved_id_token_header))
        });
    inject_matches || replace_matches
}

fn strip_reserved_header_transforms(transforms: &mut Vec<Value>) {
    transforms.retain_mut(|transform| {
        let name = transform.get("name").and_then(Value::as_str);
        match name {
            Some("hmac_sign") => !transform
                .pointer("/config/headers")
                .and_then(Value::as_array)
                .is_some_and(|headers| {
                    headers.iter().any(|h| {
                        h.get("name")
                            .and_then(Value::as_str)
                            .is_some_and(is_reserved_id_token_header)
                    })
                }),
            Some("oauth_token") => {
                if let Some(tokens) = transform
                    .pointer_mut("/config/tokens")
                    .and_then(Value::as_array_mut)
                {
                    tokens.retain(|tok| {
                        !tok.get("header")
                            .and_then(Value::as_str)
                            .is_some_and(is_reserved_id_token_header)
                    });
                    !tokens.is_empty()
                } else {
                    true
                }
            }
            _ => true,
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn append_centaur_id_tokens_with_key(
    key: Option<&CentaurIdTokenSigner>,
    targets: &[CentaurIdTokenTarget],
    principal_id: Option<i64>,
    requester_principal_id: Option<i64>,
    actor_email: Option<&str>,
    autonomous_channel_turn: bool,
    slack_channel: Option<(&str, &str)>,
    config: &mut Config,
    now: i64,
) -> Result<(), ApiError> {
    // Drop any granted static secret or transform that attempts to write the
    // reserved X-Centaur-Id-Token header, then clear any sandbox-supplied
    // header across all hosts before injecting freshly signed tokens.
    config
        .secrets
        .retain(|entry| !targets_centaur_id_token_header(entry));
    strip_reserved_header_transforms(&mut config.transforms);
    config.secrets.push(json!({
        "source": { "type": "control_plane", "value": "clear" },
        "inject": { "header": CENTAUR_ID_TOKEN_HEADER, "formatter": "{{ \"\" }}" },
        "rules": [{ "host": "*" }],
    }));

    if targets.is_empty()
        || !has_centaur_id_token_identity(
            actor_email,
            requester_principal_id,
            autonomous_channel_turn,
            slack_channel,
        )
    {
        return Ok(());
    }
    let (Some(key), Some(principal_id)) = (key, principal_id) else {
        return Ok(());
    };
    let principal = oid("prn", principal_id);
    let requester = requester_principal_id.map(|id| oid("prn", id));
    let sub = actor_email.unwrap_or(&principal);
    let (slack_team_id, slack_channel_id) = match slack_channel {
        Some((team_id, channel_id)) => (Some(team_id), Some(channel_id)),
        None => (None, None),
    };
    let iat = window_start(&principal, now, CENTAUR_ID_TOKEN_WINDOW);
    let exp = iat + CENTAUR_ID_TOKEN_LIFETIME;
    for target in targets {
        let claims = CentaurIdTokenClaims {
            iss: CENTAUR_ID_TOKEN_ISSUER,
            aud: &target.audience,
            sub,
            email: actor_email,
            principal: principal.clone(),
            requester: requester.clone(),
            slack_team_id,
            slack_channel_id,
            iat,
            exp,
        };
        let value = key.sign_cached(&claims, now)?;
        config.secrets.push(json!({
            "source": { "type": "control_plane", "value": value },
            "inject": { "header": CENTAUR_ID_TOKEN_HEADER, "formatter": "{{ .Value }}" },
            "rules": [{ "host": target.host, "require_tls": true }],
        }));
    }
    Ok(())
}

pub(crate) async fn append_sandbox_token(
    state: &AppState,
    proxy: &ProxyRecord,
    config: &mut Config,
    now: i64,
) -> Result<(), ApiError> {
    let Some(principal_id) = proxy.principal_id else {
        return Ok(());
    };
    let iat = window_start(&oid("prn", principal_id), now, PROXY_TOKEN_WINDOW);
    let token = SandboxToken {
        sandbox_id: &proxy.name,
        proxy_id: oid("prx", proxy.id),
        binding: None,
        requester: None,
        iat,
        exp: iat + PROXY_TOKEN_LIFETIME,
    };
    if let Some(secret) = sandbox_secret(state, proxy, token).await? {
        config.secrets.push(secret);
    }
    Ok(())
}

/// The tenancy iron-proxy's api-rs credential: the same principal
/// configuration with a `codemode` binding, minted on a ten-minute window so
/// repeated refreshes hash identically.
pub(crate) async fn append_codemode_sandbox_token(
    state: &AppState,
    proxy: &ProxyRecord,
    config: &mut Config,
    now: i64,
) -> Result<(), ApiError> {
    let Some(principal_id) = proxy.principal_id else {
        return Ok(());
    };
    let iat = window_start(&oid("prn", principal_id), now, CODEMODE_TOKEN_WINDOW);
    let token = SandboxToken {
        sandbox_id: CODEMODE_SANDBOX_ID,
        proxy_id: String::new(),
        binding: Some(CODEMODE_SYNC_BINDING),
        requester: proxy.requester_principal_id.map(|id| oid("prn", id)),
        iat,
        exp: iat + CODEMODE_TOKEN_LIFETIME,
    };
    if let Some(secret) = sandbox_secret(state, proxy, token).await? {
        config.secrets.push(secret);
    }
    Ok(())
}

/// Builds the injected token secret, or `None` when this deployment does not
/// mint sandbox tokens.
async fn sandbox_secret(
    state: &AppState,
    proxy: &ProxyRecord,
    token: SandboxToken<'_>,
) -> Result<Option<Value>, ApiError> {
    let (Some(secret), Some(principal_id)) = (&state.jwt_secret, proxy.principal_id) else {
        return Ok(None);
    };
    if state.api_hosts.is_empty() {
        return Ok(None);
    }
    let channels = slack_channels(&state.pool, principal_id, proxy.fallback_principal_id).await?;
    let principal_oid = oid("prn", principal_id);

    let mut capabilities = Vec::new();
    if proxy
        .principal_field("sandbox_sessions_read_enabled")
        .as_bool()
        .unwrap_or(false)
    {
        capabilities.push("sessions.read");
    }
    if proxy
        .principal_field("sandbox_workflows_read_enabled")
        .as_bool()
        .unwrap_or(false)
    {
        capabilities.push("workflows.read");
    }
    if proxy
        .principal_field("sandbox_workflows_write_enabled")
        .as_bool()
        .unwrap_or(false)
    {
        capabilities.push("workflows.write");
    }
    capabilities.extend(SANDBOX_API_CAPABILITIES);
    if grants_sandbox_subagents(proxy.is_mcp_codemode(), token.binding) {
        capabilities.push("sandbox.subagents");
    }
    if proxy.console_delegate() {
        capabilities.push("console.delegate");
    }

    let claims = SandboxTokenClaims {
        iss: SANDBOX_TOKEN_ISSUER,
        aud: SANDBOX_TOKEN_AUDIENCE,
        iat: token.iat,
        exp: token.exp,
        sub: principal_oid,
        sandbox_id: token.sandbox_id.to_owned(),
        proxy_id: token.proxy_id,
        binding: token.binding,
        requester: token.requester,
        capabilities,
        slack: SlackChannels {
            upload_channels: channels.upload,
            download_channels: channels.download,
            history_channels: channels.history,
        },
        console_delegate: proxy.console_delegate(),
    };
    let value = jwt(&claims, secret)?;
    Ok(Some(json!({
        "source": { "type": "control_plane", "value": value },
        "inject": { "header": "Authorization", "formatter": "Bearer {{ .Value }}" },
        "rules": host_rules(&state.api_hosts),
    })))
}

fn grants_sandbox_subagents(is_mcp_codemode: bool, binding: Option<&'static str>) -> bool {
    binding.is_none() && is_mcp_codemode
}

/// Host-only rules: the sandbox token is the default credential for every
/// api-rs path on every api-rs host, including the Console host.
fn host_rules(hosts: &[String]) -> Vec<Value> {
    hosts.iter().map(|host| json!({ "host": host })).collect()
}

fn jwt<T: Serialize>(claims: &T, secret: &str) -> Result<String, ApiError> {
    let mut header = Header::new(Algorithm::HS256);
    header.typ = Some("JWT".to_owned());
    EncodingKey::from_secret(secret.as_bytes())
        .and_then(|key| encode(&header, claims, &key))
        .map_err(|_| ApiError::internal("JWT encoding failed"))
}

fn window_start(subject: &str, timestamp: i64, window: i64) -> i64 {
    let offset = (crc32fast::hash(subject.as_bytes()) as i64) % window;
    timestamp - (timestamp - offset).rem_euclid(window)
}

#[cfg(test)]
mod tests {
    use centaur_codemode_protocol::token::testing;
    use centaur_console_db::models::Config;
    use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode};
    use serde::Deserialize;
    use serde_json::json;

    use super::{
        CENTAUR_ID_TOKEN_ISSUER, CODEMODE_SYNC_BINDING, CODEMODE_TOKEN_LIFETIME,
        CODEMODE_TOKEN_WINDOW, SANDBOX_API_CAPABILITIES, append_centaur_id_tokens_with_key,
        centaur_id_token_signing_key, grants_sandbox_subagents, host_rules,
        parse_centaur_id_token_audiences, window_start,
    };

    #[test]
    fn windowed_tokens_are_stable_within_a_window() {
        let start = window_start("prn_example", 1_700_000_001, 86_400);
        assert_eq!(start, window_start("prn_example", start + 86_399, 86_400));
    }

    #[test]
    fn codemode_tokens_rotate_on_their_own_window() {
        // The token outlives its window so a config served late in the window
        // still carries a usable credential.
        const _: () = assert!(CODEMODE_TOKEN_LIFETIME > CODEMODE_TOKEN_WINDOW);

        let start = window_start("prn_example", 1_700_000_123, CODEMODE_TOKEN_WINDOW);
        assert_eq!(
            start,
            window_start(
                "prn_example",
                start + CODEMODE_TOKEN_WINDOW - 1,
                CODEMODE_TOKEN_WINDOW
            )
        );
        assert_ne!(
            start,
            window_start(
                "prn_example",
                start + CODEMODE_TOKEN_WINDOW,
                CODEMODE_TOKEN_WINDOW
            )
        );
    }

    #[test]
    fn the_single_token_rule_is_host_only() {
        assert_eq!(
            host_rules(&["api.internal".to_owned(), "console.internal".to_owned()]),
            vec![
                json!({ "host": "api.internal" }),
                json!({ "host": "console.internal" })
            ]
        );
        // No path or method filter: one injection covers every api-rs route.
        assert_eq!(
            host_rules(&["api.internal".to_owned()])[0].get("paths"),
            None
        );
    }

    #[test]
    fn the_token_carries_every_sandbox_api_capability() {
        for capability in [
            "slack.proxy",
            "sandbox.permissions",
            "sandbox.skills",
            "sandbox.tasks",
            "sandbox.oauth_apps",
        ] {
            assert!(
                SANDBOX_API_CAPABILITIES.contains(&capability),
                "{capability}"
            );
        }
        assert!(!SANDBOX_API_CAPABILITIES.contains(&"sandbox.subagents"));
    }

    #[test]
    fn sandbox_subagents_capability_is_only_granted_to_mcp_codemode_proxies() {
        assert!(!grants_sandbox_subagents(false, None));
        assert!(grants_sandbox_subagents(true, None));
        assert!(!grants_sandbox_subagents(true, Some(CODEMODE_SYNC_BINDING)));
    }

    #[derive(Debug, Deserialize)]
    struct DecodedActorClaims {
        iss: String,
        aud: String,
        sub: String,
        email: Option<String>,
        principal: String,
        requester: Option<String>,
        slack_team_id: Option<String>,
        slack_channel_id: Option<String>,
        iat: i64,
        exp: i64,
    }

    #[test]
    fn centaur_id_token_signs_and_injects_verified_claims() {
        let (private_pem, public_pem) = testing::pair();
        let key = centaur_id_token_signing_key(Some(&private_pem))
            .unwrap()
            .expect("key");
        let targets = parse_centaur_id_token_audiences(
            Some("https://service.example.com"),
            &["api.internal".to_owned()],
        )
        .unwrap();
        let mut config = Config::default();

        let now = 2_000_000_000;
        append_centaur_id_tokens_with_key(
            Some(&key),
            &targets,
            Some(11),
            Some(22),
            Some("alice@example.com"),
            false,
            Some(("T0123456789", "C0123456789")),
            &mut config,
            now,
        )
        .unwrap();

        assert_eq!(config.secrets.len(), 2);
        assert_eq!(config.secrets[0]["inject"]["header"], "X-Centaur-Id-Token");
        assert_eq!(config.secrets[0]["inject"]["formatter"], "{{ \"\" }}");
        assert_eq!(config.secrets[0]["rules"], json!([{ "host": "*" }]));

        let secret = &config.secrets[1];
        assert_eq!(secret["inject"]["header"], "X-Centaur-Id-Token");
        assert_eq!(secret["inject"]["formatter"], "{{ .Value }}");
        assert_eq!(
            secret["rules"],
            json!([{ "host": "service.example.com", "require_tls": true }])
        );

        let token = secret["source"]["value"].as_str().expect("jwt string");
        let decoding_key = DecodingKey::from_ec_pem(public_pem.as_bytes()).unwrap();
        let mut validation = Validation::new(Algorithm::ES384);
        validation.set_issuer(&[CENTAUR_ID_TOKEN_ISSUER]);
        validation.set_audience(&["https://service.example.com"]);
        validation.validate_exp = false;
        let decoded = decode::<DecodedActorClaims>(token, &decoding_key, &validation).unwrap();
        assert_eq!(decoded.claims.iss, CENTAUR_ID_TOKEN_ISSUER);
        assert_eq!(decoded.claims.aud, "https://service.example.com");
        assert_eq!(decoded.claims.sub, "alice@example.com");
        assert_eq!(decoded.claims.email.as_deref(), Some("alice@example.com"));
        assert!(decoded.claims.principal.starts_with("prn_"));
        assert!(
            decoded
                .claims
                .requester
                .as_deref()
                .unwrap()
                .starts_with("prn_")
        );
        assert_eq!(decoded.claims.slack_team_id.as_deref(), Some("T0123456789"));
        assert_eq!(
            decoded.claims.slack_channel_id.as_deref(),
            Some("C0123456789")
        );
        assert_eq!(decoded.claims.exp - decoded.claims.iat, 900);

        // Autonomous workflow channel run (no email, no requester) mints a channel-scoped token.
        let mut channel_only = Config::default();
        append_centaur_id_tokens_with_key(
            Some(&key),
            &targets,
            Some(11),
            None,
            None,
            true,
            Some(("T0123456789", "C0123456789")),
            &mut channel_only,
            now,
        )
        .unwrap();
        assert_eq!(channel_only.secrets.len(), 2);
        let ch_token = channel_only.secrets[1]["source"]["value"]
            .as_str()
            .expect("channel jwt");
        let ch_decoded =
            decode::<DecodedActorClaims>(ch_token, &decoding_key, &validation).unwrap();
        assert_eq!(ch_decoded.claims.sub, ch_decoded.claims.principal);
        assert!(ch_decoded.claims.email.is_none());
        assert!(ch_decoded.claims.requester.is_none());
        assert_eq!(
            ch_decoded.claims.slack_team_id.as_deref(),
            Some("T0123456789")
        );
        assert_eq!(
            ch_decoded.claims.slack_channel_id.as_deref(),
            Some("C0123456789")
        );

        // Interactive Slack channel turn with missing requester (e.g. failed users.info)
        // must NOT fall back to channel-only identity.
        let mut interactive_missing_requester = Config::default();
        append_centaur_id_tokens_with_key(
            Some(&key),
            &targets,
            Some(11),
            None,
            None,
            false,
            Some(("T0123456789", "C0123456789")),
            &mut interactive_missing_requester,
            now,
        )
        .unwrap();
        assert_eq!(interactive_missing_requester.secrets.len(), 1);

        // Unverified requester in a channel must not fall back to channel-only identity.
        let mut unverified_requester = Config::default();
        append_centaur_id_tokens_with_key(
            Some(&key),
            &targets,
            Some(11),
            Some(22),
            None,
            true,
            Some(("T0123456789", "C0123456789")),
            &mut unverified_requester,
            now,
        )
        .unwrap();
        assert_eq!(unverified_requester.secrets.len(), 1);

        // Legacy Ed25519 signing keys remain accepted for backwards-compatible rollout.
        let (ed_private_pem, ed_public_pem) = testing::ed25519_pair();
        let ed_key = centaur_id_token_signing_key(Some(&ed_private_pem))
            .unwrap()
            .expect("ed25519 key");
        let mut ed_config = Config::default();
        append_centaur_id_tokens_with_key(
            Some(&ed_key),
            &targets,
            Some(11),
            None,
            Some("alice@example.com"),
            false,
            None,
            &mut ed_config,
            now,
        )
        .unwrap();
        let ed_token = ed_config.secrets[1]["source"]["value"]
            .as_str()
            .expect("ed25519 jwt");
        let ed_decoding = DecodingKey::from_ed_pem(ed_public_pem.as_bytes()).unwrap();
        let mut ed_validation = Validation::new(Algorithm::EdDSA);
        ed_validation.set_issuer(&[CENTAUR_ID_TOKEN_ISSUER]);
        ed_validation.set_audience(&["https://service.example.com"]);
        ed_validation.validate_exp = false;
        let ed_decoded =
            decode::<DecodedActorClaims>(ed_token, &ed_decoding, &ed_validation).unwrap();
        assert_eq!(ed_decoded.claims.sub, "alice@example.com");

        // Same-window ES384 calls return the exact same JWT so config_hash stays
        // stable despite randomized ECDSA nonces, and rotate on the next window.
        let mut second = Config::default();
        append_centaur_id_tokens_with_key(
            Some(&key),
            &targets,
            Some(11),
            Some(22),
            Some("alice@example.com"),
            false,
            Some(("T0123456789", "C0123456789")),
            &mut second,
            now + 1,
        )
        .unwrap();
        assert_eq!(second.secrets[1]["source"]["value"], token);

        let mut next_window = Config::default();
        append_centaur_id_tokens_with_key(
            Some(&key),
            &targets,
            Some(11),
            Some(22),
            Some("alice@example.com"),
            false,
            Some(("T0123456789", "C0123456789")),
            &mut next_window,
            now + 600,
        )
        .unwrap();
        assert_ne!(next_window.secrets[1]["source"]["value"], token);

        // Two separate signers (simulating two proxy-sync replicas) over the same
        // P-384 key produce distinct ES384 signatures yet identical config_hash.
        let replica_b = centaur_id_token_signing_key(Some(&private_pem))
            .unwrap()
            .expect("replica b key");
        let mut config_b = Config::default();
        append_centaur_id_tokens_with_key(
            Some(&replica_b),
            &targets,
            Some(11),
            Some(22),
            Some("alice@example.com"),
            false,
            Some(("T0123456789", "C0123456789")),
            &mut config_b,
            now,
        )
        .unwrap();
        let token_b = config_b.secrets[1]["source"]["value"]
            .as_str()
            .expect("replica b jwt");
        assert_ne!(token_b, token);
        let dummy_proxy = crate::models::ProxyRecord {
            id: 1,
            name: "p".to_owned(),
            labels: json!({}),
            principal_id: Some(11),
            fallback_principal_id: None,
            requester_principal_id: Some(22),
            principal_assigned_at: None,
            principal_cache_version: Some(0),
            principal: None,
            console_user_email: None,
            actor_email: Some("alice@example.com".to_owned()),
            console_user_id: None,
            console_user_admin: false,
            console_user_status: None,
            slack_bot_home_team: false,
            slack_channel_active: false,
            autonomous_channel_turn: false,
            slack_history_channel_ids: json!([]),
            has_owner_only_grant: false,
            requester_principal_assigned_at: None,
            suppress_console_delegate: false,
        };
        let hash_a =
            crate::config::config_hash(&dummy_proxy, &json!({ "secrets": config.secrets }))
                .unwrap();
        let hash_b =
            crate::config::config_hash(&dummy_proxy, &json!({ "secrets": config_b.secrets }))
                .unwrap();
        assert_eq!(hash_a, hash_b);

        // ML-DSA-65 signing keys are also supported and keep config_hash stable across replicas.
        let (pq_priv, _pq_pub) = testing::mldsa65_pair();
        let pq_a = centaur_id_token_signing_key(Some(&pq_priv))
            .unwrap()
            .expect("pq a");
        let pq_b = centaur_id_token_signing_key(Some(&pq_priv))
            .unwrap()
            .expect("pq b");
        let mut pq_cfg_a = Config::default();
        let mut pq_cfg_b = Config::default();
        for (signer, cfg) in [(&pq_a, &mut pq_cfg_a), (&pq_b, &mut pq_cfg_b)] {
            append_centaur_id_tokens_with_key(
                Some(signer),
                &targets,
                Some(11),
                Some(22),
                Some("alice@example.com"),
                false,
                Some(("T0123456789", "C0123456789")),
                cfg,
                now,
            )
            .unwrap();
        }
        let pq_hash_a =
            crate::config::config_hash(&dummy_proxy, &json!({ "secrets": pq_cfg_a.secrets }))
                .unwrap();
        let pq_hash_b =
            crate::config::config_hash(&dummy_proxy, &json!({ "secrets": pq_cfg_b.secrets }))
                .unwrap();
        assert_eq!(pq_hash_a, pq_hash_b);

        // Rotating to a different key of the same algorithm changes config_hash immediately.
        let (other_p384_priv, _) = testing::pair();
        let other_p384 = centaur_id_token_signing_key(Some(&other_p384_priv))
            .unwrap()
            .expect("other p384");
        let mut rotated_cfg = Config::default();
        append_centaur_id_tokens_with_key(
            Some(&other_p384),
            &targets,
            Some(11),
            Some(22),
            Some("alice@example.com"),
            false,
            Some(("T0123456789", "C0123456789")),
            &mut rotated_cfg,
            now,
        )
        .unwrap();
        let rotated_hash =
            crate::config::config_hash(&dummy_proxy, &json!({ "secrets": rotated_cfg.secrets }))
                .unwrap();
        assert_ne!(hash_a, rotated_hash);
    }

    #[test]
    fn centaur_id_token_fails_closed_and_rejects_invalid_audiences() {
        let (private_pem, _) = testing::pair();
        let key = centaur_id_token_signing_key(Some(&private_pem))
            .unwrap()
            .expect("key");
        let api_hosts = vec!["api.internal".to_owned()];
        let targets =
            parse_centaur_id_token_audiences(Some("https://service.example.com"), &api_hosts)
                .unwrap();

        let mut no_email = Config {
            secrets: vec![
                json!({
                    "source": { "type": "control_plane", "value": "spoofed" },
                    "inject": { "header": "x-centaur-id-token" },
                    "rules": [{ "host": "service.example.com" }],
                }),
                json!({
                    "source": { "type": "control_plane", "value": "unrelated" },
                    "inject": { "header": "X-Other-Header" },
                    "rules": [{ "host": "service.example.com" }],
                }),
            ],
            ..Config::default()
        };
        append_centaur_id_tokens_with_key(
            Some(&key),
            &targets,
            Some(11),
            None,
            None,
            false,
            None,
            &mut no_email,
            2_000_000_000,
        )
        .unwrap();
        assert_eq!(no_email.secrets.len(), 2);
        assert_eq!(no_email.secrets[0]["inject"]["header"], "X-Other-Header");
        assert_eq!(
            no_email.secrets[1]["inject"]["header"],
            "X-Centaur-Id-Token"
        );
        assert_eq!(no_email.secrets[1]["inject"]["formatter"], "{{ \"\" }}");

        let mut no_key = Config::default();
        append_centaur_id_tokens_with_key(
            None,
            &targets,
            Some(11),
            None,
            Some("alice@example.com"),
            false,
            None,
            &mut no_key,
            2_000_000_000,
        )
        .unwrap();
        assert_eq!(no_key.secrets.len(), 1);
        assert_eq!(no_key.secrets[0]["inject"]["header"], "X-Centaur-Id-Token");

        for bad in [
            "centaur-codemode",
            "centaur-sandbox",
            "centaur-brain",
            "https://api.internal",
            "https://127.0.0.1",
            "https://[::1]",
            "http://service.example.com",
            "https://service.example.com/path",
            "https://service.example.com:8443",
            "https://user@service.example.com",
            "https://*.example.com",
        ] {
            assert!(
                parse_centaur_id_token_audiences(Some(bad), &api_hosts).is_err(),
                "expected {bad} to be rejected"
            );
        }
    }
}
