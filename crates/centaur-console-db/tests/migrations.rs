//! Console schema migration and bootstrap, each against a scratch database.
//!
//! Set `CONSOLE_DB_TEST_DATABASE_URL` to any database on a server where that
//! role may create databases. Each test creates and drops its own.

use centaur_console_db::{
    Bootstrap, InitialAdmin, SYSTEM_USER_EMAIL, SetupError, bootstrap_initial_admin, migrate,
    rails_versions, system_user_id,
};
use sqlx::{
    Connection, Executor, PgConnection, PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};

mod common;

const BASELINE: &str = include_str!("../migrations/0001_baseline.sql");

/// A database created for one test and dropped with it.
struct Scratch {
    server: PgConnectOptions,
    name: String,
    pool: PgPool,
}

impl Scratch {
    async fn new() -> Option<Self> {
        let pool = common::database().await?;
        let server = pool.connect_options().as_ref().clone();
        let name = format!("console_migrate_{:016x}", rand::random::<u64>());
        let mut admin = PgConnection::connect_with(&server).await.unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "CREATE DATABASE {name} TEMPLATE template0"
        )))
        .execute(&mut admin)
        .await
        .unwrap();
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect_with(server.clone().database(&name))
            .await
            .unwrap();
        Some(Self { server, name, pool })
    }

    /// The schema exactly as the retired Rails Console left it: the baseline,
    /// without sqlx's table.
    async fn load_rails_schema(&self) {
        self.pool.execute(BASELINE).await.unwrap();
    }

    async fn drop(self) {
        self.pool.close().await;
        let mut admin = PgConnection::connect_with(&self.server).await.unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE {} WITH (FORCE)",
            self.name
        )))
        .execute(&mut admin)
        .await
        .unwrap();
    }
}

async fn baseline_recorded(pool: &PgPool) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM _sqlx_migrations WHERE version = 1)")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn migrates_an_empty_database() {
    let Some(db) = Scratch::new().await else {
        return;
    };
    migrate(&db.pool).await.unwrap();
    assert!(baseline_recorded(&db.pool).await);
    // The retired Rails Console's bookkeeping says it is current, so a rollback
    // to a chart that runs `db:prepare` migrates nothing rather than loading the
    // schema dump.
    let recorded: i64 = sqlx::query_scalar("SELECT count(*) FROM schema_migrations")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(recorded, rails_versions().len() as i64);
    migrate(&db.pool).await.unwrap();
    db.drop().await;
}

