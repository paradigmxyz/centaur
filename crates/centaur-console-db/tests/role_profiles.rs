//! DB-backed tests for role profiles, runtime bindings, and session behavior.
//!
//! Set `CONSOLE_DB_TEST_DATABASE_URL` to a database migrated with
//! `cargo run -p centaur-console-db --example migrate -- <url>`. Each test inserts uniquely named rows, so tests can
//! share one database and run in parallel.

use centaur_console_db::areas::automation::{
    SkillsTab, catalog_skill, editable_skill, list_sandbox_skills, list_skills, prompt_skills,
    role_linked_skill,
};
use centaur_console_db::areas::principals::{PrincipalError, delete_role_with_actor};
use centaur_console_db::areas::role_profiles::{
    ConsoleRoleWrite, RoleBindingWrite, RoleSkillDraft, add_role_binding, create_console_role,
    create_role_skill, link_role_skill, remove_role_binding, remove_role_skill, role_history,
    session_role_profile, show_console_role, show_role_skill, update_console_role,
    update_role_skill,
};
use centaur_console_db::model::{ConsoleModel, Principal, Role, Skill};
use serde_json::json;
use sqlx::PgPool;

mod common;

use common::database;

struct Fixture {
    pool: PgPool,
    unique: String,
}

impl Fixture {
    async fn new() -> Option<Self> {
        Some(Self {
            pool: database().await?,
            unique: format!("{:016x}", rand::random::<u64>()),
        })
    }

    fn email(&self, label: &str) -> String {
        format!("{label}-{}@example.com", self.unique)
    }

    async fn user(&self, label: &str) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO users (email, status, created_at, updated_at) \
             VALUES ($1, 'active', now(), now()) RETURNING id",
        )
        .bind(self.email(label))
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    /// The Console principal of `user`, as the Console provisions it.
    async fn console_principal(&self, user: i64) -> i64 {
        let user = centaur_console_db::find_console_user(&self.pool, user)
            .await
            .unwrap()
            .unwrap();
        centaur_console_db::areas::auth_pages::provision_user_principal(&self.pool, &user)
            .await
            .unwrap()
            .id
    }

    async fn slack_principal(
        &self,
        label: &str,
        kind: &str,
        user: &str,
        channel: Option<&str>,
        by: i64,
    ) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO principals (foreign_id, name, kind, slack_user_id, slack_team_id, \
                 slack_channel_id, labels, created_by_id, created_at, updated_at) \
             VALUES ($1, 'Slack', $2, NULLIF($3, ''), 'T0EXAMPLE1', $4, '{}', $5, now(), now()) \
             RETURNING id",
        )
        .bind(format!("{label}-{}", self.unique))
        .bind(kind)
        .bind(user)
        .bind(channel)
        .bind(by)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn skill(&self, label: &str, owner: i64, visibility: &str, content: &str) -> String {
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO skills (name, description, content, visibility, user_id, created_at, \
                 updated_at) VALUES ($1, $2, $3, $4, $5, now(), now()) RETURNING id",
        )
        .bind(format!("{label}-{}", self.unique))
        .bind(format!("Use {label}."))
        .bind(content)
        .bind(visibility)
        .bind(owner)
        .fetch_one(&self.pool)
        .await
        .unwrap();
        Skill::oid(id)
    }

    async fn role(&self, creator: i64, body: serde_json::Value) -> i64 {
        let write: ConsoleRoleWrite = serde_json::from_value(body).unwrap();
        let payload = create_console_role(&self.pool, &write, creator)
            .await
            .unwrap_or_else(|error| panic!("create role: {error:?}"));
        Role::decode_oid(&payload.role.role.id).unwrap()
    }
}

fn binding(body: serde_json::Value) -> RoleBindingWrite {
    serde_json::from_value(body).unwrap()
}

