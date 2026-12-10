//! DB-backed ownership, validation, and membership tests.

use centaur_console_db::{
    areas::{
        admin::replace_default_roles,
        principals::PrincipalError,
        role_profiles::{
            ConsoleRoleWrite, create_console_role, role_is_visible, show_console_role,
            update_console_role,
        },
        teams::{
            TeamWrite, add_member, create_team, delete_team, has_membership, list_teams,
            remove_member, show_team, update_team,
        },
    },
    model::{ConsoleModel, Role, Team, User},
};
use serde_json::json;

mod common;

#[tokio::test]
async fn teams_own_roles_and_membership_scopes_visibility_without_runtime_assignments() {
    let Some(pool) = common::database().await else {
        return;
    };
    let unique = format!("{:016x}", rand::random::<u64>());
    let mut users = Vec::new();
    for (label, status) in [
        ("admin", "active"),
        ("member", "active"),
        ("outsider", "pending"),
    ] {
        let email = format!("{label}-{unique}@example.com");
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO users (email, status, created_at, updated_at) VALUES ($1, $2, now(), now()) RETURNING id",
        )
        .bind(&email).bind(status).fetch_one(&pool).await.unwrap();
        users.push((id, email));
    }
    let [(actor, _), (member, email), (outsider, pending_email)] = users.as_slice() else {
        panic!("expected three fixture users");
    };

    let name = format!("Release / Ops {unique}");
    let team = create_team(
        &pool,
        &TeamWrite {
            name: Some(Some(name.clone())),
            ..TeamWrite::default()
        },
        *actor,
    )
    .await
    .unwrap();
    let id = team.team.id;
    let team_oid = Team::oid(id);
    assert_eq!(team.team.slug, format!("release-ops-{unique}"));
    assert_eq!(team.member_count, 0);
    assert!(!has_membership(&pool, *member).await.unwrap());
    assert!(list_teams(&pool, Some(*member)).await.unwrap().is_empty());
    assert!(show_team(&pool, id, Some(*member)).await.is_err());
    assert!(
        list_teams(&pool, None)
            .await
            .unwrap()
            .iter()
            .any(|row| row.team.id == id)
    );

    for (patch, field) in [
        (
            json!({ "name": format!("  {}  ", name.to_uppercase()), "slug": format!("other-{unique}") }),
            "name",
        ),
        (
            json!({ "name": format!("Other {unique}"), "slug": team.team.slug }),
            "slug",
        ),
        (
            json!({ "name": format!("Other {unique}"), "slug": "Invalid_slug" }),
            "slug",
        ),
    ] {
        let error = create_team(&pool, &serde_json::from_value(patch).unwrap(), *actor)
            .await
            .err()
            .unwrap();
        assert!(matches!(error, PrincipalError::Validation(errors) if !errors[field].is_empty()));
    }

    for (patch, field) in [
        (json!({ "name": null }), "name"),
        (json!({ "slug": null }), "slug"),
        (json!({ "name": "a".repeat(121) }), "name"),
        (json!({ "description": "a".repeat(2001) }), "description"),
    ] {
        let error = update_team(&pool, id, &serde_json::from_value(patch).unwrap())
            .await
            .err()
            .unwrap();
        assert!(matches!(error, PrincipalError::Validation(errors) if !errors[field].is_empty()));
    }

    let updated = update_team(
        &pool,
        id,
        &TeamWrite {
            name: Some(Some(format!("Ops {unique}"))),
            description: Some(Some("  Owns release roles  ".to_owned())),
            ..TeamWrite::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(updated.team.slug, team.team.slug);
    assert_eq!(updated.description.as_deref(), Some("Owns release roles"));

    let cleared = update_team(
        &pool,
        id,
        &TeamWrite {
            description: Some(Some("   ".to_owned())),
            ..TeamWrite::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(cleared.description, None);

    assert!(add_member(&pool, id, pending_email, *actor).await.is_err());
    let added = add_member(&pool, id, &email.to_uppercase(), *actor)
        .await
        .unwrap();
    assert_eq!(added.user_id, User::oid(*member));
    assert_eq!(
        add_member(&pool, id, email, *actor).await.unwrap().added_at,
        added.added_at
    );
    assert!(has_membership(&pool, *member).await.unwrap());

    let profile = create_console_role(
        &pool,
        &ConsoleRoleWrite {
            name: Some(Some("Release".to_owned())),
            team_id: Some(Some(team_oid.clone())),
            ..ConsoleRoleWrite::default()
        },
        *actor,
    )
    .await
    .unwrap();
    let role_id = Role::decode_oid(&profile.role.role.id).unwrap();

    let owned = show_team(&pool, id, Some(*member)).await.unwrap();
    assert_eq!(owned.team.member_count, 1);
    assert_eq!(owned.team.role_count, 1);
    assert_eq!(owned.members[0].email, *email);
    assert_eq!(owned.roles[0].id, role_id);
    assert!(
        role_is_visible(&pool, role_id, Some(*member))
            .await
            .unwrap()
    );
    assert!(
        !role_is_visible(&pool, role_id, Some(*outsider))
            .await
            .unwrap()
    );
    assert!(
        show_console_role(&pool, role_id, Some(*outsider))
            .await
            .is_err()
    );

    let runtime_counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM principal_roles WHERE role_id = $1), \
                (SELECT count(*) FROM principals WHERE console_user_id = ANY($2))",
    )
    .bind(role_id)
    .bind([*actor, *member])
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(runtime_counts, (0, 0));

    assert!(matches!(
        delete_team(&pool, id).await,
        Err(PrincipalError::Validation(errors)) if errors["base"] == ["reassign or delete this team's roles first"]
    ));
    assert!(matches!(
        replace_default_roles(&pool, &[role_id]).await,
        Err(PrincipalError::Validation(errors)) if !errors["default_role_ids"].is_empty()
    ));

    let org = update_console_role(
        &pool,
        role_id,
        &ConsoleRoleWrite {
            team_id: Some(None),
            ..ConsoleRoleWrite::default()
        },
        *actor,
    )
    .await
    .unwrap();
    assert!(org.role.role.team.is_none());
    assert!(org.role.role.updated_at > profile.role.role.updated_at);
    assert!(
        !role_is_visible(&pool, role_id, Some(*member))
            .await
            .unwrap()
    );

    sqlx::query("UPDATE roles SET assign_by_default = true WHERE id = $1")
        .bind(role_id)
        .execute(&pool)
        .await
        .unwrap();
    let reassigned = update_console_role(
        &pool,
        role_id,
        &ConsoleRoleWrite {
            team_id: Some(Some(team_oid)),
            ..ConsoleRoleWrite::default()
        },
        *actor,
    )
    .await;
    assert!(
        matches!(reassigned, Err(PrincipalError::Validation(errors)) if !errors["team_id"].is_empty())
    );
    sqlx::query("DELETE FROM roles WHERE id = $1")
        .bind(role_id)
        .execute(&pool)
        .await
        .unwrap();

    remove_member(&pool, id, *member).await.unwrap();
    assert!(!has_membership(&pool, *member).await.unwrap());
    delete_team(&pool, id).await.unwrap();
    assert!(show_team(&pool, id, None).await.is_err());
}
