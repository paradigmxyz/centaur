//! Console-user principal provisioning against a Postgres database holding
//! Console's schema.
//!
//! Set `CONSOLE_DB_TEST_DATABASE_URL` to a database migrated with
//! `cargo run -p centaur-console-db --example migrate -- <url>`. Every test creates uniquely named rows and removes
//! them again: the default role a test creates is `assign_by_default`, which is
//! global state, so leaving it behind would change how every other test's
//! principals are provisioned.
//!
//! The MCP consent flow and the scheduled-task author hook both provision a
//! console-user principal; these tests pin the row that provisioner writes
//! (labels, `created_by`, the `user-mcp` and default role assignments, and the
//! sync-config cache version the write produces) so neither path can drift.

use centaur_console_db::{
    ConsoleUser, ConsoleUserStatus,
    areas::{
        admin::{SystemSettingValues, system_setting, write_system_settings},
        auth_pages::{SsoIdentity, link_or_provision_user, provision_user_principal},
        principals::{PrincipalWrite, load_principal_view, upsert_principal},
    },
};
use serde_json::{Value, json};
use sqlx::{
    PgPool, Row,
    postgres::{PgConnectOptions, PgPoolOptions},
};

mod common;

use common::database;

/// The default role is global state and cleanup removes every stale
/// `provisioning-test-default-` row, so these tests run one at a time.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Fixture {
    /// Read/write, as the Console provisioner runs in api-rs.
    pool: PgPool,
    unique: String,
    user_id: i64,
    _serial: tokio::sync::MutexGuard<'static, ()>,
}

impl Fixture {
    async fn new() -> Option<Self> {
        let serial = SERIAL.lock().await;
        let pool = database().await?;
        let unique = format!("{:016x}", rand::random::<u64>());
        // A crashed earlier run can leave its default role behind; only this
        // test uses the `provisioning-test-default-` prefix.
        sqlx::query(
            "DELETE FROM principal_roles WHERE role_id IN \
             (SELECT id FROM roles WHERE foreign_id LIKE 'provisioning-test-default-%')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("DELETE FROM roles WHERE foreign_id LIKE 'provisioning-test-default-%'")
            .execute(&pool)
            .await
            .unwrap();
        let user_id: i64 = sqlx::query_scalar(
            "INSERT INTO users (email, name, admin, status, created_at, updated_at) \
             VALUES ($1, $2, true, 'active', now(), now()) RETURNING id",
        )
        .bind(format!("provisioner-{unique}@example.com"))
        .bind(format!("Provisioner {unique}"))
        .fetch_one(&pool)
        .await
        .unwrap();
        Some(Self {
            pool,
            unique,
            user_id,
            _serial: serial,
        })
    }

    fn user(&self, name: Option<&str>) -> ConsoleUser {
        ConsoleUser {
            id: self.user_id,
            email: format!("provisioner-{}@example.com", self.unique),
            name: name.map(str::to_owned),
            admin: true,
            status: ConsoleUserStatus::Active,
        }
    }

    async fn principal(&self, id: i64) -> (Value, String, Option<i64>, Option<i64>, i64) {
        let row = sqlx::query(
            "SELECT labels, kind, console_user_id, created_by_id, sync_config_cache_version \
             FROM principals WHERE id = $1",
        )
        .bind(id)
        .fetch_one(&self.pool)
        .await
        .unwrap();
        (
            row.try_get("labels").unwrap(),
            row.try_get("kind").unwrap(),
            row.try_get("console_user_id").unwrap(),
            row.try_get("created_by_id").unwrap(),
            row.try_get("sync_config_cache_version").unwrap(),
        )
    }

    async fn role_ids(&self, principal_id: i64) -> Vec<String> {
        let mut rows: Vec<String> = sqlx::query_scalar(
            "SELECT r.foreign_id FROM principal_roles pr JOIN roles r ON r.id = pr.role_id \
             WHERE pr.principal_id = $1 ORDER BY r.foreign_id",
        )
        .bind(principal_id)
        .fetch_all(&self.pool)
        .await
        .unwrap();
        rows.sort();
        rows
    }

    async fn default_role(&self) -> String {
        let foreign_id = format!("provisioning-test-default-{}", self.unique);
        sqlx::query(
            "INSERT INTO roles (foreign_id, name, labels, assign_by_default, created_by_id, \
                               created_at, updated_at) \
             VALUES ($1, 'Default Role', '{}', true, $2, now(), now())",
        )
        .bind(&foreign_id)
        .bind(self.user_id)
        .execute(&self.pool)
        .await
        .unwrap();
        foreign_id
    }

    /// Removes the users, principals, grants, and roles this test created.
    async fn cleanup(&self, principal_ids: &[i64]) {
        for &principal_id in principal_ids {
            sqlx::query("DELETE FROM principal_roles WHERE principal_id = $1")
                .bind(principal_id)
                .execute(&self.pool)
                .await
                .unwrap();
            sqlx::query("DELETE FROM grants WHERE principal_id = $1")
                .bind(principal_id)
                .execute(&self.pool)
                .await
                .unwrap();
            sqlx::query("DELETE FROM principals WHERE id = $1")
                .bind(principal_id)
                .execute(&self.pool)
                .await
                .unwrap();
        }
        sqlx::query(
            "DELETE FROM principal_roles WHERE role_id IN \
                     (SELECT id FROM roles WHERE foreign_id LIKE 'provisioning-test-default-%')",
        )
        .execute(&self.pool)
        .await
        .unwrap();
        sqlx::query("DELETE FROM roles WHERE foreign_id LIKE 'provisioning-test-default-%'")
            .execute(&self.pool)
            .await
            .unwrap();
        // The `user-mcp` role keeps `created_by_id` pointing at this user (the
        // first provisioner to run in the database), so the user stays.
    }
}

#[tokio::test]
async fn provisions_the_rails_row_and_assignments() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let default_role = fixture.default_role().await;