#[tokio::test]
async fn role_bindings_only_mutate_surface_principal_assignments() {
    let Some(fx) = Fixture::new().await else {
        return;
    };
    let admin = fx.user("admin").await;
    let own_principal = fx.console_principal(admin).await;
    let channel = format!("C{}", fx.unique[..10].to_uppercase());
    let surface = fx
        .slack_principal("channel", "slack_channel", "", Some(&channel), admin)
        .await;
    let dm = fx
        .slack_principal("dm", "slack_dm", "U0123456789", None, admin)
        .await;
    let role = fx.role(admin, json!({ "name": "Dispatch" })).await;

    let assignments: i64 =
        sqlx::query_scalar("SELECT count(*) FROM principal_roles WHERE role_id = $1")
            .bind(role)
            .fetch_one(&fx.pool)
            .await
            .unwrap();
    assert_eq!(assignments, 0);

    for body in [
        json!({}),
        json!({ "email": fx.email("admin") }),
        json!({ "slack_channel_id": channel, "principal_id": Principal::oid(surface) }),
        json!({ "slack_channel_id": "not-a-channel" }),
    ] {
        assert!(matches!(
            add_role_binding(&fx.pool, role, &binding(body), admin).await,
            Err(PrincipalError::Validation(_))
        ));
    }
    for id in [own_principal, dm] {
        let body = binding(json!({ "principal_id": Principal::oid(id) }));
        assert!(matches!(
            add_role_binding(&fx.pool, role, &body, admin).await,
            Err(PrincipalError::NotFound(_))
        ));
    }

    let channel_ref = binding(json!({ "slack_channel_id": channel }));
    assert!(
        add_role_binding(&fx.pool, role, &channel_ref, admin)
            .await
            .unwrap()
    );
    let explicit_ref = binding(json!({ "principal_id": Principal::oid(surface) }));
    assert!(
        !add_role_binding(&fx.pool, role, &explicit_ref, admin)
            .await
            .unwrap()
    );

    // Control can assign roles directly. Such assignments stay out of the
    // profile's binding operations.
    sqlx::query("INSERT INTO principal_roles (principal_id, role_id, created_at, updated_at) VALUES ($1, $2, now(), now())")
        .bind(dm).bind(role).execute(&fx.pool).await.unwrap();
    let profile = show_console_role(&fx.pool, role, None).await.unwrap();
    assert_eq!(profile.bindings.len(), 1);
    assert_eq!(profile.bindings[0].principal_id, Principal::oid(surface));
    assert!(
        remove_role_binding(&fx.pool, role, &Principal::oid(dm), admin)
            .await
            .is_err()
    );
    remove_role_binding(&fx.pool, role, &Principal::oid(surface), admin)
        .await
        .unwrap();

    // Binding an unseen Slack channel creates its canonical ingress principal.
    let fresh = format!("C{}", fx.unique[6..16].to_uppercase());
    add_role_binding(
        &fx.pool,
        role,
        &binding(json!({ "slack_channel_id": fresh.to_lowercase() })),
        admin,
    )
    .await
    .unwrap();
    let created: i64 = sqlx::query_scalar(
        "SELECT id FROM principals WHERE foreign_id = $1 AND kind = 'slack_channel' \
         AND slack_channel_id = $2",
    )
    .bind(format!("slack-channel-{}", fresh.to_lowercase()))
    .bind(&fresh)
    .fetch_one(&fx.pool)
    .await
    .unwrap();
    let profile = show_console_role(&fx.pool, role, None).await.unwrap();
    assert_eq!(profile.bindings.len(), 1);
    assert_eq!(profile.bindings[0].principal_id, Principal::oid(created));
    remove_role_binding(&fx.pool, role, &Principal::oid(created), admin)
        .await
        .unwrap();

    let history = role_history(&fx.pool, role, 50).await.unwrap();
    let actions: Vec<&str> = history.iter().map(|entry| entry.action.as_str()).collect();
    assert_eq!(
        actions,
        [
            "binding_removed",
            "binding_added",
            "binding_removed",
            "binding_added",
            "created"
        ]
    );
}

