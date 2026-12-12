use std::sync::Arc;

use active_record_encryption::ActiveRecordEncryption;
use centaur_codemode_protocol::token::TurnTokenVerifier;
use chrono::{DateTime, Utc};
use metrics_exporter_prometheus::PrometheusHandle;
use serde_json::Value;
use sqlx::PgPool;

use crate::cache::SyncCache;

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) ssh_targets: Vec<crate::ssh::TargetPolicy>,
    pub(crate) pool: PgPool,
    pub(crate) encryption: Arc<ActiveRecordEncryption>,
    pub(crate) jwt_secret: Option<String>,
    /// Bearer token the tenancy iron-proxy presents to the principal config
    /// route. `None` leaves that route disabled.
    pub(crate) codemode_sync_token: Option<String>,
    /// Verifies the turn token iron-proxy forwards on the principal config
    /// route. `None` makes that route refuse every tenant token.
    pub(crate) codemode_token_verifier: Option<TurnTokenVerifier>,
    pub(crate) api_hosts: Vec<String>,
    pub(crate) sync_cache: Arc<SyncCache>,
    pub(crate) metrics: PrometheusHandle,
}

#[derive(Debug)]
pub(crate) struct ProxyRecord {
    pub(crate) id: i64,
    pub(crate) name: String,
    pub(crate) labels: Value,
    pub(crate) principal_id: Option<i64>,
    pub(crate) fallback_principal_id: Option<i64>,
    pub(crate) requester_principal_id: Option<i64>,
    /// Named Slack bot turns never receive `console.delegate` even when the
    /// primary principal is a linked Console admin's `slack_dm`.
    pub(crate) suppress_console_delegate: bool,
    pub(crate) principal_assigned_at: Option<DateTime<Utc>>,
    pub(crate) requester_principal_assigned_at: Option<DateTime<Utc>>,
    pub(crate) principal_cache_version: Option<i64>,
    pub(crate) principal: Option<Value>,
    pub(crate) console_user_email: Option<String>,
    pub(crate) console_user_id: Option<i64>,
    pub(crate) console_user_admin: bool,
    pub(crate) console_user_status: Option<String>,
    pub(crate) slack_bot_home_team: bool,
    pub(crate) slack_history_channel_ids: Value,
    /// An owner-only token's liveness (expiry, owner status, app state) is
    /// not covered by the principal cache version, so such configs are always
    /// assembled live.
    pub(crate) has_owner_only_grant: bool,
}

impl ProxyRecord {
    pub(crate) fn principal_field(&self, field: &str) -> &Value {
        self.principal
            .as_ref()
            .and_then(|principal| principal.get(field))
            .unwrap_or(&Value::Null)
    }

    /// The same rule api-rs re-checks live: a default-bot Slack DM in the bot's
    /// home workspace linked to an active Console admin may act as that admin on
    /// the Console API. MCP, scheduled-task, channel, and named-bot turns never
    /// receive `console.delegate`.
    pub(crate) fn console_delegate(&self) -> bool {
        let dm_provenance = self.id == 0
            || self.labels.get("centaur.slack_dm").and_then(Value::as_str) == Some("true");
        !self.suppress_console_delegate
            && dm_provenance
            && self.fallback_principal_id.is_none()
            && self.principal_field("kind").as_str() == Some("user")
            && self.slack_bot_home_team
            && self.console_user_admin
            && self.console_user_status.as_deref() == Some("active")
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::ProxyRecord;

    fn admin_dm() -> ProxyRecord {
        ProxyRecord {
            id: 0,
            name: "codemode".to_owned(),
            labels: json!({}),
            principal_id: Some(11),
            fallback_principal_id: None,
            requester_principal_id: None,
            suppress_console_delegate: false,
            principal_assigned_at: None,
            requester_principal_assigned_at: None,
            principal_cache_version: None,
            principal: Some(json!({ "id": 11, "kind": "user" })),
            console_user_email: Some("admin@example.com".to_owned()),
            console_user_id: Some(1),
            console_user_admin: true,
            console_user_status: Some("active".to_owned()),
            slack_bot_home_team: true,
            slack_history_channel_ids: json!([]),
            has_owner_only_grant: false,
        }
    }

    #[test]
    fn named_bots_never_receive_console_delegate() {
        let mut record = admin_dm();
        assert!(record.console_delegate());

        record.suppress_console_delegate = true;
        assert!(!record.console_delegate());

        record.suppress_console_delegate = false;
        record.fallback_principal_id = Some(99);
        assert!(!record.console_delegate());
    }
}