#[tokio::test]
async fn adopts_a_schema_rails_migrated() {
    let Some(db) = Scratch::new().await else {
        return;
    };
    db.load_rails_schema().await;
    sqlx::query(
        "INSERT INTO users (email, status, created_at, updated_at) \
         VALUES ('existing@example.com', 'active', now(), now())",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    migrate(&db.pool).await.unwrap();
    assert!(baseline_recorded(&db.pool).await);
    let users: i64 = sqlx::query_scalar("SELECT count(*) FROM users")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(users, 1);
    db.drop().await;
}

#[tokio::test]
async fn refuses_a_schema_rails_left_behind() {
    let Some(db) = Scratch::new().await else {
        return;
    };
    db.load_rails_schema().await;
    let last = rails_versions().into_iter().next_back().unwrap();
    sqlx::query("DELETE FROM schema_migrations WHERE version = $1")
        .bind(last)
        .execute(&db.pool)
        .await
        .unwrap();
    let error = migrate(&db.pool).await.unwrap_err();
    assert!(
        matches!(&error, SetupError::Schema(message) if message.contains(last)),
        "{error}"
    );
    db.drop().await;
}

#[tokio::test]
async fn refuses_rails_migrations_the_baseline_lacks() {
    let Some(db) = Scratch::new().await else {
        return;
    };
    db.load_rails_schema().await;
    sqlx::query("INSERT INTO schema_migrations (version) VALUES ('29991231000000')")
        .execute(&db.pool)
        .await
        .unwrap();
    let error = migrate(&db.pool).await.unwrap_err();
    assert!(
        matches!(&error, SetupError::Schema(message) if message.contains("29991231000000")),
        "{error}"
    );
    db.drop().await;
}

#[tokio::test]
async fn refuses_tables_without_history() {
    let Some(db) = Scratch::new().await else {
        return;
    };
    db.pool
        .execute("CREATE TABLE users (id bigint)")
        .await
        .unwrap();
    assert!(matches!(
        migrate(&db.pool).await.unwrap_err(),
        SetupError::Schema(_)
    ));
    db.drop().await;
}

#[tokio::test]
async fn concurrent_migrations_apply_once() {
    let Some(db) = Scratch::new().await else {
        return;
    };
    db.load_rails_schema().await;
    let (first, second) = tokio::join!(migrate(&db.pool), migrate(&db.pool));
    first.unwrap();
    second.unwrap();
    assert!(baseline_recorded(&db.pool).await);
    db.drop().await;
}

fn admin() -> InitialAdmin {
    InitialAdmin {
        email: " Admin@Example.com ".to_owned(),
        password: "correct horse battery".to_owned(),
    }
}

#[tokio::test]
async fn bootstraps_the_initial_admin_once() {
    let Some(db) = Scratch::new().await else {
        return;
    };
    migrate(&db.pool).await.unwrap();
    let Bootstrap::Created { user_id } = bootstrap_initial_admin(&db.pool, &admin()).await.unwrap()
    else {
        panic!("expected a new admin");
    };
    let (email, status, is_admin, digest): (String, String, bool, String) =
        sqlx::query_as("SELECT email, status, admin, password_digest FROM users WHERE id = $1")
            .bind(user_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(email, "admin@example.com");
    assert_eq!(status, "active");
    assert!(is_admin);
    assert!(digest.starts_with("$2a$"));
    assert!(bcrypt::verify("correct horse battery", &digest).unwrap());
    // Operators create API keys from the Console; the bootstrap makes none.
    let keys: i64 = sqlx::query_scalar("SELECT count(*) FROM api_keys")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(keys, 0);
    let (assign_by_default, labels): (bool, serde_json::Value) =
        sqlx::query_as("SELECT assign_by_default, labels FROM roles WHERE foreign_id = 'infra'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(assign_by_default);
    assert_eq!(labels, serde_json::json!({"managed-by": "centaur"}));

    assert_eq!(
        bootstrap_initial_admin(&db.pool, &admin()).await.unwrap(),
        Bootstrap::Existing
    );
    db.drop().await;
}

#[tokio::test]
async fn bootstrap_rejects_unusable_settings() {
    let Some(db) = Scratch::new().await else {
        return;
    };
    migrate(&db.pool).await.unwrap();
    let mut short = admin();
    short.password = "short".to_owned();
    let mut bad_email = admin();
    bad_email.email = "not an email".to_owned();
    let mut no_password = admin();
    no_password.password.clear();
    for settings in [short, bad_email, no_password] {
        assert!(matches!(
            bootstrap_initial_admin(&db.pool, &settings).await,
            Err(SetupError::Bootstrap(_))
        ));
    }
    let users: i64 = sqlx::query_scalar("SELECT count(*) FROM users")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(users, 0);
    db.drop().await;
}

#[tokio::test]
async fn the_system_user_is_created_once_and_does_not_block_bootstrap() {
    let Some(db) = Scratch::new().await else {
        return;
    };
    migrate(&db.pool).await.unwrap();
    let (first, second) = tokio::join!(system_user_id(&db.pool), system_user_id(&db.pool));
    let id = first.unwrap();
    assert_eq!(second.unwrap(), id);
    let seq_before: i64 = sqlx::query_scalar("SELECT last_value FROM users_id_seq")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    for _ in 0..5 {
        assert_eq!(system_user_id(&db.pool).await.unwrap(), id);
    }
    let seq_after: i64 = sqlx::query_scalar("SELECT last_value FROM users_id_seq")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(seq_after, seq_before);
    let (email, status, is_admin, digest): (String, String, bool, Option<String>) =
        sqlx::query_as("SELECT email, status, admin, password_digest FROM users WHERE id = $1")
            .bind(id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(email, SYSTEM_USER_EMAIL);
    assert_eq!(status, "active");
    assert!(!is_admin);
    assert_eq!(digest, None);

    // The system user is not an operator: the initial admin is still created,
    // and cannot take the reserved email.
    let mut reserved = admin();
    reserved.email = SYSTEM_USER_EMAIL.to_uppercase();
    assert!(matches!(
        bootstrap_initial_admin(&db.pool, &reserved).await,
        Err(SetupError::Bootstrap(_))
    ));
    assert!(matches!(
        bootstrap_initial_admin(&db.pool, &admin()).await.unwrap(),
        Bootstrap::Created { .. }
    ));

    // A system user that somehow got a password is refused, not written as.
    sqlx::query("UPDATE users SET password_digest = 'x' WHERE id = $1")
        .bind(id)
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(system_user_id(&db.pool).await.is_err());
    db.drop().await;
}

#[tokio::test]
async fn migration_0013_unifies_console_user_and_slack_dm_principals() {
    let Some(db) = Scratch::new().await else {
        return;
    };
    // Apply migrations 0001..=0012 manually so we can seed pre-0013 data.
    for sql in [
        include_str!("../migrations/0001_baseline.sql"),
        include_str!("../migrations/0002_system_settings_system_prompt.sql"),
        include_str!("../migrations/0003_bots.sql"),
        include_str!("../migrations/0004_skills_listed_in_prompt.sql"),
        include_str!("../migrations/0005_bots_model_thinking.sql"),
        include_str!("../migrations/0006_skill_readers.sql"),
        include_str!("../migrations/0007_scheduled_task_agent_overrides.sql"),
        include_str!("../migrations/0008_optional_slack_and_principal_default_bot.sql"),
        include_str!("../migrations/0009_bot_editors.sql"),
        include_str!("../migrations/0010_sync_config_cache_triggers.sql"),
        include_str!("../migrations/0011_system_settings_model_routing.sql"),
        include_str!("../migrations/0012_broker_credential_private_key.sql"),
    ] {
        sqlx::raw_sql(sql).execute(&db.pool).await.unwrap();
    }

    // Seed home Slack team.
    sqlx::query(
        "INSERT INTO slack_bot_channels (team_id, channel_id, name, bot_user_id, created_at, updated_at)          VALUES ('THOME0001', 'CHOME0001', 'general', 'UBOT00001', now(), now())",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    // Seed Alice (has BOTH a console_user and a slack_dm principal).
    let alice_id: i64 = sqlx::query_scalar(
        "INSERT INTO users (email, name, status, admin, created_at, updated_at)          VALUES ('alice@example.com', 'Alice', 'active', true, now(), now()) RETURNING id",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let alice_slack_p: i64 = sqlx::query_scalar(
        "INSERT INTO principals (foreign_id, name, kind, slack_team_id, slack_user_id, slack_email, console_user_id, created_by_id, created_at, updated_at)          VALUES ('slack-user-thome0001-ualice001', 'Slack DM @Alice', 'slack_dm', 'THOME0001', 'UALICE001', 'alice@example.com', $1, $1, now(), now()) RETURNING id",
    )
    .bind(alice_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let alice_console_p: i64 = sqlx::query_scalar(
        "INSERT INTO principals (foreign_id, name, kind, console_user_id, created_by_id, created_at, updated_at)          VALUES ('console-user-alice', 'Alice', 'console_user', $1, $1, now(), now()) RETURNING id",
    )
    .bind(alice_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let role_slack: i64 = sqlx::query_scalar(
        "INSERT INTO roles (foreign_id, name, created_by_id, created_at, updated_at)          VALUES ('role-slack', 'Slack Role', $1, now(), now()) RETURNING id",
    )
    .bind(alice_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let role_mcp: i64 = sqlx::query_scalar(
        "INSERT INTO roles (foreign_id, name, created_by_id, created_at, updated_at)          VALUES ('role-mcp', 'MCP Role', $1, now(), now()) RETURNING id",
    )
    .bind(alice_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO principal_roles (principal_id, role_id, created_at, updated_at)          VALUES ($1, $2, now(), now()), ($3, $4, now(), now())",
    )
    .bind(alice_slack_p)
    .bind(role_slack)
    .bind(alice_console_p)
    .bind(role_mcp)
    .execute(&db.pool)
    .await
    .unwrap();

    // Seed Bob (Slack-only home-team user, never logged into Console).
    let bob_p: i64 = sqlx::query_scalar(
        "INSERT INTO principals (foreign_id, name, kind, slack_team_id, slack_user_id, slack_email, created_by_id, created_at, updated_at)          VALUES ('slack-user-thome0001-ubob00001', 'Slack DM @Bob', 'slack_dm', 'THOME0001', 'UBOB00001', 'bob@example.com', $1, now(), now()) RETURNING id",
    )
    .bind(alice_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();

    // Seed Eve (external Slack Connect user who had console_user_id linked before 0013).
    let eve_p: i64 = sqlx::query_scalar(
        "INSERT INTO principals (foreign_id, name, kind, slack_team_id, slack_user_id, slack_email, console_user_id, created_by_id, created_at, updated_at)          VALUES ('slack-user-text00001-ueve00001', 'Slack DM @Eve', 'slack_dm', 'TEXT00001', 'UEVE00001', 'alice@example.com', $1, $1, now(), now()) RETURNING id",
    )
    .bind(alice_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();

    // Seed USLACKBOT with non-cascading dependent rows (principal_roles + slack_channel_permissions).
    let slackbot_p: i64 = sqlx::query_scalar(
        "INSERT INTO principals (foreign_id, name, kind, slack_team_id, slack_user_id, created_by_id, created_at, updated_at)          VALUES ('slack-user-thome0001-uslackbot', 'Slackbot', 'slack_dm', 'THOME0001', 'USLACKBOT', $1, now(), now()) RETURNING id",
    )
    .bind(alice_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO principal_roles (principal_id, role_id, created_at, updated_at) VALUES ($1, $2, now(), now())",
    )
    .bind(slackbot_p)
    .bind(role_slack)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO slack_channel_permissions (principal_id, channel_id, upload_enabled, download_enabled, history_enabled, created_at, updated_at) VALUES ($1, 'CHOME0001', true, true, true, now(), now())",
    )
    .bind(slackbot_p)
    .execute(&db.pool)
    .await
    .unwrap();

    // Apply migration 0013.
    sqlx::raw_sql(include_str!("../migrations/0013_unify_user_principals.sql"))
        .execute(&db.pool)
        .await
        .unwrap();

    // Alice's pair merged into alice_slack_p with kind = 'user' and both roles.
    let alice_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM principals WHERE id = $1)")
            .bind(alice_console_p)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(!alice_exists);
    let (alice_kind, alice_uid, alice_fid): (String, Option<i64>, Option<String>) =
        sqlx::query_as("SELECT kind, console_user_id, foreign_id FROM principals WHERE id = $1")
            .bind(alice_slack_p)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(alice_kind, "user");
    assert_eq!(alice_uid, Some(alice_id));
    assert_eq!(alice_fid, None);
    let alice_roles: Vec<i64> = sqlx::query_scalar(
        "SELECT role_id FROM principal_roles WHERE principal_id = $1 ORDER BY role_id",
    )
    .bind(alice_slack_p)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(alice_roles, vec![role_slack, role_mcp]);

    // Bob was backfilled into users + user_identities and linked to bob_p.
    let (bob_kind, bob_uid): (String, Option<i64>) =
        sqlx::query_as("SELECT kind, console_user_id FROM principals WHERE id = $1")
            .bind(bob_p)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(bob_kind, "user");
    let bob_uid = bob_uid.expect("Bob should have an auto-created users row");
    let (bob_email, bob_name, bob_status, bob_admin): (String, Option<String>, String, bool) =
        sqlx::query_as("SELECT email, name, status, admin FROM users WHERE id = $1")
            .bind(bob_uid)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(bob_email, "bob@example.com");
    assert_eq!(bob_name.as_deref(), Some("Bob"));
    assert_eq!(bob_status, "active");
    assert!(!bob_admin);
    // Migration records Bob's Slack identity in user_identities with email_verified = false
    // (single source of truth) and clears slack_user_id on principals.
    let bob_identity: (String, Option<String>, bool) = sqlx::query_as(
        "SELECT subject, team_id, email_verified FROM user_identities WHERE user_id = $1 AND provider = 'slack'",
    )
    .bind(bob_uid)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        bob_identity,
        ("UBOB00001".to_owned(), Some("THOME0001".to_owned()), false)
    );

    // Eve (external Slack Connect) was unlinked from Alice and downgraded to external_slack_user.
    let (eve_kind, eve_uid): (String, Option<i64>) =
        sqlx::query_as("SELECT kind, console_user_id FROM principals WHERE id = $1")
            .bind(eve_p)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(eve_kind, "external_slack_user");
    assert_eq!(eve_uid, None);

    // USLACKBOT and its dependent rows were cleanly deleted.
    let slackbot_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM principals WHERE id = $1)")
            .bind(slackbot_p)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(!slackbot_exists);

    db.drop().await;
}
