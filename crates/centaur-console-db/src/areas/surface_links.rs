//! Verified chat identities used for authorization and delivery.

use sqlx::PgPool;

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
    AlreadyLinked { repaired: bool },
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
        || claim.subject == "USLACK"
        || !automation::slack_user_id_valid(claim.subject)
        || !automation::slack_team_id_valid(claim.team_id)
        || !super::auth_pages::valid_console_email(email)
        || !sso_email_allowed(Some(email), allowed_domains)
        || !slack_bot_home_team(pool, claim.team_id).await?
    {
        return Ok(LinkOutcome::Unmatched);
    }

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

    // OAuth connect and SSO identity writes take this lock before reconciling.
    automation::lock_user_for_reconciliation(&mut tx, *user_id).await?;
    let verified: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM users u JOIN user_identities ui ON ui.user_id = u.id
             WHERE u.id = $1 AND u.status = 'active' AND u.email <> $2
               AND ui.email_verified AND ui.provider IN ('okta', 'google', 'slack')
               AND lower(btrim(ui.email)) = lower(btrim($3))
         )",
    )
    .bind(user_id)
    .bind(SYSTEM_USER_EMAIL)
    .bind(email)
    .fetch_one(&mut *tx)
    .await?;
    if !verified {
        return Ok(LinkOutcome::Unmatched);
    }

    let existing_owner: Option<i64> =
        sqlx::query_scalar("SELECT linked_slack_console_user($1, $2)")
            .bind(claim.subject)
            .bind(claim.team_id)
            .fetch_one(&mut *tx)
            .await?;
    let mut linked = false;
    if existing_owner != Some(*user_id) {
        let conflict: bool = sqlx::query_scalar(
            r"SELECT EXISTS (
                 SELECT 1 FROM slack_user_identities
                 WHERE subject = $2 OR (user_id = $1 AND subject !~ '^\s*$' AND team_id !~ '^\s*$')
             )",
        )
        .bind(user_id)
        .bind(claim.subject)
        .fetch_one(&mut *tx)
        .await?;
        if conflict {
            return Ok(LinkOutcome::Conflict);
        }

        linked = sqlx::query(
            "INSERT INTO user_surface_links (user_id, provider, subject, team_id, email, source, created_at, updated_at)
             VALUES ($1, 'slack', $2, $3, $4, 'verified_email_match', now(), now())
             ON CONFLICT DO NOTHING",
        )
        .bind(user_id)
        .bind(claim.subject)
        .bind(claim.team_id)
        .bind(email)
        .execute(&mut *tx)
        .await?
        .rows_affected() != 0;
        if !linked {
            return Ok(LinkOutcome::Conflict);
        }
    }

    let principals: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT id, sync_config_cache_version FROM principals
         WHERE (kind = 'console_user' AND console_user_id = $1)
            OR (kind = 'slack_dm' AND upper(btrim(slack_user_id)) = $2 AND upper(btrim(slack_team_id)) = $3)
         ORDER BY id",
    )
    .bind(user_id)
    .bind(claim.subject)
    .bind(claim.team_id)
    .fetch_all(&mut *tx)
    .await?;
    let principal_ids: Vec<i64> = principals.iter().map(|(id, _)| *id).collect();
    sqlx::query(
        "UPDATE principals SET console_user_id = $1, updated_at = now()
         WHERE id = ANY($2) AND kind = 'slack_dm' AND console_user_id IS DISTINCT FROM $1",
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
    for id in &principal_ids {
        reconciliation::apply_for_surface_owner(&mut tx, *id, Some(*user_id)).await?;
    }
    automation::apply_personal_ssh_key_grants_in_tx(&mut tx, *user_id).await?;
    let repaired = if linked {
        false
    } else {
        let after: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT id, sync_config_cache_version FROM principals WHERE id = ANY($1) ORDER BY id",
        )
        .bind(&principal_ids)
        .fetch_all(&mut *tx)
        .await?;
        principals != after
    };
    tx.commit().await?;
    Ok(if linked {
        LinkOutcome::Linked
    } else {
        LinkOutcome::AlreadyLinked { repaired }
    })
}
