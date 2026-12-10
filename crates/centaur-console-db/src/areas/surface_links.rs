//! Verified chat identities used for authorization and delivery.

use sqlx::{PgConnection, PgPool};

use super::{automation, reconciliation};
use crate::{Result, SYSTEM_USER_EMAIL, slack_bot_home_team};

/// Attestation supplied by authenticated ingress code after checking the actor.
pub struct VerifiedSurfaceClaim<'a> {
    pub provider: &'a str,
    pub subject: &'a str,
    pub team_id: &'a str,
    pub email: &'a str,
}

#[derive(Debug, PartialEq, Eq)]
pub enum LinkOutcome {
    Linked,
    AlreadyLinked,
    Unmatched,
    Conflict,
}

pub fn sso_email_allowed(email: Option<&str>, domains: &[String]) -> bool {
    if domains.is_empty() {
        return true;
    }
    let email = email.unwrap_or_default().trim().to_ascii_lowercase();
    let domain = email
        .split_once('@')
        .map_or(email.as_str(), |(_, domain)| domain);
    domains.iter().any(|allowed| allowed == domain)
}

fn slack_id(value: &str, prefixes: &str) -> bool {
    let mut characters = value.chars();
    let Some(first) = characters.next() else {
        return false;
    };
    prefixes.contains(first)
        && value.len() >= 9
        && characters.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}

/// Confirms that a stored Slack DM principal still names the linked Console user.
pub async fn slack_principal_link_is_current(
    pool: &PgPool,
    principal_id: i64,
    user_id: i64,
) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM principals WHERE id = $1 AND kind = 'slack_dm'
               AND console_user_id = $2 AND linked_slack_console_user(slack_user_id, slack_team_id) = $2
         )",
    )
    .bind(principal_id)
    .bind(user_id)
    .fetch_one(pool)
    .await?)
}

pub async fn ensure_verified_surface_link(
    pool: &PgPool,
    claim: &VerifiedSurfaceClaim<'_>,
    allowed_domains: &[String],
) -> Result<LinkOutcome> {
    let email = claim.email.trim();
    if claim.provider != "slack"
        || !slack_id(claim.subject, "UW")
        || !slack_id(claim.team_id, "TE")
        || !super::auth_pages::valid_console_email(email)
        || !sso_email_allowed(Some(email), allowed_domains)
        || !slack_bot_home_team(pool, claim.team_id).await?
    {
        return Ok(LinkOutcome::Unmatched);
    }

    let mut conn = pool.acquire().await?;
    if let Some(outcome) = existing_actor(&mut conn, claim).await? {
        return Ok(outcome);
    }
    drop(conn);
    let mut tx = automation::begin_write(pool).await?;

    let owners: Vec<i64> = sqlx::query_scalar(
        "SELECT u.id FROM users u
         WHERE u.status = 'active' AND u.email <> $2 AND EXISTS (
             SELECT 1 FROM user_identities ui
             WHERE ui.user_id = u.id AND ui.email_verified
               AND ui.provider IN ('okta', 'google', 'slack')
               AND lower(btrim(ui.email)) = lower(btrim($1))
         )
         ORDER BY u.id LIMIT 2",
    )
    .bind(email)
    .bind(SYSTEM_USER_EMAIL)
    .fetch_all(&mut *tx)
    .await?;
    let [user_id] = owners.as_slice() else {
        return Ok(LinkOutcome::Unmatched);
    };

    // OAuth connect takes the same lock before saving and reconciling credentials.
    let locked: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM users WHERE id = $1 AND status = 'active' FOR NO KEY UPDATE",
    )
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    if locked.is_none() {
        return Ok(LinkOutcome::Unmatched);
    }
    if let Some(outcome) = existing_actor(&mut tx, claim).await? {
        return Ok(outcome);
    }

    // A legacy Slack login can also establish a user's actor binding.
    let has_other_identity: bool = sqlx::query_scalar(
        r"SELECT EXISTS (
             SELECT 1 FROM slack_user_identities WHERE user_id = $1
               AND subject !~ '^\s*$' AND team_id !~ '^\s*$'
         )",
    )
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await?;
    if has_other_identity {
        return Ok(LinkOutcome::Conflict);
    }

    let inserted = sqlx::query(
        "INSERT INTO user_surface_links (user_id, provider, subject, team_id, email, source, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, 'verified_email_match', now(), now())
         ON CONFLICT DO NOTHING",
    )
    .bind(user_id)
    .bind(claim.provider)
    .bind(claim.subject)
    .bind(claim.team_id)
    .bind(email)
    .execute(&mut *tx)
    .await?;
    if inserted.rows_affected() == 0 {
        return Ok(LinkOutcome::Conflict);
    }

    let principal_ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM principals
         WHERE (kind = 'console_user' AND console_user_id = $1)
            OR (kind = 'slack_dm' AND slack_user_id = $2 AND slack_team_id = $3
                AND (console_user_id IS NULL OR console_user_id = $1))
         ORDER BY id",
    )
    .bind(user_id)
    .bind(claim.subject)
    .bind(claim.team_id)
    .fetch_all(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE principals SET console_user_id = $1, updated_at = now()
         WHERE id = ANY($2) AND kind = 'slack_dm' AND console_user_id IS NULL",
    )
    .bind(user_id)
    .bind(&principal_ids)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE principals SET slack_user_id = $2, slack_team_id = $3, updated_at = now()
         WHERE id = ANY($1) AND kind = 'console_user'
           AND (slack_user_id, slack_team_id) IS DISTINCT FROM ($2, $3)",
    )
    .bind(&principal_ids)
    .bind(claim.subject)
    .bind(claim.team_id)
    .execute(&mut *tx)
    .await?;
    for id in principal_ids {
        reconciliation::apply_for_principal(&mut tx, id).await?;
    }
    automation::apply_personal_ssh_key_grants_in_tx(&mut tx, *user_id).await?;
    tx.commit().await?;
    Ok(LinkOutcome::Linked)
}

async fn existing_actor(
    conn: &mut PgConnection,
    claim: &VerifiedSurfaceClaim<'_>,
) -> Result<Option<LinkOutcome>> {
    let rows: Vec<(i64, Option<String>)> =
        sqlx::query_as("SELECT user_id, team_id FROM slack_user_identities WHERE subject = $1")
            .bind(claim.subject)
            .fetch_all(conn)
            .await?;
    Ok(match rows.as_slice() {
        [] => None,
        [(_, team_id)] if team_id.as_deref() == Some(claim.team_id) => {
            Some(LinkOutcome::AlreadyLinked)
        }
        _ => Some(LinkOutcome::Conflict),
    })
}
