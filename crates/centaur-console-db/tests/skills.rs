//! DB-backed tests for the skills listed in agents' system prompts.
//!
//! Set `CONSOLE_DB_TEST_DATABASE_URL` to a database migrated with
//! `cargo run -p centaur-console-db --example migrate -- <url>`. Each test inserts uniquely named rows, so tests can
//! share one database and run in parallel.

use centaur_console_db::areas::automation::{
    PromptSkill, Skill, SkillDraft, create_skill, prompt_skills, update_skill,
};
use sqlx::PgPool;

mod common;

use common::database;

async fn user(pool: &PgPool, email: &str) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO users (email, status, created_at, updated_at) \
         VALUES ($1, 'active', now(), now()) RETURNING id",
    )
    .bind(email)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn principal(pool: &PgPool, foreign_id: &str, console_user_id: i64) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO principals (foreign_id, name, kind, console_user_id, labels, created_by_id, \
             created_at, updated_at) \
         VALUES ($1, 'Author', 'console_user', $2, '{}', $2, now(), now()) RETURNING id",
    )
    .bind(foreign_id)
    .bind(console_user_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn skill(
    pool: &PgPool,
    owner: i64,
    name: &str,
    visibility: &str,
    listed: Option<bool>,
) -> Skill {
    let draft = SkillDraft {
        name: Some(name.to_owned()),
        description: Some(format!("Use {name}.")),
        content: Some("# Instructions".to_owned()),
        visibility: Some(visibility.to_owned()),
        listed_in_prompt: listed,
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
    let owner = user(&pool, &format!("owner-{unique}@example.com")).await;
    let other = user(&pool, &format!("other-{unique}@example.com")).await;
    let principal = principal(&pool, &format!("console_user:{unique}"), owner).await;

    let shared = skill(&pool, owner, &format!("shared-{unique}"), "shared", None).await;
    assert!(shared.listed_in_prompt, "a new skill is listed by default");
    let unlisted = skill(
        &pool,
        owner,
        &format!("unlisted-{unique}"),
        "shared",
        Some(false),
    )
    .await;
    assert!(!unlisted.listed_in_prompt);
    skill(&pool, owner, &format!("mine-{unique}"), "private", None).await;
    skill(&pool, other, &format!("theirs-{unique}"), "private", None).await;

    let listed = |skills: Vec<PromptSkill>| {
        skills
            .into_iter()
            .filter(|skill| skill.name.ends_with(&unique))
            .map(|skill| skill.name)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        listed(prompt_skills(&pool, Some(principal)).await.unwrap()),
        [format!("mine-{unique}"), format!("shared-{unique}")]
    );
    // Without a linked user, only shared skills.
    assert_eq!(
        listed(prompt_skills(&pool, None).await.unwrap()),
        [format!("shared-{unique}")]
    );

    // Listing is an ordinary skill edit; leaving it out keeps it.
    let relisted = update_skill(
        &pool,
        &unlisted,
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
    assert_eq!(
        listed(prompt_skills(&pool, None).await.unwrap()),
        [format!("shared-{unique}"), format!("unlisted-{unique}")]
    );
}