    let principal = provision_user_principal(&fixture.pool, &fixture.user(None))
        .await
        .unwrap();

    let (labels, kind, console_user_id, created_by_id, version) =
        fixture.principal(principal.id).await;
    assert_eq!(kind, "user");
    assert_eq!(console_user_id, Some(fixture.user_id));
    assert_eq!(created_by_id, Some(fixture.user_id));
    assert_eq!(
        labels,
        json!({ "managed-by": "centaur", "centaur.sandbox_repo_cache": "all" }),
        "the sandbox repo-cache label plus managed-by"
    );
    // The default-role insert fires the `principal_roles` trigger once.
    assert_eq!(version, 1);
    let roles = fixture.role_ids(principal.id).await;
    assert!(
        roles.contains(&default_role),
        "after_create :assign_default_roles, got {roles:?}"
    );
    fixture.cleanup(&[principal.id]).await;
}

#[tokio::test]
async fn reprovisioning_is_idempotent_and_updates_like_rails() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let first = provision_user_principal(&fixture.pool, &fixture.user(Some("First")))
        .await
        .unwrap();
    let (_, _, _, _, initial_version) = fixture.principal(first.id).await;
    let roles = fixture.role_ids(first.id).await;

    // An unchanged re-run writes nothing and so produces no extra invalidation.
    let again = provision_user_principal(&fixture.pool, &fixture.user(Some("First")))
        .await
        .unwrap();
    assert_eq!(again.id, first.id);
    let (_, _, _, _, version) = fixture.principal(first.id).await;
    assert_eq!(version, initial_version);

    // A changed name is a sync-config field, so it bumps the version once.
    let renamed = provision_user_principal(&fixture.pool, &fixture.user(Some("Second")))
        .await
        .unwrap();
    assert_eq!(renamed.id, first.id);
    let (labels, _, _, _, version) = fixture.principal(first.id).await;
    assert_eq!(version, initial_version + 1);
    assert_eq!(
        labels,
        json!({ "managed-by": "centaur", "centaur.sandbox_repo_cache": "all" })
    );
    // Role assignments survive the update unchanged; the `user-mcp` assignment
    // only runs for a newly created principal.
    assert_eq!(fixture.role_ids(first.id).await, roles);
    fixture.cleanup(&[first.id]).await;
}

