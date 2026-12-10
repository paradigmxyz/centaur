//! Linked-requester resolution against a Postgres database holding Console's
//! schema: which Console user, if any, linked a provider account.
//!
//! Set `CONSOLE_DB_TEST_DATABASE_URL` to a database migrated with
//! `cargo run -p centaur-console-db --example migrate -- <url>`. Every test
//! uses its own provider subject and removes the rows it created.

use centaur_console_db::Error;
use centaur_console_db::linked_requester::{
    LinkedRequesterAttribution, find_linked_requester, linked_requester_attribution,
    resolve_linked_requester,
};
use sqlx::PgPool;

mod common;

use common::database;

struct Fixture {
    pool: PgPool,
    unique: String,
    subject: String,
}

impl Fixture {
    async fn new() -> Option<Self> {
        let pool = database().await?;
        let unique = format!("{:016x}", rand::random::<u64>());
        Some(Self {
            pool,
            subject: format!("lin-user-{unique}"),
            unique,
        })
    }

    async fn user(&self, label: &str, status: &str) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO users (email, name, admin, status, created_at, updated_at) \
             VALUES ($1, $2, false, $3, now(), now()) RETURNING id",
        )
        .bind(format!("linked-{label}-{}@example.com", self.unique))
        .bind(format!("Linked {label} {}", self.unique))
        .bind(status)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn app(
        &self,
        label: &str,
        provider: &str,
        owner: i64,
        (enabled, shared, owner_only): (bool, bool, bool),
    ) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO oauth_apps (slug, provider, client_id, enabled, shared, owner_only, \
                                     created_by_id, created_at, updated_at) \
             VALUES ($1, $2, 'client', $3, $4, $5, $6, now(), now()) RETURNING id",
        )
        .bind(format!("linked-{label}-{}", self.unique))
        .bind(provider)
        .bind(enabled)
        .bind(shared)
        .bind(owner_only)
        .bind(owner)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    /// An ordinary enabled, per-person Linear app.
    async fn linear_app(&self, label: &str, owner: i64) -> i64 {
        self.app(label, "linear", owner, (true, false, false)).await
    }

    async fn credential(&self, app: i64, user: i64, subject: &str, dead: bool) {
        sqlx::query(
            "INSERT INTO broker_credentials (oauth_app_id, created_by_id, provider_subject, dead, \
                                             token_endpoint, created_at, updated_at) \
             VALUES ($1, $2, $3, $4, 'https://example.invalid/token', now(), now())",
        )
        .bind(app)
        .bind(user)
        .bind(subject)
        .bind(dead)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    /// A GitHub credential carrying the `github_login` label the GitHub
    /// consent flow stores.
    async fn github_credential(&self, app: i64, user: i64, login: &str, dead: bool) {
        sqlx::query(
            "INSERT INTO broker_credentials (oauth_app_id, created_by_id, provider_subject, dead, \
                                             labels, token_endpoint, created_at, updated_at) \
             VALUES ($1, $2, $3, $4, jsonb_build_object('github_login', $5::text), \
                     'https://example.invalid/token', now(), now())",
        )
        .bind(app)
        .bind(user)
        .bind(format!("gh-{login}-{}", self.unique))
        .bind(dead)
        .bind(login)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    async fn attribution(&self) -> Option<LinkedRequesterAttribution> {
        linked_requester_attribution(&self.pool, "linear", &self.subject)
            .await
            .expect("attribution lookup")
    }

    async fn resolved_email(&self) -> Option<String> {
        find_linked_requester(&self.pool, "linear", &self.subject)
            .await
            .expect("lookup")
            .map(|user| user.email)
    }

    /// Removes the users, apps, credentials, and provisioned principals this
    /// test created.
    async fn cleanup(&self) {
        let like = format!("%{}%", self.unique);
        for statement in [
            "DELETE FROM principal_roles WHERE principal_id IN \
             (SELECT p.id FROM principals p JOIN users u ON u.id = p.console_user_id \
              WHERE u.email LIKE $1)",
            "DELETE FROM principals WHERE console_user_id IN \
             (SELECT id FROM users WHERE email LIKE $1)",
            "DELETE FROM broker_credentials WHERE oauth_app_id IN \
             (SELECT id FROM oauth_apps WHERE slug LIKE $1)",
            "DELETE FROM oauth_apps WHERE slug LIKE $1",
            // The `user-mcp` role keeps `created_by_id` pointing at the first
            // user provisioned in the database, so that user stays.
            "DELETE FROM users WHERE email LIKE $1 \
             AND NOT EXISTS (SELECT 1 FROM roles WHERE roles.created_by_id = users.id)",
        ] {
            sqlx::query(statement)
                .bind(&like)
                .execute(&self.pool)
                .await
                .unwrap();
        }
    }
}

#[tokio::test]
async fn one_active_user_who_linked_the_account_resolves() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let ada = fixture.user("ada", "active").await;
    let app = fixture.linear_app("main", ada).await;
    fixture.credential(app, ada, &fixture.subject, false).await;

    let user = find_linked_requester(&fixture.pool, "linear", &fixture.subject)
        .await
        .unwrap()
        .expect("the linked user resolves");
    assert_eq!(user.id, ada);
    // The subject is trimmed, as the HTTP route did.
    assert_eq!(
        find_linked_requester(&fixture.pool, "linear", &format!("  {}\n", fixture.subject))
            .await
            .unwrap()
            .map(|user| user.id),
        Some(ada)
    );

    let principal = resolve_linked_requester(&fixture.pool, "linear", &fixture.subject)
        .await
        .unwrap()
        .expect("the linked user's principal is provisioned");
    assert_eq!(
        principal.foreign_id,
        centaur_console_db::areas::auth_pages::console_user_foreign_id(&user.email)
    );
    let console_user_id: Option<i64> =
        sqlx::query_scalar("SELECT console_user_id FROM principals WHERE id = $1")
            .bind(principal.id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(console_user_id, Some(ada));
    // A second resolution finds the same principal rather than creating one.
    let again = resolve_linked_requester(&fixture.pool, "linear", &fixture.subject)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(again, principal);
    fixture.cleanup().await;
}

#[tokio::test]
async fn an_unlinked_subject_resolves_to_nobody() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let ada = fixture.user("ada", "active").await;
    let app = fixture.linear_app("main", ada).await;
    fixture
        .credential(app, ada, "someone-else-entirely", false)
        .await;

    assert_eq!(fixture.resolved_email().await, None);
    assert_eq!(
        resolve_linked_requester(&fixture.pool, "linear", &fixture.subject)
            .await
            .unwrap(),
        None
    );
    fixture.cleanup().await;
}

