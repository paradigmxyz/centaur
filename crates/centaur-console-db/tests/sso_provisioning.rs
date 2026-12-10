//! DB-backed tests for SSO user provisioning and admin promotion.
//!
//! Set `CONSOLE_DB_TEST_DATABASE_URL` to a database migrated with
//! `cargo run -p centaur-console-db --example migrate -- <url>`.

use centaur_console_db::{
    ConsoleUserStatus,
    areas::auth_pages::{SsoIdentity, link_or_provision_user},
};

mod common;

use common::database;

fn unique_id() -> String {
    format!("{:032x}", rand::random::<u128>())
}

#[tokio::test]
async fn promote_admin_grants_admin_to_new_and_existing_active_users_without_demoting_or_reenabling()
 {
    let Some(pool) = database().await else {
        return;
    };
    let tag = unique_id();

    // 1. New user with promote_admin=true becomes an active admin.
    let new_admin_identity = SsoIdentity {
        subject: format!("sub-new-admin-{tag}"),
        email: Some(format!("new-admin-{tag}@example.com")),
        email_verified: true,
        name: Some("New Admin".to_owned()),
        team_id: None,
        groups: vec!["console-admins".to_owned()],
    };
    let created = link_or_provision_user(&pool, "okta", &new_admin_identity, false, true)
        .await
        .expect("provision new admin");
    assert_eq!(created.status, ConsoleUserStatus::Active);
    assert!(created.admin);

    // 2. Returning admin with promote_admin=false is never demoted.
    let returning = link_or_provision_user(&pool, "okta", &new_admin_identity, false, false)
        .await
        .expect("returning admin");
    assert_eq!(returning.id, created.id);
    assert!(returning.admin);

    // 3. Existing non-admin user is promoted on Okta sign-in when promote_admin=true.
    let operator_identity = SsoIdentity {
        subject: format!("sub-operator-{tag}"),
        email: Some(format!("operator-{tag}@example.com")),
        email_verified: true,
        name: Some("Operator".to_owned()),
        team_id: None,
        groups: Vec::new(),
    };
    let operator = link_or_provision_user(&pool, "okta", &operator_identity, false, false)
        .await
        .expect("provision operator");
    assert_eq!(operator.status, ConsoleUserStatus::Active);
    assert!(!operator.admin);

    // bootstrap_admin alone does not retroactively promote an existing non-admin.
    let still_operator = link_or_provision_user(&pool, "okta", &operator_identity, true, false)
        .await
        .expect("bootstrap_admin does not promote existing operator");
    assert_eq!(still_operator.id, operator.id);
    assert!(!still_operator.admin);

    let promoted = link_or_provision_user(&pool, "okta", &operator_identity, false, true)
        .await
        .expect("promote existing operator");
    assert_eq!(promoted.id, operator.id);
    assert_eq!(promoted.status, ConsoleUserStatus::Active);
    assert!(promoted.admin);

    // 4. Disabled user is neither re-enabled nor promoted.
    let disabled_email = format!("disabled-{tag}@example.com");
    sqlx::query(
        "INSERT INTO users (email, admin, status, created_at, updated_at) \
         VALUES ($1, false, 'disabled', now(), now())",
    )
    .bind(&disabled_email)
    .execute(&pool)
    .await
    .expect("seed disabled user");

    let disabled_identity = SsoIdentity {
        subject: format!("sub-disabled-{tag}"),
        email: Some(disabled_email),
        email_verified: true,
        name: Some("Disabled User".to_owned()),
        team_id: None,
        groups: vec!["console-admins".to_owned()],
    };
    let disabled = link_or_provision_user(&pool, "okta", &disabled_identity, false, true)
        .await
        .expect("link disabled user");
    assert_eq!(disabled.status, ConsoleUserStatus::Disabled);
    assert!(!disabled.admin);
}
