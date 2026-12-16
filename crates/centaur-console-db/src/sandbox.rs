use serde_json::Value;
use sqlx::PgPool;

use crate::{Result, decode_oid};

/// The proxy fields sandbox entitlement JWTs are checked against.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct ConsoleProxy {
    pub id: i64,
    pub name: String,
    pub labels: serde_json::Value,
    pub principal_id: Option<i64>,
    pub labels: Value,
}

impl ConsoleProxy {
    pub const MCP_CODEMODE_WORKLOAD_LABEL: &'static str = "centaur.ai/workload";
    pub const MCP_CODEMODE_WORKLOAD_VALUE: &'static str = "codemode";

    /// Console only treats a proxy as authoritative while it carries a
    /// principal; an unassigned proxy can boot and wait for assignment.
    pub fn assigned(&self) -> bool {
        self.principal_id.is_some()
    }

    /// Whether this proxy row was registered for a per-principal MCP Code Mode
    /// sandbox (`centaur.ai/workload = codemode`).
    pub fn is_mcp_codemode(&self) -> bool {
        self.labels
            .get(Self::MCP_CODEMODE_WORKLOAD_LABEL)
            .and_then(serde_json::Value::as_str)
            == Some(Self::MCP_CODEMODE_WORKLOAD_VALUE)
    }

    /// Whether this proxy was registered for a default-bot Slack DM turn.
    pub fn is_slack_dm(&self) -> bool {
        self.labels.get("centaur.slack_dm").and_then(Value::as_str) == Some("true")
    }
}

/// The proxy named by `oid`, when it exists.
pub async fn find_console_proxy(pool: &PgPool, oid: &str) -> Result<Option<ConsoleProxy>> {
    let Some(id) = decode_oid("prx", oid) else {
        return Ok(None);
    };
    Ok(
        sqlx::query_as("SELECT id, name, labels, principal_id FROM proxies WHERE id = $1")
            .bind(id)
            .fetch_optional(pool)
            .await?,
    )
}

/// Whether `team_id` belongs to a workspace the Slack bot itself is in. Used
/// to keep the console API's sandbox-delegated authority inside the bot's home
/// workspace.
pub async fn slack_bot_home_team(pool: &PgPool, team_id: &str) -> Result<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM slack_bot_channels WHERE team_id = $1)")
            .bind(team_id)
            .fetch_one(pool)
            .await?,
    )
}