#[tokio::test]
async fn the_same_account_linked_by_two_active_users_resolves_to_nobody() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let ada = fixture.user("ada", "active").await;
    let grace = fixture.user("grace", "active").await;
    let first = fixture.linear_app("first", ada).await;
    let second = fixture.linear_app("second", ada).await;
    fixture
        .credential(first, ada, &fixture.subject, false)
        .await;
    fixture
        .credential(second, grace, &fixture.subject, false)
        .await;

    assert_eq!(fixture.resolved_email().await, None);
    assert_eq!(
        resolve_linked_requester(&fixture.pool, "linear", &fixture.subject)
            .await
            .unwrap(),
        None,
        "an ambiguous link must not provision or resolve anyone"
    );
    fixture.cleanup().await;
}

#[tokio::test]
async fn one_user_linking_the_account_through_two_apps_still_resolves() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let ada = fixture.user("ada", "active").await;
    let first = fixture.linear_app("first", ada).await;
    let second = fixture.linear_app("second", ada).await;
    fixture
        .credential(first, ada, &fixture.subject, false)
        .await;
    fixture
        .credential(second, ada, &fixture.subject, false)
        .await;

    assert_eq!(
        find_linked_requester(&fixture.pool, "linear", &fixture.subject)
            .await
            .unwrap()
            .map(|user| user.id),
        Some(ada)
    );
    fixture.cleanup().await;
}

#[tokio::test]
async fn a_dead_credential_does_not_link() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let ada = fixture.user("ada", "active").await;
    let app = fixture.linear_app("main", ada).await;
    fixture.credential(app, ada, &fixture.subject, true).await;

    assert_eq!(fixture.resolved_email().await, None);
    fixture.cleanup().await;
}

