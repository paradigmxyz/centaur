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
/// and requester wrappers, with the windowed Code Mode token appended.
pub(crate) async fn build_codemode_config(
    state: &AppState,
    proxy: &ProxyRecord,
    now: i64,
) -> Result<Config, ApiError> {
    let mut config = assemble_config(state, proxy).await?;
    append_codemode_sandbox_token(state, proxy, &mut config, now).await?;
    append_centaur_id_tokens(state, proxy, &mut config, now)?;
    Ok(config)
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
            .is_some_and(|h| h.trim().eq_ignore_ascii_case("X-Centaur-Id-Token"));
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