#[tokio::test]
async fn a_blank_name_falls_back_to_the_email() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let principal = provision_user_principal(&fixture.pool, &fixture.user(Some("   ")))
        .await
        .unwrap();
    let name: Option<String> = sqlx::query_scalar("SELECT name FROM principals WHERE id = $1")
        .bind(principal.id)
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
    assert_eq!(
        name,
        Some(format!("provisioner-{}@example.com", fixture.unique))
    );
    fixture.cleanup(&[principal.id]).await;
}

/// Asserts that a principal's stored sandbox access matches `defaults`.
async fn assert_sandbox_access(pool: &PgPool, principal_id: i64, defaults: &SystemSettingValues) {
    let row = load_principal_view(pool, principal_id)
        .await
        .unwrap()
        .expect("the principal exists")
        .row;
    assert_eq!(
        row.labels["centaur.sandbox_repo_cache"],
        json!(defaults.default_sandbox_repo_cache)
    );
    assert_eq!(row.sandbox_repo_cache, defaults.default_sandbox_repo_cache);
    assert_eq!(
        row.sandbox_observability_enabled,
        defaults.default_sandbox_observability_enabled
    );
    assert_eq!(
        row.sandbox_sessions_read_enabled,
        defaults.default_sandbox_sessions_read_enabled
    );
    assert_eq!(
        row.sandbox_workflows_read_enabled,
        defaults.default_sandbox_workflows_read_enabled
    );
    assert_eq!(
        row.sandbox_workflows_write_enabled,
        defaults.default_sandbox_workflows_write_enabled
    );
}

#[tokio::test]
async fn new_users_start_with_the_administrator_sandbox_defaults() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    // The settings row is deployment-wide and the admin tests assert on it, so
    // shadow its table on a connection only this test uses.
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(PgConnectOptions::clone(&fixture.pool.connect_options()))
        .await
        .unwrap();
    sqlx::query("CREATE TEMPORARY TABLE system_settings (LIKE system_settings INCLUDING ALL)")
        .execute(&pool)
        .await
        .unwrap();
    let setting = system_setting(&pool).await.unwrap();
    let user = fixture.user(None);

    // Across the two saves each flag takes a different pair of values, at least
    // one of them unlike the column default, so a missing or swapped column
    // fails.
    let first_defaults = SystemSettingValues {
        default_sandbox_repo_cache: "none".to_owned(),
        default_sandbox_observability_enabled: false,
        default_sandbox_sessions_read_enabled: true,
        default_sandbox_workflows_read_enabled: false,
        default_sandbox_workflows_write_enabled: true,
        ..setting.values.clone()
    };
    write_system_settings(&pool, setting.id, &first_defaults, None)
        .await
        .unwrap();
    let first = provision_user_principal(&pool, &user).await.unwrap();
    assert_sandbox_access(&pool, first.id, &first_defaults).await;

    // New defaults do not change a principal that already exists.
    let second_defaults = SystemSettingValues {
        default_sandbox_repo_cache: "public".to_owned(),
        default_sandbox_observability_enabled: false,
        default_sandbox_sessions_read_enabled: false,
        default_sandbox_workflows_read_enabled: true,
        default_sandbox_workflows_write_enabled: true,
        ..setting.values
    };
    write_system_settings(&pool, setting.id, &second_defaults, None)
        .await
        .unwrap();
    let again = provision_user_principal(&pool, &user).await.unwrap();
    assert_eq!(again.id, first.id);
    assert_sandbox_access(&pool, first.id, &first_defaults).await;

    fixture.cleanup(&[first.id]).await;
    let second = provision_user_principal(&pool, &user).await.unwrap();
    assert_sandbox_access(&pool, second.id, &second_defaults).await;
    fixture.cleanup(&[second.id]).await;
}