#[tokio::test]
async fn a_dead_duplicate_does_not_make_a_live_link_ambiguous() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let ada = fixture.user("ada", "active").await;
    let grace = fixture.user("grace", "active").await;
    let first = fixture.linear_app("first", ada).await;
    let second = fixture.linear_app("second", ada).await;
    fixture
        .credential(first, ada, &fixture.subject, false)
        .await;
    fixture
        .credential(second, grace, &fixture.subject, true)
        .await;

    assert_eq!(
        find_linked_requester(&fixture.pool, "linear", &fixture.subject)
            .await
            .unwrap()
            .map(|user| user.id),
        Some(ada)
    );
    fixture.cleanup().await;
}

#[tokio::test]
async fn shared_owner_only_disabled_and_other_provider_apps_do_not_link() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let ada = fixture.user("ada", "active").await;
    for (label, provider, flags) in [
        ("shared", "linear", (true, true, false)),
        ("owner-only", "linear", (true, false, true)),
        ("disabled", "linear", (false, false, false)),
        ("github", "github", (true, false, false)),
    ] {
        let app = fixture.app(label, provider, ada, flags).await;
        fixture.credential(app, ada, &fixture.subject, false).await;
        assert_eq!(
            fixture.resolved_email().await,
            None,
            "{label} must not link the account"
        );
        sqlx::query("DELETE FROM broker_credentials WHERE oauth_app_id = $1")
            .bind(app)
            .execute(&fixture.pool)
            .await
            .unwrap();
    }
    fixture.cleanup().await;
}

#[tokio::test]
async fn only_active_users_link_and_an_inactive_duplicate_is_ignored() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let ada = fixture.user("ada", "active").await;
    let pending = fixture.user("pending", "pending").await;
    let disabled = fixture.user("disabled", "disabled").await;
    let first = fixture.linear_app("first", ada).await;
    let second = fixture.linear_app("second", ada).await;
    let third = fixture.linear_app("third", ada).await;

    fixture
        .credential(first, disabled, &fixture.subject, false)
        .await;
    assert_eq!(fixture.resolved_email().await, None, "disabled user");
    fixture
        .credential(second, pending, &fixture.subject, false)
        .await;
    assert_eq!(fixture.resolved_email().await, None, "pending user");
    fixture
        .credential(third, ada, &fixture.subject, false)
        .await;
    assert_eq!(
        find_linked_requester(&fixture.pool, "linear", &fixture.subject)
            .await
            .unwrap()
            .map(|user| user.id),
        Some(ada),
        "inactive users do not make an active link ambiguous"
    );
    fixture.cleanup().await;
}

#[tokio::test]
async fn the_subject_is_never_matched_by_email() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let ada = fixture.user("ada", "active").await;
    let app = fixture.linear_app("main", ada).await;
    sqlx::query(
        "INSERT INTO broker_credentials (oauth_app_id, created_by_id, provider_subject, \
                                         provider_email, token_endpoint, created_at, updated_at) \
         VALUES ($1, $2, 'different-subject', $3, 'https://example.invalid/token', now(), now())",
    )
    .bind(app)
    .bind(ada)
    .bind(format!("{}@example.com", fixture.subject))
    .execute(&fixture.pool)
    .await
    .unwrap();

    // Neither the Linear-reported email nor the Console login email names the
    // account; only the stored provider subject does.
    assert_eq!(fixture.resolved_email().await, None);
    assert!(
        find_linked_requester(
            &fixture.pool,
            "linear",
            &format!("linked-ada-{}@example.com", fixture.unique)
        )
        .await
        .unwrap()
        .is_none()
    );
    fixture.cleanup().await;
}

#[tokio::test]
async fn unsupported_providers_and_blank_subjects_are_errors_not_unlinked() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let error = find_linked_requester(&fixture.pool, "github", &fixture.subject)
        .await
        .expect_err("only linear is supported");
    assert!(matches!(error, Error::InvalidData(_)), "{error:?}");
    let error = find_linked_requester(&fixture.pool, "linear", "  ")
        .await
        .expect_err("a blank subject is invalid");
    assert!(matches!(error, Error::InvalidData(_)), "{error:?}");
}

