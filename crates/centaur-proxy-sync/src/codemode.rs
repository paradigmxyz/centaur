//! The tenancy iron-proxy's principal configuration endpoint.
//!
//! The proxy authenticates with the shared control-plane token and forwards the
//! turn token it verified as `X-Iron-Tenant-Token`. That token names the
//! principal and requester, so this route never trusts a caller-supplied id.
//! The response is the iron-proxy configuration for that tenant plus a windowed
//! api-rs token bound to `codemode`.

use axum::{Json, extract::State, http::HeaderMap};
use centaur_codemode_protocol::token::{TurnClaims, TurnTokenVerifier};
use centaur_console_db::{decode_oid, models::Config};
use chrono::Utc;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;

use crate::{
    ApiError, SyncRequest,
    config::{build_codemode_config, config_hash},
    database::load_principal_record,
    models::{AppState, PgGatewayConfig},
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
    let suppress_console_delegate = claims.thread_key.starts_with("slack:bot:");
    let Some(record) = load_principal_record(
        &state.pool,
        principal_id,
        fallback_principal_id,
        requester_principal_id,
        suppress_console_delegate,
    )
    .await?
    else {
        return Err(ApiError::not_found("unknown principal"));
    };
    let config = build_codemode_config(&state, &record, Utc::now().timestamp()).await?;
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

/// Emit host- and path-scoped `iron-proxy` HTTP secret injections for
/// `centaur-pg-gateway` from the principal's resolved `pg_dsn` grants.
///
/// Only self-enforcing least-privilege DSNs (those with no proxy-enforced
/// `role` or `settings`) and valid single-segment database names are exposed.
/// Legacy `pg_dsn` grants that rely on `iron-proxy` role switching or session
/// settings are skipped fail-closed.
///
/// Each eligible database gets two rules scoped strictly to
/// `POST /v1/databases/<database>/query` on the gateway host: one injecting the
/// `pg_dsn` source ref into `X-Centaur-Pg-Dsn` (resolved by `iron-proxy` via
/// 1Password/AWS/GCP/env/inline) and one injecting `X-Pg-Gateway-Auth`. Because
/// the auth header is never injected on ungranted database paths, a caller
/// cannot forge an arbitrary DSN against an ungranted path.
pub(crate) fn append_pg_gateway_secrets(pg_gateway: Option<&PgGatewayConfig>, config: &mut Config) {
    let Some(pg_gateway) = pg_gateway else {
        return;
    };

    let mut databases = Vec::new();
    for entry in &config.postgres {
        let Some(database) = entry
            .get("database")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| is_valid_database_name(name))
        else {
            continue;
        };
        let has_role = entry
            .get("role")
            .and_then(Value::as_str)
            .is_some_and(|role| !role.trim().is_empty());
        let has_settings = entry
            .get("settings")
            .and_then(Value::as_array)
            .is_some_and(|settings| !settings.is_empty());
        if has_role || has_settings {
            tracing::warn!(
                database = %database,
                "skipping pg_dsn with proxy-enforced role/settings for pg-gateway"
            );
            continue;
        }
        let Some(dsn_source) = entry.get("dsn") else {
            continue;
        };
        databases.push(database.to_owned());

        let path = format!("/v1/databases/{database}/query");
        let query_rules = json!([{
            "host": pg_gateway.host,
            "methods": ["POST"],
            "paths": [path],
        }]);

        config.secrets.push(json!({
            "source": dsn_source,
            "inject": { "header": "X-Centaur-Pg-Dsn" },
            "rules": query_rules,
        }));
        config.secrets.push(json!({
            "source": { "type": "control_plane", "value": pg_gateway.auth_token },
            "inject": { "header": "X-Pg-Gateway-Auth" },
            "rules": query_rules,
        }));
    }

    databases.sort();
    databases.dedup();
    let list_rules = json!([{
        "host": pg_gateway.host,
        "methods": ["GET"],
        "paths": ["/v1/databases"],
    }]);
    config.secrets.push(json!({
        "source": { "type": "control_plane", "value": pg_gateway.auth_token },
        "inject": { "header": "X-Pg-Gateway-Auth" },
        "rules": list_rules,
    }));
    config.secrets.push(json!({
        "source": { "type": "control_plane", "value": databases.join(",") },
        "inject": { "header": "X-Centaur-Pg-Databases" },
        "rules": list_rules,
    }));
}

