use centaur_console_db::areas::{
    auth_pages::{SsoIdentity, link_or_provision_user},
    automation::slack_policy_for_user,
    principals::{PrincipalWrite, upsert_principal},
    surface_links::{LinkOutcome, VerifiedSurfaceClaim, ensure_verified_surface_link},
};
use sqlx::PgPool;

mod common;

async fn user(pool: &PgPool, email: &str, status: &str) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO users (email, status, created_at, updated_at)
         VALUES ($1, $2, now(), now()) RETURNING id",
    )
    .bind(email)
    .bind(status)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn sso(pool: &PgPool, user: i64, email: &str, verified: bool) {
    sqlx::query(
        "INSERT INTO user_identities (user_id, provider, subject, email, email_verified, created_at, updated_at)
         VALUES ($1, 'okta', $1::bigint::text, $2, $3, now(), now())",
    )
    .bind(user)
    .bind(email)
    .bind(verified)
    .execute(pool)
    .await
    .unwrap();
}

async fn home_team(pool: &PgPool, team: &str) {
    sqlx::query(
        "INSERT INTO slack_bot_channels (team_id, channel_id, bot_user_id, name, created_at, updated_at)
         VALUES ($1, 'C000000001', 'U000000001', 'test', now(), now())",
    )
    .bind(team)
    .execute(pool)
    .await
    .unwrap();
}

async fn version(pool: &PgPool, id: i64) -> i64 {
    sqlx::query_scalar("SELECT sync_config_cache_version FROM principals WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn personal_credential(pool: &PgPool, owner: i64, provider: &str, owner_only: bool) -> i64 {
    sqlx::query_scalar(
        "WITH app AS (
            INSERT INTO oauth_apps (slug, provider, client_id, client_secret, owner_only, created_by_id, created_at, updated_at)
            VALUES ($1 || '-' || $2::bigint::text, $1, 'test', 'test', $3, $2, now(), now()) RETURNING id
         ), credential AS (
            INSERT INTO broker_credentials (oauth_app_id, token_endpoint, provider_email, created_by_id, created_at, updated_at)
            SELECT id, 'https://idp.example/token', 'personal@example.net', $2, now(), now()
            FROM app RETURNING id
         )
         INSERT INTO static_secrets (broker_credential_id, created_by_id, created_at, updated_at)
         SELECT id, $2, now(), now() FROM credential RETURNING id",
    )
    .bind(provider)
    .bind(owner)
    .bind(owner_only)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn first_verified_turn_binds_existing_principal_and_reconciles_personal_grants() {
    let Some(pool) = common::database().await else {
        return;
    };
    let nonce = format!("{:016X}", rand::random::<u64>());
    let email = format!("actor-{nonce}@example.com");
    let owner = user(&pool, &email, "active").await;
    sso(&pool, owner, &format!(" {} ", email.to_uppercase()), true).await;
    let subject = format!("U{nonce}");
    let team = format!("T{nonce}");
    home_team(&pool, &team).await;

    let foreign_id = format!("slack-user-{}", nonce.to_lowercase());
    let write = PrincipalWrite {
        kind: Some(Some("slack_dm".into())),
        slack_user_id: Some(Some(subject.clone())),
        slack_team_id: Some(Some(team.clone())),
        slack_email: Some(Some(email.clone())),
        ..PrincipalWrite::default()
    };
    let (actor, _) = upsert_principal(&pool, &foreign_id, &write, owner)
        .await
        .unwrap();
    // A workflow or any other caller can set ordinary principal metadata.
    assert_eq!(actor.row.console_user_id, None);
    let before = version(&pool, actor.row.id).await;

    let console: i64 = sqlx::query_scalar(
        "INSERT INTO principals (kind, console_user_id, created_by_id, created_at, updated_at)
         VALUES ('console_user', $1, $1, now(), now()) RETURNING id",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await
    .unwrap();
    let owner_only = personal_credential(&pool, owner, "custom", true).await;
    let github = personal_credential(&pool, owner, "github", false).await;
    let ssh_key: i64 = sqlx::query_scalar(
        "INSERT INTO ssh_key_secrets (name, public_key, owner_id, created_by_id, created_at, updated_at)
         VALUES ('test', 'test-key', $1, $1, now(), now()) RETURNING id",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await
    .unwrap();

    let claim = VerifiedSurfaceClaim {
        provider: "slack",
        subject: &subject,
        team_id: &team,
        email: &email,
    };
    assert_eq!(
        ensure_verified_surface_link(&pool, &claim, &["elsewhere.example".into()])
            .await
            .unwrap(),
        LinkOutcome::Unmatched
    );
    let (first, duplicate) = tokio::join!(
        ensure_verified_surface_link(&pool, &claim, &[]),
        ensure_verified_surface_link(&pool, &claim, &[]),
    );
    let outcomes = [first.unwrap(), duplicate.unwrap()];
    assert!(outcomes.contains(&LinkOutcome::Linked));
    assert!(outcomes.contains(&LinkOutcome::AlreadyLinked));
    assert!(version(&pool, actor.row.id).await > before);

    let actor_after = centaur_console_db::find_principal(&pool, actor.row.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(actor_after.console_user_id, Some(owner));
    let console_after = centaur_console_db::find_principal(&pool, console)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        console_after.slack_user_id.as_deref(),
        Some(subject.as_str())
    );
    assert_eq!(console_after.slack_team_id.as_deref(), Some(team.as_str()));
    let slack_policy = slack_policy_for_user(&pool, owner).await.unwrap();
    assert_eq!(
        slack_policy.slack_user_id.as_deref(),
        Some(subject.as_str())
    );
    assert_eq!(slack_policy.slack_team_id.as_deref(), Some(team.as_str()));

    for principal in [actor.row.id, console] {
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM grants WHERE principal_id = $1
             AND (static_secret_id IN ($2, $3) OR ssh_key_secret_id = $4)",
        )
        .bind(principal)
        .bind(owner_only)
        .bind(github)
        .bind(ssh_key)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 3);
    }
    let after = version(&pool, actor.row.id).await;
    let (again, _) = upsert_principal(
        &pool,
        &foreign_id,
        &PrincipalWrite {
            slack_email: Some(Some("other@example.net".into())),
            ..PrincipalWrite::default()
        },
        owner,
    )
    .await
    .unwrap();
    assert_eq!(again.row.console_user_id, Some(owner));
    let after_upsert = version(&pool, actor.row.id).await;
    assert!(after_upsert >= after);
    assert_eq!(
        ensure_verified_surface_link(&pool, &claim, &[])
            .await
            .unwrap(),
        LinkOutcome::AlreadyLinked
    );
    assert_eq!(version(&pool, actor.row.id).await, after_upsert);

    // Missing email would be accepted for an existing login identity.
    let login = link_or_provision_user(
        &pool,
        "slack",
        &SsoIdentity {
            subject,
            email: None,
            email_verified: false,
            team_id: Some(team),
            name: None,
            groups: vec![],
        },
        false,
        false,
    )
    .await;
    assert!(matches!(
        login,
        Err(centaur_console_db::Error::InvalidData(_))
    ));
}

#[tokio::test]
async fn rejects_missing_unverified_inactive_and_ambiguous_sso_matches() {
    let Some(pool) = common::database().await else {
        return;
    };
    let nonce = format!("{:016X}", rand::random::<u64>());
    let email = format!("actor-{nonce}@example.com");
    let owner = user(&pool, &email, "active").await;
    let subject = format!("U{nonce}");
    let team = format!("T{nonce}");
    let claim = VerifiedSurfaceClaim {
        provider: "slack",
        subject: &subject,
        team_id: &team,
        email: &email,
    };
    sso(&pool, owner, &email, true).await;
    assert_eq!(
        ensure_verified_surface_link(&pool, &claim, &[])
            .await
            .unwrap(),
        LinkOutcome::Unmatched
    );
    home_team(&pool, &team).await;

    sqlx::query("UPDATE user_identities SET email_verified = false WHERE user_id = $1")
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        ensure_verified_surface_link(&pool, &claim, &[])
            .await
            .unwrap(),
        LinkOutcome::Unmatched
    );
    sqlx::query("UPDATE user_identities SET email_verified = true WHERE user_id = $1")
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE users SET status = 'disabled' WHERE id = $1")
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        ensure_verified_surface_link(&pool, &claim, &[])
            .await
            .unwrap(),
        LinkOutcome::Unmatched
    );
    sqlx::query("UPDATE users SET status = 'active' WHERE id = $1")
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
    let other = user(&pool, &format!("other-{nonce}@example.com"), "active").await;
    sso(&pool, other, &email, true).await;
    assert_eq!(
        ensure_verified_surface_link(&pool, &claim, &[])
            .await
            .unwrap(),
        LinkOutcome::Unmatched
    );
}