#[tokio::test]
async fn a_database_failure_surfaces_as_an_error() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    fixture.pool.close().await;

    let error = find_linked_requester(&fixture.pool, "linear", &fixture.subject)
        .await
        .expect_err("a closed pool is a failure, not an unlinked account");
    assert!(matches!(error, Error::Database(_)), "{error:?}");
    let error = resolve_linked_requester(&fixture.pool, "linear", &fixture.subject)
        .await
        .expect_err("the failure also surfaces from the provisioning wrapper");
    assert!(matches!(error, Error::Database(_)), "{error:?}");
}

#[tokio::test]
async fn attribution_credits_the_linked_user_and_their_github_login() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let ada = fixture.user("ada", "active").await;
    let linear = fixture.linear_app("main", ada).await;
    fixture
        .credential(linear, ada, &fixture.subject, false)
        .await;

    // Linked but without a GitHub connection: the name alone.
    assert_eq!(
        fixture.attribution().await,
        Some(LinkedRequesterAttribution {
            name: format!("Linked ada {}", fixture.unique),
            github_login: None,
        })
    );

    let github = fixture
        .app("github", "github", ada, (true, false, false))
        .await;
    fixture
        .github_credential(github, ada, "ada-gh", false)
        .await;
    assert_eq!(
        fixture.attribution().await.and_then(|a| a.github_login),
        Some("ada-gh".to_owned())
    );
    fixture.cleanup().await;
}

#[tokio::test]
async fn attribution_never_credits_a_user_by_email() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let ada = fixture.user("ada", "active").await;
    sqlx::query("UPDATE users SET name = NULL WHERE id = $1")
        .bind(ada)
        .execute(&fixture.pool)
        .await
        .unwrap();
    let linear = fixture.linear_app("main", ada).await;
    fixture
        .credential(linear, ada, &fixture.subject, false)
        .await;

    // No name and no GitHub login: nothing safe to credit them by.
    assert_eq!(fixture.attribution().await, None);

    // No name, but a verified GitHub login: credited by the login.
    let github = fixture
        .app("github", "github", ada, (true, false, false))
        .await;
    fixture
        .github_credential(github, ada, "ada-gh", false)
        .await;
    assert_eq!(
        fixture.attribution().await,
        Some(LinkedRequesterAttribution {
            name: "ada-gh".to_owned(),
            github_login: Some("ada-gh".to_owned()),
        })
    );
    fixture.cleanup().await;
}

#[tokio::test]
async fn attribution_never_guesses_a_github_login() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let ada = fixture.user("ada", "active").await;
    let other = fixture.user("other", "active").await;
    let linear = fixture.linear_app("main", ada).await;
    fixture
        .credential(linear, ada, &fixture.subject, false)
        .await;

    // Dead credentials, shared or disabled apps, and other users' connections
    // never name Ada's login.
    let github = fixture
        .app("github", "github", ada, (true, false, false))
        .await;
    let shared = fixture
        .app("github-shared", "github", ada, (true, true, false))
        .await;
    let disabled = fixture
        .app("github-off", "github", ada, (false, false, false))
        .await;
    fixture
        .github_credential(github, ada, "ada-dead", true)
        .await;
    fixture
        .github_credential(shared, ada, "org-bot", false)
        .await;
    fixture
        .github_credential(disabled, ada, "ada-off", false)
        .await;
    fixture
        .github_credential(github, other, "other-gh", false)
        .await;
    assert_eq!(
        fixture.attribution().await.and_then(|a| a.github_login),
        None
    );

    // Two different live logins are ambiguous.
    fixture
        .github_credential(github, ada, "ada-one", false)
        .await;
    fixture
        .github_credential(github, ada, "ada-two", false)
        .await;
    assert_eq!(
        fixture.attribution().await.and_then(|a| a.github_login),
        None
    );
    fixture.cleanup().await;
}

#[tokio::test]
async fn attribution_is_none_when_the_account_is_unlinked() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    assert_eq!(fixture.attribution().await, None);
    fixture.cleanup().await;
}