#[tokio::test]
async fn writes_are_validated_and_recorded_in_the_history() {
    let Some(fx) = Fixture::new().await else {
        return;
    };
    let creator = fx.user("creator").await;
    let other = fx.user("other").await;
    let shared = fx.skill("shared", other, "shared", "Shared text.").await;
    let own_private = fx.skill("own", creator, "private", "Private text.").await;

    let role = fx
        .role(
            creator,
            json!({ "name": "Checkout", "harness": "codex", "repos": ["acme/checkout"] }),
        )
        .await;

    let update = |body: serde_json::Value| {
        let pool = fx.pool.clone();
        async move {
            let write: ConsoleRoleWrite = serde_json::from_value(body).unwrap();
            update_console_role(&pool, role, &write, creator).await
        }
    };

    let before = show_console_role(&fx.pool, role, None).await.unwrap();
    let error = link_role_skill(&fx.pool, role, "skl_invalid", creator)
        .await
        .unwrap_err();
    assert!(matches!(error, PrincipalError::Validation(_)));
    // Private catalog skills cannot be linked to a role; only shared catalog
    // skills (or role-owned skills) are allowed.
    let error = link_role_skill(&fx.pool, role, &own_private, creator)
        .await
        .unwrap_err();
    assert!(matches!(error, PrincipalError::Validation(_)));

    assert!(
        link_role_skill(&fx.pool, role, &shared, creator)
            .await
            .unwrap()
    );
    assert!(
        !link_role_skill(&fx.pool, role, &shared, creator)
            .await
            .unwrap()
    );

    let saved = update(json!({
        "model": "model-a",
        "reasoning_effort": "high",
    }))
    .await
    .unwrap();
    assert_eq!(saved.role.harness.as_deref(), Some("codex"));
    assert_eq!(saved.role.model.as_deref(), Some("model-a"));
    assert_eq!(saved.role.repos, ["acme/checkout"]);
    assert_eq!(saved.skills.len(), 1);
    assert!(saved.role.role.updated_at > before.role.role.updated_at);

    let unchanged = update(json!({ "model": "model-a" })).await.unwrap();
    assert_eq!(unchanged.role.role.updated_at, saved.role.role.updated_at);

    remove_role_skill(&fx.pool, role, &shared, creator)
        .await
        .unwrap();
    // Unlinking a shared catalog skill leaves it intact in the catalog.
    assert!(
        catalog_skill(&fx.pool, Some(other), &shared)
            .await
            .unwrap()
            .is_some()
    );

    let history = role_history(&fx.pool, role, 50).await.unwrap();
    let actions: Vec<&str> = history.iter().map(|entry| entry.action.as_str()).collect();
    assert_eq!(
        actions,
        ["skill_unlinked", "updated", "skill_linked", "created"]
    );
    assert_eq!(
        history[1].detail["changed"],
        json!(["model", "reasoning_effort"])
    );
    assert_eq!(
        history[1].actor_email.as_deref(),
        Some(fx.email("creator").as_str())
    );
}

