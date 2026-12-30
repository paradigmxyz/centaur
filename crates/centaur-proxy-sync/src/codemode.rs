//! The tenancy iron-proxy's principal configuration endpoint.
//!
//! The proxy authenticates with the shared control-plane token and forwards the
//! turn token it verified as `X-Iron-Tenant-Token`. That token names the
//! principal and requester, so this route never trusts a caller-supplied id.
//! The response is the iron-proxy configuration for that tenant plus a windowed
//! api-rs token bound to `codemode`.

use axum::{Json, extract::State, http::HeaderMap};
use centaur_codemode_protocol::token::{TurnClaims, TurnTokenVerifier};
use centaur_console_db::decode_oid;
use chrono::Utc;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;

use crate::{
    ApiError, SyncRequest,
    config::{build_codemode_config, config_hash},
    database::load_principal_record,
    models::AppState,
};

pub(crate) async fn tenant_config(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<SyncRequest>,
) -> Result<Json<Value>, ApiError> {
    authenticate_proxy(&state, &headers)?;
    let claims = verify_tenant_token(&state, &headers)?;
    let Some(principal_id) = decode_oid("prn", claims.principal()) else {
        return Err(ApiError::not_found("unknown principal"));
    };
    let opts = resolve_tenant_options(&claims)?;
    let Some(record) = load_principal_record(
        &state.pool,
        principal_id,
        opts.fallback_principal_id,
        opts.requester_principal_id,
        opts.suppress_console_delegate,
        opts.autonomous_channel_turn,
    )
    .await?
    else {
        return Err(ApiError::not_found("unknown principal"));
    };
    let config = build_codemode_config(
        &state,
        &record,
        Utc::now().timestamp(),
        opts.include_codemode_sandbox_token,
        claims.mcp,
    )
    .await?;
    let config_value = json!({
        "secrets": config.secrets,
        "transforms": config.transforms,
        "postgres": config.postgres,
    });
    let config_hash = config_hash(&record, &config_value)?;
    if request
        .config_hash
        .as_deref()
        .filter(|value| !value.is_empty())
        == Some(config_hash.as_str())
    {
        return Ok(Json(json!({ "config_hash": config_hash })));
    }
    Ok(Json(json!({
        "config_hash": config_hash,
        "secrets": config_value["secrets"],
        "transforms": config_value["transforms"],
    })))
}

#[derive(Debug, PartialEq, Eq)]
struct TenantOptions {
    fallback_principal_id: Option<i64>,
    requester_principal_id: Option<i64>,
    suppress_console_delegate: bool,
    autonomous_channel_turn: bool,
    include_codemode_sandbox_token: bool,
}

fn resolve_tenant_options(claims: &TurnClaims) -> Result<TenantOptions, ApiError> {
    if claims.egress_only {
        // Egress-only hand tokens never layer requester/fallback principals,
        // never receive `console.delegate`, and never receive internal `api-rs`
        // / Console bearer tokens.
        return Ok(TenantOptions {
            fallback_principal_id: None,
            requester_principal_id: None,
            suppress_console_delegate: true,
            autonomous_channel_turn: false,
            include_codemode_sandbox_token: false,
        });
    }
    let fallback_principal_id = match claims.fallback_principal.as_deref() {
        Some(fallback) => Some(
            decode_oid("prn", fallback)
                .ok_or_else(|| ApiError::not_found("unknown fallback principal"))?,
        ),
        None => None,
    };
    let requester_principal_id = match claims.requester.as_deref() {
        Some(requester) => Some(
            decode_oid("prn", requester)
                .ok_or_else(|| ApiError::not_found("unknown requester principal"))?,
        ),
        None => None,
    };
    // Only default-bot 1:1 Slack DM turns may receive `console.delegate`;
    // MCP tool-host, scheduled-task, channel, and named-bot turns never do.
    let suppress_console_delegate = !is_default_bot_slack_dm_thread(&claims.thread_key);
    let autonomous_channel_turn = claims.thread_key.starts_with("wf:");
    Ok(TenantOptions {
        fallback_principal_id,
        requester_principal_id,
        suppress_console_delegate,
        autonomous_channel_turn,
        include_codemode_sandbox_token: true,
    })
}