fn is_valid_database_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

#[cfg(test)]
mod tests {
    use centaur_console_db::models::Config;
    use serde_json::json;

    use super::append_pg_gateway_secrets;
    use crate::models::PgGatewayConfig;

    #[test]
    fn pg_gateway_secrets_are_scoped_per_granted_database_path() {
        let pg_gateway = PgGatewayConfig {
            host: "centaur-pg-gateway".to_owned(),
            auth_token: "gw-secret".to_owned(),
        };
        let mut config = Config {
            postgres: vec![
                json!({
                    "database": "prod",
                    "dsn": { "type": "onepassword", "ref": "op://vault/prod-ro/dsn" }
                }),
                json!({
                    "database": "analytics",
                    "dsn": { "type": "control_plane", "value": "postgresql://ro:pw@db/analytics" }
                }),
            ],
            ..Default::default()
        };

        append_pg_gateway_secrets(Some(&pg_gateway), &mut config);

        // 2 secrets per database (DSN + auth) + 2 secrets for GET /v1/databases
        assert_eq!(config.secrets.len(), 6);

        assert_eq!(
            config.secrets[0],
            json!({
                "source": { "type": "onepassword", "ref": "op://vault/prod-ro/dsn" },
                "inject": { "header": "X-Centaur-Pg-Dsn" },
                "rules": [{ "host": "centaur-pg-gateway", "methods": ["POST"], "paths": ["/v1/databases/prod/query"] }]
            })
        );
        assert_eq!(
            config.secrets[1],
            json!({
                "source": { "type": "control_plane", "value": "gw-secret" },
                "inject": { "header": "X-Pg-Gateway-Auth" },
                "rules": [{ "host": "centaur-pg-gateway", "methods": ["POST"], "paths": ["/v1/databases/prod/query"] }]
            })
        );
        assert_eq!(
            config.secrets[4],
            json!({
                "source": { "type": "control_plane", "value": "gw-secret" },
                "inject": { "header": "X-Pg-Gateway-Auth" },
                "rules": [{ "host": "centaur-pg-gateway", "methods": ["GET"], "paths": ["/v1/databases"] }]
            })
        );
        assert_eq!(
            config.secrets[5],
            json!({
                "source": { "type": "control_plane", "value": "analytics,prod" },
                "inject": { "header": "X-Centaur-Pg-Databases" },
                "rules": [{ "host": "centaur-pg-gateway", "methods": ["GET"], "paths": ["/v1/databases"] }]
            })
        );
    }

    #[test]
    fn pg_gateway_secrets_noop_when_unconfigured() {
        let mut config = Config {
            postgres: vec![json!({ "database": "prod", "dsn": { "type": "env" } })],
            ..Default::default()
        };
        append_pg_gateway_secrets(None, &mut config);
        assert!(config.secrets.is_empty());
    }

    #[test]
    fn pg_gateway_skips_legacy_role_settings_and_invalid_database_names() {
        let pg_gateway = PgGatewayConfig {
            host: "centaur-pg-gateway".to_owned(),
            auth_token: "gw-secret".to_owned(),
        };
        let mut config = Config {
            postgres: vec![
                json!({
                    "database": "legacy_role",
                    "dsn": { "type": "control_plane", "value": "postgresql://admin:pw@db/app" },
                    "role": "readonly"
                }),
                json!({
                    "database": "legacy_settings",
                    "dsn": { "type": "control_plane", "value": "postgresql://admin:pw@db/app" },
                    "settings": [{ "name": "app.tenant", "value": "123" }]
                }),
                json!({
                    "database": "bad name",
                    "dsn": { "type": "control_plane", "value": "postgresql://ro:pw@db/app" }
                }),
                json!({
                    "database": "..",
                    "dsn": { "type": "control_plane", "value": "postgresql://ro:pw@db/app" }
                }),
            ],
            ..Default::default()
        };

        append_pg_gateway_secrets(Some(&pg_gateway), &mut config);

        // Only GET /v1/databases rules emitted, with empty database list.
        assert_eq!(config.secrets.len(), 2);
        assert_eq!(config.secrets[1]["source"]["value"], json!(""));
    }
}
