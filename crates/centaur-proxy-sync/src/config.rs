use centaur_console_db::{SecretValues, Subject, models::Config, oid};
use chrono::{DateTime, Utc};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{
    ApiError,
    models::{AppState, ProxyRecord},
    tokens::{append_centaur_id_tokens, append_codemode_sandbox_token, append_sandbox_token},
};

pub(crate) async fn build_config(
    state: &AppState,
    proxy: &ProxyRecord,
    now: i64,
) -> Result<Config, ApiError> {
    let mut config = assemble_config(state, proxy).await?;
    append_sandbox_token(state, proxy, &mut config, now).await?;
    append_centaur_id_tokens(state, proxy, &mut config, now)?;
    Ok(config)
}

/// The configuration the Code Mode tenant route receives: the same credentials
/// and requester wrappers, with the windowed Code Mode `api-rs` token appended
/// only when `include_codemode_sandbox_token` is `true` (omitted for
/// `egress_only` tokens used by hands so hand shells never receive internal
/// `api-rs` or Console bearer tokens).
pub(crate) async fn build_codemode_config(
    state: &AppState,
    proxy: &ProxyRecord,
    now: i64,
    include_codemode_sandbox_token: bool,
    is_mcp_codemode: bool,
) -> Result<Config, ApiError> {
    let mut config = assemble_config(state, proxy).await?;
    if include_codemode_sandbox_token {
        append_codemode_sandbox_token(state, proxy, &mut config, now, is_mcp_codemode).await?;
    } else {
        strip_internal_api_secrets(&mut config, &state.api_hosts);
    }
    append_centaur_id_tokens(state, proxy, &mut config, now)?;
    Ok(config)
}

/// Remove any secret rules targeting internal `api-rs` / Console hosts.
/// Defense-in-depth for `egress_only` (hand) proxy configs.
pub(crate) fn strip_internal_api_secrets(config: &mut Config, api_hosts: &[String]) {
    if api_hosts.is_empty() {
        return;
    }
    let is_api_host = |host: &str| {
        let normalized = host.trim().trim_end_matches('.');
        api_hosts.iter().any(|api_host| {
            api_host
                .trim()
                .trim_end_matches('.')
                .eq_ignore_ascii_case(normalized)
        })
    };
    config.secrets.retain_mut(|secret| {
        let Some(rules) = secret.get_mut("rules").and_then(Value::as_array_mut) else {
            return true;
        };
        if rules.is_empty() {
            return true;
        }
        rules.retain(|rule| {
            !rule
                .get("host")
                .and_then(Value::as_str)
                .is_some_and(is_api_host)
        });
        !rules.is_empty()
    });
}

/// The stored credentials for the record's principal and requester, without any
/// token the caller mints.
async fn assemble_config(state: &AppState, proxy: &ProxyRecord) -> Result<Config, ApiError> {
    let Some(principal_id) = proxy.principal_id else {
        return Ok(Config::default());
    };
    let subject = Subject {
        principal_id,
        principal: proxy.principal.as_ref(),
        console_user_id: proxy.console_user_id,
        console_user_email: proxy.console_user_email.as_deref(),
        slack_history_channel_ids: &proxy.slack_history_channel_ids,
        proxy_labels: &proxy.labels,
    };
    Ok(centaur_console_db::build_config(
        &state.pool,
        SecretValues::Live(&state.encryption),
        &subject,
        proxy.fallback_principal_id,
        proxy.requester_principal_id,
    )
    .await?)
}

pub(crate) fn config_hash(proxy: &ProxyRecord, config: &Value) -> Result<String, ApiError> {
    let mut payload = config
        .as_object()
        .cloned()
        .ok_or_else(|| ApiError::internal("config was not an object"))?;
    payload.insert(
        "principal".to_owned(),
        proxy
            .principal_id
            .map(|id| Value::String(oid("prn", id)))
            .unwrap_or(Value::Null),
    );
    payload.insert(
        "principal_assigned_at".to_owned(),
        timestamp(proxy.principal_assigned_at),
    );
    payload.insert("proxy_labels".to_owned(), proxy.labels.clone());
    if let Some(fallback_id) = proxy.fallback_principal_id {
        payload.insert(
            "fallback_principal".to_owned(),
            Value::String(oid("prn", fallback_id)),
        );
    }
    if proxy.requester_principal_id.is_some() {
        payload.insert(
            "requester_principal".to_owned(),
            proxy
                .requester_principal_id
                .map(|id| Value::String(oid("prn", id)))
                .unwrap_or(Value::Null),
        );
        payload.insert(
            "requester_principal_assigned_at".to_owned(),
            timestamp(proxy.requester_principal_assigned_at),
        );
    }
    normalize_id_token_secrets_for_hash(&mut payload);
    let canonical = serde_json::to_vec(&Value::Object(payload))
        .map_err(|_| ApiError::internal("config serialization failed"))?;
    Ok(format!("sha256:{}", hex::encode(Sha256::digest(canonical))))
}

/// Replace each `X-Centaur-Id-Token` JWT value with its deterministic
/// `header.payload` signing input before hashing so randomized ES384
/// signatures stay stable across proxy-sync replicas within the same window.
fn normalize_id_token_secrets_for_hash(payload: &mut serde_json::Map<String, Value>) {
    let Some(secrets) = payload.get_mut("secrets").and_then(Value::as_array_mut) else {
        return;
    };
    for secret in secrets {
        let is_id_token = secret
            .pointer("/inject/header")
            .and_then(Value::as_str)
            .is_some_and(crate::tokens::is_reserved_id_token_header);
        if !is_id_token {
            continue;
        }
        if let Some(value) = secret.pointer_mut("/source/value")
            && let Some(jwt) = value.as_str()
            && let Some((signing_input, _sig)) = jwt.rsplit_once('.')
            && signing_input.contains('.')
        {
            *value = Value::String(signing_input.to_owned());
        }
    }
}

fn timestamp(value: Option<DateTime<Utc>>) -> Value {
    value
        .map(|value| Value::String(value.format("%Y-%m-%dT%H:%M:%SZ").to_string()))
        .unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use centaur_console_db::models::Config;
    use serde_json::json;

    use super::strip_internal_api_secrets;

    #[test]
    fn strip_internal_api_secrets_removes_api_rs_hosts_only() {
        let mut config = Config {
            secrets: vec![
                json!({
                    "source": { "type": "control_plane", "value": "api-jwt" },
                    "inject": { "header": "Authorization", "formatter": "Bearer {{ .Value }}" },
                    "rules": [{ "host": "api.internal" }, { "host": "console.internal." }],
                }),
                json!({
                    "source": { "type": "control_plane", "value": "mixed" },
                    "inject": { "header": "X-Api" },
                    "rules": [{ "host": "api.internal" }, { "host": "api.github.com" }],
                }),
                json!({
                    "source": { "type": "control_plane", "value": "gh-token" },
                    "inject": { "header": "Authorization" },
                    "rules": [{ "host": "api.github.com" }],
                }),
            ],
            ..Config::default()
        };
        let api_hosts = vec!["api.internal".to_owned(), "console.internal".to_owned()];

        strip_internal_api_secrets(&mut config, &api_hosts);

        assert_eq!(config.secrets.len(), 2);
        assert_eq!(
            config.secrets[0]["rules"],
            json!([{ "host": "api.github.com" }])
        );
        assert_eq!(
            config.secrets[1]["rules"],
            json!([{ "host": "api.github.com" }])
        );
    }
}