#[tokio::test]
async fn surface_link_constraints_and_statement_cache_invalidation() {
    let Some(pool) = common::database().await else {
        return;
    };
    let nonce = format!("{:016X}", rand::random::<u64>());
    let first = user(&pool, &format!("first-{nonce}@example.com"), "active").await;
    let second = user(&pool, &format!("second-{nonce}@example.com"), "active").await;
    let subject = format!("U{nonce}");
    let team = format!("T{nonce}");
    let actor: i64 = sqlx::query_scalar(
        "INSERT INTO principals (kind, slack_user_id, slack_team_id, created_by_id, created_at, updated_at)
         VALUES ('slack_dm', $1, $2, $3, now(), now()) RETURNING id",
    )
    .bind(&subject)
    .bind(&team)
    .bind(first)
    .fetch_one(&pool)
    .await
    .unwrap();
    let before = version(&pool, actor).await;
    let insert = |owner, subject: String, source: &'static str| {
        sqlx::query(
            "INSERT INTO user_surface_links (user_id, provider, subject, team_id, source, created_at, updated_at)
             VALUES ($1, 'slack', $2, $3, $4, now(), now())",
        )
        .bind(owner)
        .bind(subject)
        .bind(team.clone())
        .bind(source)
        .execute(&pool)
    };
    insert(first, subject.clone(), "admin_link").await.unwrap();
    assert_eq!(version(&pool, actor).await, before + 1);
    for (user, subject, source, code) in [
        (second, subject.clone(), "manual_link", "23505"),
        (first, format!("W{nonce}"), "manual_link", "23505"),
        (second, format!("W{nonce}"), "unsupported", "23514"),
    ] {
        let error = insert(user, subject, source).await.unwrap_err();
        assert_eq!(
            error.as_database_error().unwrap().code().as_deref(),
            Some(code)
        );
    }
    sqlx::query("UPDATE user_surface_links SET source = 'manual_link' WHERE user_id = $1")
        .bind(first)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(version(&pool, actor).await, before + 2);
    sqlx::query("DELETE FROM user_surface_links WHERE user_id = $1")
        .bind(first)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(version(&pool, actor).await, before + 3);

    insert(second, subject.clone(), "admin_link").await.unwrap();
    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(second)
        .execute(&pool)
        .await
        .unwrap();
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM user_surface_links WHERE subject = $1")
            .bind(&subject)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(count, 0);
    assert_eq!(version(&pool, actor).await, before + 5);
}