#[tokio::test]
async fn console_first_and_slack_dm_converge_to_one_user_principal() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let home_team = format!(
        "T{:08}",
        (fixture.user_id.unsigned_abs() % 80_000_000) + 10_000_000
    );
    let slack_user = format!(
        "U{:08}",
        (fixture.user_id.unsigned_abs() % 80_000_000) + 10_000_000
    );
    let email = format!("provisioner-{}@example.com", fixture.unique);
    sqlx::query(
        "INSERT INTO slack_bot_channels (team_id, channel_id, name, bot_user_id, created_at, updated_at)          VALUES ($1, $2, 'general', 'U00000001', now(), now())",
    )
    .bind(&home_team)
    .bind(format!("C{}", fixture.unique))
    .execute(&fixture.pool)
    .await
    .unwrap();

    // 1. Console-first principal provisioning.
    let console_principal =
        provision_user_principal(&fixture.pool, &fixture.user(Some("Ada Console")))
            .await
            .unwrap();

    // 2. Later, a home-team Slack DM upsert arrives for the same active user
    //    (e.g. Google-SSO-first -> Slack-later) and converges onto the single
    //    Console-first principal.
    let slack_fid = format!(
        "slack-user-{}-{}",
        home_team.to_lowercase(),
        slack_user.to_lowercase()
    );
    let (slack_view, was_new) = upsert_principal(
        &fixture.pool,
        &slack_fid,
        &PrincipalWrite {
            kind: Some(Some("user".to_owned())),
            name: Some(Some("Slack DM @Ada".to_owned())),
            slack_team_id: Some(Some(home_team.clone())),
            slack_user_id: Some(Some(slack_user.clone())),
            slack_email: Some(Some(email.clone())),
            ..PrincipalWrite::default()
        },
        fixture.user_id,
    )
    .await
    .unwrap();

    assert!(!was_new);
    assert_eq!(slack_view.row.id, console_principal.id);
    assert_eq!(slack_view.row.foreign_id, None);
    assert_eq!(slack_view.row.name.as_deref(), Some("Ada Console"));
    assert_eq!(slack_view.row.console_user_id, Some(fixture.user_id));
    assert_eq!(slack_view.row.slack_user_id, None);
    assert_eq!(slack_view.row.slack_team_id, None);
    let slack_ident: (String, Option<String>) = sqlx::query_as(
        "SELECT subject, team_id FROM user_identities WHERE user_id = $1 AND provider = 'slack'",
    )
    .bind(fixture.user_id)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(slack_ident, (slack_user, Some(home_team.clone())));

    sqlx::query("DELETE FROM user_identities WHERE user_id = $1")
        .bind(fixture.user_id)
        .execute(&fixture.pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM slack_bot_channels WHERE team_id = $1")
        .bind(&home_team)
        .execute(&fixture.pool)
        .await
        .unwrap();
    fixture.cleanup(&[console_principal.id]).await;
}