#[tokio::test]
async fn a_session_takes_settings_from_one_role_and_skills_from_all() {
    let Some(fx) = Fixture::new().await else {
        return;
    };
    let admin = fx.user("admin").await;
    fx.console_principal(admin).await;
    let channel = format!("C{}", fx.unique[..10].to_uppercase());
    let channel_principal = fx
        .slack_principal("channel", "slack_channel", "", Some(&channel), admin)
        .await;
    let foreign_id = format!("channel-{}", fx.unique);
    let applied = fx
        .skill("applied", admin, "shared", "Always do this.")
        .await;
    let listed = fx.skill("listed", admin, "shared", "Read on demand.").await;
    let baseline = fx
        .skill("baseline", admin, "shared", "Everyone follows this.")
        .await;

    // No roles: nothing to add.
    assert!(
        session_role_profile(&fx.pool, &foreign_id)
            .await
            .unwrap()
            .skills
            .is_empty()
    );

    let older = fx
        .role(admin, json!({ "name": "Older", "model": "older-model" }))
        .await;
    let newer = fx
        .role(
            admin,
            json!({
                "name": "Newer",
                "harness": "claudecode",
                "model": "newer-model",
            }),
        )
        .await;
    link_role_skill(&fx.pool, newer, &applied, admin)
        .await
        .unwrap();
    link_role_skill(&fx.pool, newer, &listed, admin)
        .await
        .unwrap();
    let default_role = fx
        .role(
            admin,
            json!({ "name": "Baseline", "model": "baseline-model" }),
        )
        .await;
    link_role_skill(&fx.pool, default_role, &baseline, admin)
        .await
        .unwrap();
    for role in [older, newer] {
        add_role_binding(
            &fx.pool,
            role,
            &binding(json!({ "slack_channel_id": channel })),
            admin,
        )
        .await
        .unwrap();
    }

    // By OID and by foreign id alike, the most recently assigned role's
    // settings win and both roles' skills arrive.
    for ident in [Principal::oid(channel_principal), foreign_id.clone()] {
        let profile = session_role_profile(&fx.pool, &ident).await.unwrap();
        assert_eq!(profile.role_name.as_deref(), Some("Newer"));
        assert_eq!(profile.harness.as_deref(), Some("claudecode"));
        assert_eq!(profile.model.as_deref(), Some("newer-model"));
        let skills: Vec<&str> = profile
            .skills
            .iter()
            .map(|skill| skill.name.split('-').next().unwrap())
            .collect();
        assert_eq!(skills, ["applied", "listed"]);
    }

    // A default role reaches a principal that was never assigned it, and its
    // settings apply only where no directly held role sets any.
    sqlx::query("UPDATE roles SET assign_by_default = true WHERE id = $1")
        .bind(default_role)
        .execute(&fx.pool)
        .await
        .unwrap();
    let profile = session_role_profile(&fx.pool, &foreign_id).await.unwrap();
    assert_eq!(profile.model.as_deref(), Some("newer-model"));
    assert_eq!(profile.skills.len(), 3);
    // Channel ids are unique per principal, so the id must differ between runs.
    let bare_channel = format!("C{}", fx.unique[6..16].to_uppercase());
    let bare = fx
        .slack_principal("bare", "slack_channel", "", Some(&bare_channel), admin)
        .await;
    let profile = session_role_profile(&fx.pool, &Principal::oid(bare))
        .await
        .unwrap();
    assert_eq!(profile.role_name.as_deref(), Some("Baseline"));
    assert_eq!(profile.model.as_deref(), Some("baseline-model"));
    sqlx::query("UPDATE roles SET assign_by_default = false WHERE id = $1")
        .bind(default_role)
        .execute(&fx.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_skill_created_on_a_role_is_reached_only_through_the_role() {
    let Some(fx) = Fixture::new().await else {
        return;
    };
    let creator = fx.user("creator").await;
    let outsider = fx.user("outsider").await;
    fx.console_principal(creator).await;
    let outsider_principal = fx.console_principal(outsider).await;
    let channel = format!("C{}", fx.unique[..10].to_uppercase());
    let channel_principal = fx
        .slack_principal("channel", "slack_channel", "", Some(&channel), creator)
        .await;
    let role = fx.role(creator, json!({ "name": "Checkout" })).await;
    let other_role = fx.role(outsider, json!({ "name": "Search" })).await;

    let name = format!("rollback-{}", fx.unique);
    let draft: RoleSkillDraft = serde_json::from_value(json!({
        "name": name,
        "description": "How to roll back.",
        "instructions": "Revert the deploy.",
    }))
    .unwrap();
    let skill = create_role_skill(&fx.pool, role, &draft, creator)
        .await
        .unwrap();
    let profile = update_console_role(&fx.pool, role, &ConsoleRoleWrite::default(), creator)
        .await
        .unwrap();
    assert_eq!(profile.skills.len(), 1);
    assert!(profile.skills[0].owned);

    // Not in the catalog for anyone, its author included, and not editable
    // through the skills area.
    for viewer in [creator, outsider] {
        assert!(
            catalog_skill(&fx.pool, Some(viewer), &skill.id)
                .await
                .unwrap()
                .is_none()
        );
    }
    assert!(
        editable_skill(&fx.pool, creator, &skill.id)
            .await
            .unwrap()
            .is_none()
    );
    for tab in [SkillsTab::Mine, SkillsTab::Directory, SkillsTab::Catalog] {
        let listed = list_skills(&fx.pool, Some(creator), tab, None)
            .await
            .unwrap();
        assert!(listed.iter().all(|listed| listed.name != name));
    }

    // Another role can neither read nor link it.
    assert!(
        show_role_skill(&mut fx.pool.acquire().await.unwrap(), other_role, &skill.id)
            .await
            .is_err()
    );
    let error = link_role_skill(&fx.pool, other_role, &skill.id, outsider)
        .await
        .unwrap_err();
    assert!(matches!(error, PrincipalError::Validation(_)));

    // A session reads it by name once its principal holds the role.
    assert!(
        role_linked_skill(&fx.pool, channel_principal, &name)
            .await
            .unwrap()
            .is_none()
    );
    add_role_binding(
        &fx.pool,
        role,
        &binding(json!({ "slack_channel_id": channel })),
        creator,
    )
    .await
    .unwrap();
    let read = role_linked_skill(&fx.pool, channel_principal, &name)
        .await
        .unwrap()
        .expect("the role gives the channel the skill");
    assert_eq!(read.content, "Revert the deploy.");
    let sandbox_listed = list_sandbox_skills(&fx.pool, None, Some(channel_principal), None)
        .await
        .unwrap();
    assert!(sandbox_listed.iter().any(|listed| listed.name == name));
    let sandbox_searched =
        list_sandbox_skills(&fx.pool, None, Some(channel_principal), Some(&name))
            .await
            .unwrap();
    assert!(sandbox_searched.iter().any(|listed| listed.name == name));
    let prompted = prompt_skills(&fx.pool, channel_principal).await.unwrap();
    assert!(prompted.iter().any(|listed| listed.name == name));
    assert!(
        role_linked_skill(&fx.pool, outsider_principal, &name)
            .await
            .unwrap()
            .is_none()
    );
    let outsider_listed =
        list_sandbox_skills(&fx.pool, Some(outsider), Some(outsider_principal), None)
            .await
            .unwrap();
    assert!(outsider_listed.iter().all(|listed| listed.name != name));
    let outsider_prompted = prompt_skills(&fx.pool, outsider_principal).await.unwrap();
    assert!(outsider_prompted.iter().all(|listed| listed.name != name));

    let before_edit = show_console_role(&fx.pool, role, None).await.unwrap();
    // Editing goes through the role; a stale lock version is refused.
    let edit: RoleSkillDraft = serde_json::from_value(json!({
        "instructions": "Revert, then page the owner.",
        "lock_version": skill.lock_version,
    }))
    .unwrap();
    let edited = update_role_skill(&fx.pool, role, &skill.id, &edit, creator)
        .await
        .unwrap();
    assert_eq!(edited.instructions, "Revert, then page the owner.");
    assert_eq!(edited.name, name);
    let after_edit = show_console_role(&fx.pool, role, None).await.unwrap();
    assert!(after_edit.role.role.updated_at >= before_edit.role.role.updated_at);
    let error = update_role_skill(&fx.pool, role, &skill.id, &edit, creator)
        .await
        .unwrap_err();
    assert!(matches!(error, PrincipalError::Validation(_)));

    // Unlinking a role-owned skill archives it while keeping other role-owned
    // skills intact.
    let kept_name = format!("keep-{}", fx.unique);
    let kept = create_role_skill(
        &fx.pool,
        role,
        &serde_json::from_value(json!({
            "name": kept_name,
            "description": "Kept until role delete.",
            "instructions": "Stay attached.",
        }))
        .unwrap(),
        creator,
    )
    .await
    .unwrap();
    remove_role_skill(&fx.pool, role, &skill.id, creator)
        .await
        .unwrap();
    assert!(
        show_role_skill(&mut fx.pool.acquire().await.unwrap(), role, &skill.id)
            .await
            .is_err()
    );
    assert!(
        role_linked_skill(&fx.pool, channel_principal, &name)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        editable_skill(&fx.pool, creator, &skill.id)
            .await
            .unwrap()
            .is_none()
    );

    // Deleting the role hands remaining role-owned skills back to their author
    // and preserves the existing history, including who deleted it and its name.
    delete_role_with_actor(&fx.pool, role, Some(creator))
        .await
        .unwrap();
    assert!(
        show_role_skill(&mut fx.pool.acquire().await.unwrap(), role, &kept.id)
            .await
            .is_err()
    );
    assert!(
        editable_skill(&fx.pool, creator, &kept.id)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        role_linked_skill(&fx.pool, channel_principal, &kept_name)
            .await
            .unwrap()
            .is_none()
    );
    let history = role_history(&fx.pool, role, 50).await.unwrap();
    assert_eq!(history[0].action, "deleted");
    assert_eq!(history[0].detail["name"], json!("Checkout"));
    assert_eq!(
        history[0].actor_email.as_deref(),
        Some(fx.email("creator").as_str())
    );
    assert_eq!(history.last().unwrap().action, "created");
}
