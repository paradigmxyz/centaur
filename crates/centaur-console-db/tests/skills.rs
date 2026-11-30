//! DB-backed tests for the skills listed in agents' system prompts.
//!
//! Set `CONSOLE_DB_TEST_DATABASE_URL` to a database migrated with
//! `cargo run -p centaur-console-db --example migrate -- <url>`. Each test inserts uniquely named rows, so tests can
//! share one database and run in parallel.

use centaur_console_db::areas::automation::{
    SKILL_MAX_DESCRIPTION_CHARS, Skill, SkillDraft, SkillWriteError, add_skill_editor,
    archive_skill, create_skill, prompt_skills, share_skill, skill_by_id, update_skill,
};
use sqlx::PgPool;

mod common;

use common::database;

async fn user(pool: &PgPool, email: &str, status: &str) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO users (email, status, created_at, updated_at) \
         VALUES ($1, $2, now(), now()) RETURNING id",
    )
    .bind(email)
    .bind(status)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn principal(pool: &PgPool, foreign_id: &str, console_user_id: Option<i64>, by: i64) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO principals (foreign_id, name, kind, console_user_id, labels, created_by_id, \
             created_at, updated_at) \
         VALUES ($1, 'Principal', 'console_user', $2, '{}', $3, now(), now()) RETURNING id",
    )
    .bind(foreign_id)
    .bind(console_user_id)
    .bind(by)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn skill(pool: &PgPool, owner: i64, name: &str, visibility: &str, listed: bool) -> Skill {
    let draft = SkillDraft {
        name: Some(name.to_owned()),
        description: Some(format!("Use {name}.")),
        content: Some("# Instructions".to_owned()),
        visibility: Some(visibility.to_owned()),
        listed_in_prompt: Some(listed),
        ..SkillDraft::default()
    };
    create_skill(pool, owner, draft, &[])
        .await
        .unwrap_or_else(|error| panic!("create {name}: {error:?}"))
}

#[tokio::test]
async fn prompts_list_the_listed_skills_the_principal_may_read() {
    let Some(pool) = database().await else {
        return;
    };
    let unique = format!("{:016x}", rand::random::<u64>());
    let name = |label: &str| format!("{label}-{unique}");
    let owner = user(&pool, &format!("owner-{unique}@example.com"), "active").await;
    let other = user(&pool, &format!("other-{unique}@example.com"), "active").await;
    let disabled = user(&pool, &format!("disabled-{unique}@example.com"), "disabled").await;
    let linked = principal(&pool, &name("linked"), Some(owner), owner).await;
    let unlinked = principal(&pool, &name("unlinked"), None, owner).await;
    let inactive = principal(&pool, &name("inactive"), Some(disabled), owner).await;

    let default = create_skill(
        &pool,
        owner,
        SkillDraft {
            name: Some(name("default")),
            description: Some("Use it.".to_owned()),
            content: Some("# Instructions".to_owned()),
            ..SkillDraft::default()
        },
        &[],
    )
    .await
    .unwrap();
    assert!(!default.listed_in_prompt, "a new skill is unlisted");
    skill(&pool, owner, &name("shared"), "shared", true).await;
    skill(&pool, owner, &name("mine"), "private", true).await;
    let edited = skill(&pool, other, &name("edited"), "private", true).await;
    add_skill_editor(&pool, edited.id, owner).await.unwrap();
    skill(&pool, other, &name("theirs"), "private", true).await;
    let archived = skill(&pool, owner, &name("archived"), "shared", true).await;
    archive_skill(&pool, archived.id).await.unwrap();

    let listed = async |principal: i64| {
        prompt_skills(&pool, principal)
            .await
            .unwrap()
            .into_iter()
            .filter(|skill| skill.name.ends_with(&unique))
            .map(|skill| skill.name)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        listed(linked).await,
        [name("edited"), name("mine"), name("shared")]
    );
    // Without an active linked user, only shared skills.
    assert_eq!(listed(unlinked).await, [name("shared")]);
    assert_eq!(listed(inactive).await, [name("shared")]);
    // A principal that does not exist lists nothing.
    assert_eq!(listed(-1).await, Vec::<String>::new());

    // Listing is an ordinary skill edit; leaving it out keeps it.
    let relisted = update_skill(
        &pool,
        &default,
        SkillDraft {
            listed_in_prompt: Some(true),
            ..SkillDraft::default()
        },
        None,
    )
    .await
    .unwrap();
    assert!(relisted.listed_in_prompt);
    let kept = update_skill(
        &pool,
        &relisted,
        SkillDraft {
            description: Some("Use it differently.".to_owned()),
            ..SkillDraft::default()
        },
        None,
    )
    .await
    .unwrap();
    assert!(kept.listed_in_prompt);
    assert_eq!(listed(unlinked).await, [name("default"), name("shared")]);

    // Sharing as an agent unlists the skill; sharing as a person keeps it.
    let private = skill(&pool, owner, &name("private"), "private", true).await;
    share_skill(&pool, private.id, false).await.unwrap();
    assert!(
        skill_by_id(&pool, private.id)
            .await
            .unwrap()
            .unwrap()
            .listed_in_prompt
    );
    share_skill(&pool, private.id, true).await.unwrap();
    assert!(
        !skill_by_id(&pool, private.id)
            .await
            .unwrap()
            .unwrap()
            .listed_in_prompt
    );
}

#[tokio::test]
async fn skill_descriptions_are_bounded() {
    let Some(pool) = database().await else {
        return;
    };
    let unique = format!("{:016x}", rand::random::<u64>());
    let owner = user(&pool, &format!("long-{unique}@example.com"), "active").await;
    let draft = |chars: usize| SkillDraft {
        name: Some(format!("long-{chars}-{unique}")),
        description: Some("x".repeat(chars)),
        content: Some("# Instructions".to_owned()),
        ..SkillDraft::default()
    };
    create_skill(&pool, owner, draft(SKILL_MAX_DESCRIPTION_CHARS), &[])
        .await
        .unwrap();
    let error = create_skill(&pool, owner, draft(SKILL_MAX_DESCRIPTION_CHARS + 1), &[])
        .await
        .unwrap_err();
    assert!(matches!(error, SkillWriteError::Invalid(_)), "{error:?}");
}