/// Whether `thread_key` identifies a default-bot 1:1 Slack DM conversation
/// (`slack:[<team>:]D<id>[:<ts>]` or legacy `chat:[<team>:]D<id>[:<ts>]`).
fn is_default_bot_slack_dm_thread(thread_key: &str) -> bool {
    if thread_key.starts_with("slack:bot:") {
        return false;
    }
    let Some(rest) = thread_key
        .strip_prefix("slack:")
        .or_else(|| thread_key.strip_prefix("chat:"))
    else {
        return false;
    };
    rest.split(':').any(|segment| {
        let mut chars = segment.chars();
        chars.next() == Some('D') && segment.len() >= 2 && chars.all(|c| c.is_ascii_alphanumeric())
    })
}

/// The route exists only when the control-plane token is configured, and then
/// accepts exactly that bearer token.
fn authenticate_proxy(state: &AppState, headers: &HeaderMap) -> Result<(), ApiError> {
    let Some(expected) = state
        .codemode_sync_token
        .as_deref()
        .filter(|token| !token.trim().is_empty())
    else {
        // Off by default: without a configured control-plane token this route
        // has no credential it would accept.
        return Err(ApiError::not_found("route is not configured"));
    };
    let Some(presented) = crate::bearer_token(headers) else {
        return Err(ApiError::codemode_unauthorized());
    };
    if !bool::from(presented.as_bytes().ct_eq(expected.as_bytes())) {
        return Err(ApiError::codemode_unauthorized());
    }
    Ok(())
}

/// The tenant token only selects whose config comes back; the proxy credential
/// above proves the caller. A missing, tampered, or expired token is a refused
/// tenant.
fn verify_tenant_token(state: &AppState, headers: &HeaderMap) -> Result<TurnClaims, ApiError> {
    let Some(verifier) = state.codemode_token_verifier.as_ref() else {
        return Err(ApiError::codemode_forbidden(
            "turn token verification is not configured",
        ));
    };
    let Some(token) = headers
        .get("x-iron-tenant-token")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|token| !token.is_empty())
    else {
        return Err(ApiError::codemode_forbidden(
            "invalid or missing tenant token",
        ));
    };
    verifier
        .verify(token)
        .map_err(|_| ApiError::codemode_forbidden("invalid or missing tenant token"))
}

/// The turn token's public key, when configured. A deployment that enables the
/// route without a key refuses every tenant token rather than panicking.
pub(crate) fn token_verifier(pem: Option<&str>) -> Result<Option<TurnTokenVerifier>, String> {
    let Some(pem) = pem.filter(|pem| !pem.trim().is_empty()) else {
        return Ok(None);
    };
    TurnTokenVerifier::from_pem(pem.as_bytes())
        .map(Some)
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use centaur_codemode_protocol::token::{ToolPolicy, TurnGrant, TurnTokenSigner, testing};

    use super::*;

    #[test]
    fn egress_only_tokens_suppress_console_delegate_and_api_rs_sandbox_token() {
        let (private, _public) = testing::pair();
        let signer = TurnTokenSigner::from_pem(private.as_bytes()).unwrap();
        let now = 1_700_000_000;

        // Even on a default-bot DM thread key, an egress_only token suppresses
        // console.delegate and omits the internal api-rs sandbox token.
        let (_, egress_claims) = signer
            .sign_egress_only("prn_1", "slack:T1:D12345:1.2", "exe_1", now)
            .unwrap();
        let opts = resolve_tenant_options(&egress_claims).unwrap();
        assert_eq!(
            opts,
            TenantOptions {
                fallback_principal_id: None,
                requester_principal_id: None,
                suppress_console_delegate: true,
                autonomous_channel_turn: false,
                include_codemode_sandbox_token: false,
            }
        );

        // A normal DM turn token still receives the api-rs sandbox token and
        // allows console.delegate.
        let (_, normal_claims) = signer
            .sign(
                &TurnGrant {
                    principal: "prn_1".to_owned(),
                    fallback_principal: None,
                    requester: None,
                    thread_key: "slack:T1:D12345:1.2".to_owned(),
                    execution_id: "exe_1".to_owned(),
                    tools: ToolPolicy::default(),
                    as_of: None,
                },
                now,
            )
            .unwrap();
        let normal_opts = resolve_tenant_options(&normal_claims).unwrap();
        assert!(!normal_opts.suppress_console_delegate);
        assert!(normal_opts.include_codemode_sandbox_token);
    }
}