#[tokio::test]
async fn slack_first_user_and_google_sso_converge_to_one_user_and_principal() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let home_team = format!(
        "T{:08}",
        (fixture.user_id.unsigned_abs() % 80_000_000) + 11_000_000
    );
    let slack_user = format!(
        "U{:08}",
        (fixture.user_id.unsigned_abs() % 80_000_000) + 11_000_000
    );
    let email = format!("slack-first-{}@example.com", fixture.unique);
    sqlx::query(
        "INSERT INTO slack_bot_channels (team_id, channel_id, name, bot_user_id, created_at, updated_at)          VALUES ($1, $2, 'general', 'U00000001', now(), now())",
    )
    .bind(&home_team)
    .bind(format!("C{}", fixture.unique))
    .execute(&fixture.pool)
    .await
    .unwrap();

    // 1. User starts on Slack before ever logging into Console.
    let slack_fid = format!(
        "slack-user-{}-{}",
        home_team.to_lowercase(),
        slack_user.to_lowercase()
    );
    let (slack_view, was_new) = upsert_principal(
        &fixture.pool,
        &slack_fid,
        &PrincipalWrite {
            kind: Some(Some("user".to_owned())),
            name: Some(Some("Slack DM @Grace".to_owned())),
            slack_team_id: Some(Some(home_team.clone())),
            slack_user_id: Some(Some(slack_user.clone())),
            slack_email: Some(Some(email.clone())),
            ..PrincipalWrite::default()
        },
        fixture.user_id,
    )
    .await
    .unwrap();
    assert!(was_new);
    let auto_user_id = slack_view
        .row
        .console_user_id
        .expect("auto-provisioned user");

    // 2. Later, the user signs into Console via Google SSO with the same email.
    let sso_user = link_or_provision_user(
        &fixture.pool,
        "google",
        &SsoIdentity {
            subject: format!("google-sub-{}", fixture.unique),
            email: Some(email.clone()),
            email_verified: true,
            name: Some("Grace Hopper".to_owned()),
            team_id: None,
        },
        false,
    )
    .await
    .unwrap();
    assert_eq!(sso_user.id, auto_user_id);

    let principal_ids: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM principals WHERE console_user_id = $1")
            .bind(sso_user.id)
            .fetch_all(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(principal_ids, vec![slack_view.row.id]);

    sqlx::query("DELETE FROM user_identities WHERE user_id = $1")
        .bind(sso_user.id)
        .execute(&fixture.pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM slack_bot_channels WHERE team_id = $1")
        .bind(&home_team)
        .execute(&fixture.pool)
        .await
        .unwrap();
    fixture.cleanup(&[slack_view.row.id]).await;
    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(sso_user.id)
        .execute(&fixture.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn slack_sso_merges_preapproved_slack_principal_with_console_principal() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let home_team = format!(
        "T{:08}",
        (fixture.user_id.unsigned_abs() % 80_000_000) + 12_000_000
    );
    let slack_user = format!(
        "U{:08}",
        (fixture.user_id.unsigned_abs() % 80_000_000) + 12_000_000
    );
    let email = format!("provisioner-{}@example.com", fixture.unique);
    sqlx::query(
        "INSERT INTO slack_bot_channels (team_id, channel_id, name, bot_user_id, created_at, updated_at)          VALUES ($1, $2, 'general', 'U00000001', now(), now())",
    )
    .bind(&home_team)
    .bind(format!("C{}", fixture.unique))
    .execute(&fixture.pool)
    .await
    .unwrap();

    // 1. Slack DM creates the 1:1 user principal and records user_identities (email_verified = false).
    let (slack_view, _) = upsert_principal(
        &fixture.pool,
        &format!(
            "user-{}-{}",
            home_team.to_lowercase(),
            slack_user.to_lowercase()
        ),
        &PrincipalWrite {
            kind: Some(Some("user".to_owned())),
            name: Some(Some("Ada".to_owned())),
            slack_team_id: Some(Some(home_team.clone())),
            slack_user_id: Some(Some(slack_user.clone())),
            slack_email: Some(Some(email.clone())),
            ..PrincipalWrite::default()
        },
        fixture.user_id,
    )
    .await
    .unwrap();
    assert_eq!(slack_view.row.console_user_id, Some(fixture.user_id));

    // 2. User later signs into Console with Slack SSO -> upgrades email_verified = true
    //    on the same user_identities row and stays on the single user principal.
    let sso_user = link_or_provision_user(
        &fixture.pool,
        "slack",
        &SsoIdentity {
            subject: slack_user.clone(),
            email: Some(email),
            email_verified: true,
            name: Some("Ada".to_owned()),
            team_id: Some(home_team.clone()),
        },
        false,
    )
    .await
    .unwrap();
    assert_eq!(sso_user.id, fixture.user_id);

    let verified: bool = sqlx::query_scalar(
        "SELECT email_verified FROM user_identities WHERE user_id = $1 AND provider = 'slack' AND subject = $2",
    )
    .bind(fixture.user_id)
    .bind(&slack_user)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert!(verified);

    let principal_ids: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM principals WHERE console_user_id = $1")
            .bind(fixture.user_id)
            .fetch_all(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(principal_ids, vec![slack_view.row.id]);

    sqlx::query("DELETE FROM user_identities WHERE user_id = $1")
        .bind(fixture.user_id)
        .execute(&fixture.pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM slack_bot_channels WHERE team_id = $1")
        .bind(&home_team)
        .execute(&fixture.pool)
        .await
        .unwrap();
    fixture.cleanup(&[slack_view.row.id]).await;
}
