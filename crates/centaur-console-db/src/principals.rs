use serde_json::Value;
use sqlx::{PgPool, Row};

use crate::{
    Result,
    areas::principals::PRINCIPAL_COLUMNS,
    config::{SecretValues, Subject, build_config},
    models::Config,
};

/// A principal row, with the attributes callers compare and report.
#[derive(Clone, Debug, PartialEq, sqlx::FromRow)]
pub struct Principal {
    pub id: i64,
    pub foreign_id: Option<String>,
    pub name: Option<String>,
    pub kind: String,
    pub labels: Value,
    pub slack_user_id: Option<String>,
    pub slack_channel_id: Option<String>,
    pub slack_team_id: Option<String>,
    pub slack_email: Option<String>,
    pub console_user_id: Option<i64>,
    pub sandbox_repo_cache: String,
    pub sandbox_observability_enabled: bool,
}

pub async fn find_principal(pool: &PgPool, id: i64) -> Result<Option<Principal>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {PRINCIPAL_COLUMNS} FROM principals WHERE id = $1"
    )))
    .bind(id)
    .fetch_optional(pool)
    .await?)
}

pub async fn find_principal_by_foreign_id(
    pool: &PgPool,
    foreign_id: &str,
) -> Result<Option<Principal>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {PRINCIPAL_COLUMNS} FROM principals WHERE foreign_id = $1"
    )))
    .bind(foreign_id)
    .fetch_optional(pool)
    .await?)
}

/// The principal's own configuration with every secret value redacted: what
/// its proxy is served, before requester credentials and minted tokens.
/// `None` when the principal does not exist.
pub async fn effective_config(pool: &PgPool, principal_id: i64) -> Result<Option<Config>> {
    let Some(row) = sqlx::query(
        "SELECT to_jsonb(pr) AS principal, u.id AS console_user_id, u.email AS console_user_email, \
                COALESCE(( \
                    SELECT jsonb_agg(effective.channel_id ORDER BY effective.channel_id) \
                    FROM ( \
                        SELECT permissions.channel_id \
                        FROM slack_channel_permissions permissions \
                        WHERE permissions.principal_id = pr.id \
                           OR permissions.role_id IN (SELECT role_id FROM effective_principal_roles WHERE principal_id = pr.id) \
                        GROUP BY permissions.channel_id \
                        HAVING bool_or(permissions.history_enabled) \
                    ) effective \
                ), '[]'::jsonb) AS slack_history_channel_ids \
         FROM principals pr \
         LEFT JOIN users u ON u.id = pr.console_user_id \
           AND (pr.kind <> 'slack_dm' OR u.id = linked_slack_console_user(pr.slack_user_id, pr.slack_team_id)) \
         WHERE pr.id = $1",
    )
    .bind(principal_id)
    .fetch_optional(pool)
    .await?
    else {
        return Ok(None);
    };
    let principal: Value = row.try_get("principal")?;
    let console_user_email: Option<String> = row.try_get("console_user_email")?;
    let slack_history_channel_ids: Value = row.try_get("slack_history_channel_ids")?;
    let subject = Subject {
        principal_id,
        principal: Some(&principal),
        console_user_id: row.try_get("console_user_id")?,
        console_user_email: console_user_email.as_deref(),
        slack_history_channel_ids: &slack_history_channel_ids,
        proxy_labels: &Value::Object(Default::default()),
    };
    build_config(pool, SecretValues::Redacted, &subject, None, None)
        .await
        .map(Some)
}
