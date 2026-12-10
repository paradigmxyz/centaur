//! Role settings, skills, runtime bindings, and Console change history.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, PgExecutor, PgPool, Postgres, Transaction};

use crate::FieldErrors;
use crate::areas::automation::{
    Skill, SkillDraft, SkillWriteError, begin_write, create_skill_in, skill_by_id, update_skill_in,
};
use crate::areas::principals::{
    Grantee, PERMISSION_COLUMNS, PermissionRow, PermissionWrite, PrincipalError, PrincipalWrite,
    ROLE_COLUMNS, Result, RolePayload, RoleRow, permissions_payload, present,
    replace_permissions_in_tx, upsert_principal, validate_role_fields,
};
use crate::areas::teams::{RoleTeamSummary, team_summary};
use crate::model::{self, ConsoleModel};
use crate::timestamp;

/// The harness wire values a role may pin (`centaur_session_core::HarnessType`).
pub const ROLE_HARNESS_TYPES: [&str; 7] = [
    "codex",
    "amp",
    "claudecode",
    "nanocode",
    "hermes",
    "pi",
    "omp",
];
/// The reasoning levels a role may pin, as Slack's `-rsn` flag spells them.
pub const ROLE_REASONING_LEVELS: [&str; 8] = [
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];
pub const ROLE_NAME_MAX_CHARS: usize = 120;
pub const ROLE_DESCRIPTION_MAX_CHARS: usize = 2000;
pub const ROLE_MODEL_MAX_CHARS: usize = 128;
pub const ROLE_REPOS_MAX: usize = 50;
pub const ROLE_SKILLS_MAX: usize = 50;

/// Principals that represent a shared surface.
pub(super) const SURFACE_KINDS: &[&str] = &[
    "slack_channel",
    "discord_channel",
    "teams_conversation",
    "linear_issue",
];

const VISIBLE_ROLES: &str = "($1::bigint IS NULL OR EXISTS (\
    SELECT 1 FROM team_members m WHERE m.team_id = roles.team_id AND m.user_id = $1\
))";

pub async fn role_is_visible<'e>(
    executor: impl PgExecutor<'e>,
    role_id: i64,
    viewer_id: Option<i64>,
) -> Result<bool> {
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT EXISTS (SELECT 1 FROM roles WHERE {VISIBLE_ROLES} AND id = $2)"
    )))
    .bind(viewer_id)
    .bind(role_id)
    .fetch_one(executor)
    .await?)
}

/// Opens the snapshot used to authorize and read a role's subresources.
pub async fn read_role(
    pool: &PgPool,
    role_id: i64,
    viewer_id: Option<i64>,
) -> Result<Transaction<'static, Postgres>> {
    let mut tx = role_snapshot(pool).await?;
    if !role_is_visible(&mut *tx, role_id, viewer_id).await? {
        return Err(model::Role::not_found().into());
    }
    Ok(tx)
}

async fn role_snapshot(pool: &PgPool) -> Result<Transaction<'static, Postgres>> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

fn validation(field: &str, message: impl Into<String>) -> PrincipalError {
    let mut errors = FieldErrors::new();
    errors.add(field, message);
    errors.into()
}

fn validation_base(message: impl Into<String>) -> PrincipalError {
    let mut errors = FieldErrors::new();
    errors.add_base(message);
    errors.into()
}

/// Locks the role row, refreshes `updated_at`, and fails with 404 if missing.
async fn touch_role(conn: &mut PgConnection, role_id: i64) -> Result<()> {
    sqlx::query_scalar::<_, i64>("UPDATE roles SET updated_at = $2 WHERE id = $1 RETURNING id")
        .bind(role_id)
        .bind(timestamp::now())
        .fetch_optional(conn)
        .await?
        .ok_or_else(model::Role::not_found)?;
    Ok(())
}

// --- payloads --------------------------------------------------------------

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct RoleSkillPayload {
    pub id: String,
    pub name: String,
    pub description: String,
    pub visibility: String,
    pub archived: bool,
    /// Whether the skill belongs to this role, rather than being a catalog
    /// skill the role links to.
    pub owned: bool,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct RoleBindingPayload {
    pub principal_id: String,
    pub foreign_id: Option<String>,
    pub name: Option<String>,
    pub kind: String,
    pub slack_channel_id: Option<String>,
    /// The channel's name, when it is a public channel the bot knows.
    pub slack_channel_name: Option<String>,
}

/// The Console role list payload: [`RolePayload`] plus profile settings.
#[derive(Clone, Debug, Serialize)]
pub struct ConsoleRolePayload {
    #[serde(flatten)]
    pub role: RolePayload,
    pub assign_by_default: bool,
    pub description: Option<String>,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub repos: Vec<String>,
}

/// The Console role detail payload: [`ConsoleRolePayload`] plus linked skills
/// and surface bindings.
#[derive(Clone, Debug, Serialize)]
pub struct ConsoleRoleDetailPayload {
    #[serde(flatten)]
    pub role: ConsoleRolePayload,
    pub skills: Vec<RoleSkillPayload>,
    pub bindings: Vec<RoleBindingPayload>,
}

#[derive(Clone, Debug, Serialize, PartialEq, sqlx::FromRow)]
pub struct RoleRevisionPayload {
    pub id: i64,
    pub action: String,
    pub detail: Value,
    pub actor_email: Option<String>,
    #[serde(with = "crate::timestamp::primitive")]
    pub created_at: time::PrimitiveDateTime,
}

#[derive(Clone, Debug, Default, PartialEq, sqlx::FromRow)]
struct SettingsRow {
    description: Option<String>,
    harness: Option<String>,
    model: Option<String>,
    reasoning_effort: Option<String>,
    repos: Value,
}

#[derive(Clone, Debug, sqlx::FromRow)]
struct RoleSettingsRow {
    role_id: i64,
    #[sqlx(flatten)]
    settings: SettingsRow,
}

fn repos_from(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

// --- writes ----------------------------------------------------------------

/// Body of Console `POST /roles` and `PATCH /roles/{id}`. An absent field is
/// left alone; a present `null` (or blank string) clears an optional setting.
/// Skills are managed through per-skill endpoints (`create_role_skill`,
/// `link_role_skill`, `remove_role_skill`).
#[derive(Clone, Debug, Default, Deserialize)]
pub struct ConsoleRoleWrite {
    #[serde(default)]
    pub foreign_id: Option<String>,
    #[serde(default, deserialize_with = "present")]
    pub name: Option<Option<String>>,
    #[serde(default)]
    pub labels: Option<Map<String, Value>>,
    #[serde(default, deserialize_with = "present")]
    pub slack_channel_permissions: Option<Option<Vec<PermissionWrite>>>,
    #[serde(default, deserialize_with = "present")]
    pub team_id: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    pub description: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    pub harness: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    pub model: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    pub reasoning_effort: Option<Option<String>>,
    #[serde(default)]
    pub repos: Option<Vec<String>>,
}

fn clean(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// A repository reference a role may name: `owner/name`.
fn valid_repo(repo: &str) -> bool {
    let mut parts = repo.split('/');
    let (Some(owner), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let ok = |part: &str| {
        !part.is_empty()
            && part.len() <= 100
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
    };
    ok(owner) && ok(name)
}

/// The settings a write leaves the role with, validated.
fn merged_settings(current: &SettingsRow, write: &ConsoleRoleWrite) -> Result<SettingsRow> {
    let mut errors = FieldErrors::new();
    let mut next = current.clone();
    if let Some(value) = &write.description {
        next.description = clean(value);
        if next
            .description
            .as_deref()
            .is_some_and(|text| text.chars().count() > ROLE_DESCRIPTION_MAX_CHARS)
        {
            errors.add(
                "description",
                format!("is too long (maximum is {ROLE_DESCRIPTION_MAX_CHARS} characters)"),
            );
        }
    }
    if let Some(value) = &write.harness {
        next.harness = clean(value);
        if next
            .harness
            .as_deref()
            .is_some_and(|harness| !ROLE_HARNESS_TYPES.contains(&harness))
        {
            errors.add(
                "harness",
                format!("must be one of {}", ROLE_HARNESS_TYPES.join(", ")),
            );
        }
    }
    if let Some(value) = &write.model {
        next.model = clean(value);
        if next
            .model
            .as_deref()
            .is_some_and(|model| model.chars().count() > ROLE_MODEL_MAX_CHARS)
        {
            errors.add(
                "model",
                format!("is too long (maximum is {ROLE_MODEL_MAX_CHARS} characters)"),
            );
        }
    }
    if let Some(value) = &write.reasoning_effort {
        next.reasoning_effort = clean(value);
        if next
            .reasoning_effort
            .as_deref()
            .is_some_and(|level| !ROLE_REASONING_LEVELS.contains(&level))
        {
            errors.add(
                "reasoning_effort",
                format!("must be one of {}", ROLE_REASONING_LEVELS.join(", ")),
            );
        }
    }
    if let Some(repos) = &write.repos {
        let mut cleaned: Vec<String> = Vec::new();
        for repo in repos {
            let repo = repo.trim();
            if repo.is_empty() || cleaned.iter().any(|existing| existing == repo) {
                continue;
            }
            if !valid_repo(repo) {
                errors.add("repos", format!("{repo:?} must look like owner/name"));
                continue;
            }
            cleaned.push(repo.to_owned());
        }
        if cleaned.len() > ROLE_REPOS_MAX {
            errors.add(
                "repos",
                format!("has too many entries (maximum is {ROLE_REPOS_MAX})"),
            );
        }
        next.repos = json!(cleaned);
    }
    if errors.is_empty() {
        Ok(next)
    } else {
        Err(errors.into())
    }
}

fn validated_name(raw: Option<&str>, allow_blank: bool) -> Result<Option<String>> {
    let trimmed = raw.map(str::trim).filter(|s| !s.is_empty());
    match trimmed {
        None if allow_blank => Ok(None),
        None => Err(validation("name", "can't be blank")),
        Some(name) if name.chars().count() > ROLE_NAME_MAX_CHARS => Err(validation(
            "name",
            format!("is too long (maximum is {ROLE_NAME_MAX_CHARS} characters)"),
        )),
        Some(name) => Ok(Some(name.to_owned())),
    }
}

async fn settings_row(conn: &mut PgConnection, role_id: i64) -> Result<SettingsRow> {
    Ok(sqlx::query_as(
        "SELECT description, harness, model, reasoning_effort, repos \
         FROM role_settings WHERE role_id = $1",
    )
    .bind(role_id)
    .fetch_optional(&mut *conn)
    .await?
    .unwrap_or_else(|| SettingsRow {
        repos: json!([]),
        ..SettingsRow::default()
    }))
}

async fn save_settings(
    conn: &mut PgConnection,
    role_id: i64,
    settings: &SettingsRow,
    actor: i64,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO role_settings \
           (role_id, description, harness, model, reasoning_effort, repos, updated_by_id, \
            created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $8) \
         ON CONFLICT (role_id) DO UPDATE SET description = EXCLUDED.description, \
           harness = EXCLUDED.harness, model = EXCLUDED.model, \
           reasoning_effort = EXCLUDED.reasoning_effort, repos = EXCLUDED.repos, \
           updated_by_id = EXCLUDED.updated_by_id, updated_at = EXCLUDED.updated_at",
    )
    .bind(role_id)
    .bind(&settings.description)
    .bind(&settings.harness)
    .bind(&settings.model)
    .bind(&settings.reasoning_effort)
    .bind(&settings.repos)
    .bind(actor)
    .bind(timestamp::now())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

#[derive(Clone, Debug, sqlx::FromRow)]
struct LinkedSkillRow {
    id: i64,
    name: String,
    description: String,
    visibility: String,
    archived: bool,
    owned: bool,
}

async fn linked_skills(conn: &mut PgConnection, role_id: i64) -> Result<Vec<LinkedSkillRow>> {
    Ok(sqlx::query_as(
        "SELECT skills.id, skills.name, skills.description, skills.visibility, \
                skills.archived_at IS NOT NULL AS archived, \
                COALESCE(skills.role_id = rs.role_id, false) AS owned \
         FROM role_skills rs JOIN skills ON skills.id = rs.skill_id \
         WHERE rs.role_id = $1 ORDER BY skills.name ASC, skills.id ASC",
    )
    .bind(role_id)
    .fetch_all(&mut *conn)
    .await?)
}

async fn ensure_skill_capacity(conn: &mut PgConnection, role_id: i64) -> Result<()> {
    let linked: i64 = sqlx::query_scalar("SELECT count(*) FROM role_skills WHERE role_id = $1")
        .bind(role_id)
        .fetch_one(conn)
        .await?;
    if usize::try_from(linked).unwrap_or(usize::MAX) >= ROLE_SKILLS_MAX {
        return Err(validation_base(format!(
            "This role already has the most skills it can hold ({ROLE_SKILLS_MAX})."
        )));
    }
    Ok(())
}

/// Links one active shared catalog skill to a role. Private catalog skills
/// and skills owned by another role cannot be linked. Returns whether a new
/// link was added.
pub async fn link_role_skill(
    pool: &PgPool,
    role_id: i64,
    skill_oid: &str,
    actor: i64,
) -> Result<bool> {
    let Some(skill_id) = model::Skill::decode_oid(skill_oid.trim()) else {
        return Err(validation(
            "skill_id",
            format!("{skill_oid:?} is not a skill id"),
        ));
    };
    let mut tx = pool.begin().await?;
    touch_role(&mut tx, role_id).await?;
    let name: Option<String> = sqlx::query_scalar(
        "SELECT name FROM skills \
         WHERE id = $1 AND role_id IS NULL AND visibility = 'shared' AND archived_at IS NULL",
    )
    .bind(skill_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(name) = name else {
        return Err(validation(
            "skill_id",
            "only active shared catalog skills can be linked to a role",
        ));
    };
    let (linked, already_linked): (i64, Option<bool>) = sqlx::query_as(
        "SELECT count(*), bool_or(skill_id = $2) FROM role_skills WHERE role_id = $1",
    )
    .bind(role_id)
    .bind(skill_id)
    .fetch_one(&mut *tx)
    .await?;
    if already_linked == Some(true) {
        tx.commit().await?;
        return Ok(false);
    }
    if usize::try_from(linked).unwrap_or(usize::MAX) >= ROLE_SKILLS_MAX {
        return Err(validation_base(format!(
            "This role already has the most skills it can hold ({ROLE_SKILLS_MAX})."
        )));
    }
    let inserted = sqlx::query(
        "INSERT INTO role_skills (role_id, skill_id, created_by_id, created_at) \
         VALUES ($1, $2, $3, $4) ON CONFLICT (role_id, skill_id) DO NOTHING",
    )
    .bind(role_id)
    .bind(skill_id)
    .bind(actor)
    .bind(timestamp::now())
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    if inserted {
        record_revision(
            &mut tx,
            role_id,
            Some(actor),
            "skill_linked",
            json!({ "skill_id": model::Skill::oid(skill_id), "name": name }),
        )
        .await?;
    }
    tx.commit().await?;
    Ok(inserted)
}

/// Removes one skill from a role. If the role owns the skill, archives it;
/// otherwise unlinks the shared catalog skill without modifying it.
pub async fn remove_role_skill(
    pool: &PgPool,
    role_id: i64,
    skill_oid: &str,
    actor: i64,
) -> Result<()> {
    let skill_id =
        model::Skill::decode_oid(skill_oid.trim()).ok_or_else(model::Skill::not_found)?;
    let mut tx = pool.begin().await?;
    touch_role(&mut tx, role_id).await?;
    let row: Option<(String, bool)> = sqlx::query_as(
        "SELECT s.name, COALESCE(s.role_id = $1, false) \
         FROM role_skills rs JOIN skills s ON s.id = rs.skill_id \
         WHERE rs.role_id = $1 AND rs.skill_id = $2",
    )
    .bind(role_id)
    .bind(skill_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((name, owned)) = row else {
        return Err(model::Skill::not_found().into());
    };
    sqlx::query("DELETE FROM role_skills WHERE role_id = $1 AND skill_id = $2")
        .bind(role_id)
        .bind(skill_id)
        .execute(&mut *tx)
        .await?;
    if owned {
        sqlx::query(
            "UPDATE skills SET archived_at = now(), updated_at = now(), \
                 lock_version = lock_version + 1 \
             WHERE id = $1 AND role_id = $2 AND archived_at IS NULL",
        )
        .bind(skill_id)
        .bind(role_id)
        .execute(&mut *tx)
        .await?;
    }
    let action = if owned {
        "skill_deleted"
    } else {
        "skill_unlinked"
    };
    record_revision(
        &mut tx,
        role_id,
        Some(actor),
        action,
        json!({ "skill_id": model::Skill::oid(skill_id), "name": name }),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

// --- skills a role owns ----------------------------------------------------

/// The fields of a skill a role owns. `lock_version` guards an update against
/// a concurrent edit; a create ignores it.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct RoleSkillDraft {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub instructions: Option<String>,
    #[serde(default)]
    pub lock_version: Option<i32>,
}

/// A role-owned skill in full, for the edit form.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct RoleOwnedSkillPayload {
    pub id: String,
    pub name: String,
    pub description: String,
    pub instructions: String,
    pub lock_version: i32,
    pub updated_at: String,
}

impl From<Skill> for RoleOwnedSkillPayload {
    fn from(skill: Skill) -> Self {
        Self {
            id: skill.oid(),
            name: skill.name,
            description: skill.description,
            instructions: skill.content,
            lock_version: skill.lock_version,
            updated_at: skill.updated_at,
        }
    }
}

fn skill_draft(write: &RoleSkillDraft) -> SkillDraft {
    SkillDraft {
        name: write.name.clone(),
        description: write.description.clone(),
        content: write.instructions.clone(),
        visibility: Some("private".to_owned()),
        listed_in_prompt: Some(false),
        lock_version: write.lock_version,
        lock_version_supplied: write.lock_version.is_some(),
    }
}

fn skill_write_error(error: SkillWriteError) -> PrincipalError {
    match error {
        SkillWriteError::Invalid(errors) => errors.into(),
        SkillWriteError::Missing => model::Skill::not_found().into(),
        SkillWriteError::Error(error) => error.into(),
        SkillWriteError::Stale => validation_base(
            "This skill was changed by someone else. Reload it and apply your edit again.",
        ),
        SkillWriteError::Conflicts => validation("name", "has already been taken"),
    }
}

/// The active skill `skill_oid` names, when `role_id` owns it.
async fn owned_skill(conn: &mut PgConnection, role_id: i64, skill_oid: &str) -> Result<Skill> {
    let id = model::Skill::decode_oid(skill_oid).ok_or_else(model::Skill::not_found)?;
    let owned: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM skills \
         WHERE id = $1 AND role_id = $2 AND archived_at IS NULL)",
    )
    .bind(id)
    .bind(role_id)
    .fetch_one(&mut *conn)
    .await?;
    if !owned {
        return Err(model::Skill::not_found().into());
    }
    Ok(skill_by_id(conn, id)
        .await?
        .ok_or_else(model::Skill::not_found)?)
}

pub async fn show_role_skill(
    conn: &mut PgConnection,
    role_id: i64,
    skill_oid: &str,
) -> Result<RoleOwnedSkillPayload> {
    Ok(owned_skill(conn, role_id, skill_oid).await?.into())
}

/// Creates a skill that belongs to the role and links it in one transaction.
/// The skill is private and stays out of the catalog.
pub async fn create_role_skill(
    pool: &PgPool,
    role_id: i64,
    write: &RoleSkillDraft,
    actor: i64,
) -> Result<RoleOwnedSkillPayload> {
    let mut tx = begin_write(pool).await?;
    touch_role(&mut tx, role_id).await?;
    ensure_skill_capacity(&mut tx, role_id).await?;
    let skill = create_skill_in(&mut tx, actor, skill_draft(write), &[], &[])
        .await
        .map_err(skill_write_error)?;
    sqlx::query("UPDATE skills SET role_id = $2 WHERE id = $1")
        .bind(skill.id)
        .bind(role_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO role_skills (role_id, skill_id, created_by_id, created_at) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(role_id)
    .bind(skill.id)
    .bind(actor)
    .bind(timestamp::now())
    .execute(&mut *tx)
    .await?;
    record_revision(
        &mut tx,
        role_id,
        Some(actor),
        "skill_created",
        json!({ "skill_id": skill.oid(), "name": skill.name }),
    )
    .await?;
    tx.commit().await?;
    Ok(skill.into())
}

pub async fn update_role_skill(
    pool: &PgPool,
    role_id: i64,
    skill_oid: &str,
    write: &RoleSkillDraft,
    actor: i64,
) -> Result<RoleOwnedSkillPayload> {
    let mut tx = begin_write(pool).await?;
    touch_role(&mut tx, role_id).await?;
    let skill = owned_skill(&mut tx, role_id, skill_oid).await?;
    let updated = update_skill_in(&mut tx, &skill, skill_draft(write), None, None)
        .await
        .map_err(skill_write_error)?;
    record_revision(
        &mut tx,
        role_id,
        Some(actor),
        "skill_updated",
        json!({ "skill_id": updated.oid(), "name": updated.name }),
    )
    .await?;
    tx.commit().await?;
    Ok(updated.into())
}

/// Appends one entry to a role's history.
pub async fn record_revision(
    conn: &mut PgConnection,
    role_id: i64,
    actor: Option<i64>,
    action: &str,
    detail: Value,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO role_revisions (role_id, actor_user_id, action, detail, created_at) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(role_id)
    .bind(actor)
    .bind(action)
    .bind(detail)
    .bind(timestamp::now())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// [`record_revision`] on its own connection, for changes made by the
/// existing grant and role functions.
pub async fn record_revision_on(
    pool: &PgPool,
    role_id: i64,
    actor: Option<i64>,
    action: &str,
    detail: Value,
) -> Result<()> {
    let mut conn = pool.acquire().await?;
    record_revision(&mut conn, role_id, actor, action, detail).await
}

/// What a role's history stores for its settings and skills.
async fn snapshot(
    conn: &mut PgConnection,
    role_id: i64,
    name: Option<&str>,
    team_id: Option<i64>,
) -> Result<Value> {
    let settings = settings_row(conn, role_id).await?;
    let skills = linked_skills(conn, role_id).await?;
    Ok(json!({
        "name": name,
        "team_id": team_id.map(model::Team::oid),
        "description": settings.description,
        "harness": settings.harness,
        "model": settings.model,
        "reasoning_effort": settings.reasoning_effort,
        "repos": settings.repos,
        "skills": skills.iter().map(|skill| json!({
            "id": model::Skill::oid(skill.id),
            "name": skill.name,
        })).collect::<Vec<_>>(),
    }))
}

/// The top-level keys whose values differ between two snapshots.
fn changed_keys(before: &Value, after: &Value) -> Vec<String> {
    let (Some(before), Some(after)) = (before.as_object(), after.as_object()) else {
        return Vec::new();
    };
    after
        .iter()
        .filter(|(key, value)| before.get(*key) != Some(value))
        .map(|(key, _)| key.clone())
        .collect()
}

async fn resolve_team(conn: &mut PgConnection, oid: &str) -> Result<i64> {
    let id = model::Team::decode_oid(oid.trim());
    sqlx::query_scalar("SELECT id FROM teams WHERE id = $1 FOR KEY SHARE")
        .bind(id)
        .fetch_optional(conn)
        .await?
        .ok_or_else(|| validation("team_id", "does not identify an existing team"))
}

/// Creates a Console role with optional identity, labels, team, and settings.
pub async fn create_console_role(
    pool: &PgPool,
    write: &ConsoleRoleWrite,
    creator: i64,
) -> Result<ConsoleRoleDetailPayload> {
    let foreign_id = clean(&write.foreign_id);
    let name = validated_name(
        write.name.as_ref().and_then(|value| value.as_deref()),
        foreign_id.is_some(),
    )?;
    let labels = Value::Object(write.labels.clone().unwrap_or_default());
    let settings = merged_settings(
        &SettingsRow {
            repos: json!([]),
            ..SettingsRow::default()
        },
        write,
    )?;
    let mut tx = pool.begin().await?;
    validate_role_fields(&mut tx, None, foreign_id.as_deref(), &labels).await?;
    let team_id = match &write.team_id {
        Some(Some(oid)) => Some(resolve_team(&mut tx, oid).await?),
        _ => None,
    };
    let now = timestamp::now();
    let role_id: i64 = sqlx::query_scalar(
        "INSERT INTO roles (foreign_id, name, labels, assign_by_default, team_id, \
           created_by_id, created_at, updated_at) \
         VALUES ($1, $2, $3, false, $4, $5, $6, $6) RETURNING id",
    )
    .bind(&foreign_id)
    .bind(&name)
    .bind(&labels)
    .bind(team_id)
    .bind(creator)
    .bind(now)
    .fetch_one(&mut *tx)
    .await?;
    if let Some(permissions) = &write.slack_channel_permissions {
        replace_permissions_in_tx(
            &mut tx,
            Grantee::Role(role_id),
            permissions.as_deref().unwrap_or_default(),
            false,
        )
        .await?;
    }
    save_settings(&mut tx, role_id, &settings, creator).await?;
    let after = snapshot(&mut tx, role_id, name.as_deref(), team_id).await?;
    record_revision(
        &mut tx,
        role_id,
        Some(creator),
        "created",
        json!({ "after": after }),
    )
    .await?;
    tx.commit().await?;
    show_console_role(pool, role_id, None).await
}

/// Applies a Console role write (identity, labels, team, settings) and records
/// profile changes in the role's revision history.
pub async fn update_console_role(
    pool: &PgPool,
    role_id: i64,
    write: &ConsoleRoleWrite,
    actor: i64,
) -> Result<ConsoleRoleDetailPayload> {
    let mut tx = pool.begin().await?;
    let row: RoleRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ROLE_COLUMNS} FROM roles WHERE id = $1 FOR UPDATE"
    )))
    .bind(role_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(model::Role::not_found)?;
    let before = snapshot(&mut tx, role_id, row.name.as_deref(), row.team_id).await?;
    let has_foreign_id = row
        .foreign_id
        .as_deref()
        .is_some_and(|id| !id.trim().is_empty());
    let name = match &write.name {
        Some(value) => validated_name(value.as_deref(), has_foreign_id)?,
        None => row.name.clone(),
    };
    let labels = match &write.labels {
        Some(map) => Value::Object(map.clone()),
        None => row.labels.clone(),
    };
    let team_id = match &write.team_id {
        Some(Some(oid)) => Some(resolve_team(&mut tx, oid).await?),
        Some(None) => None,
        None => row.team_id,
    };
    if team_id.is_some() && row.assign_by_default {
        return Err(validation(
            "team_id",
            "a default role cannot be assigned to a team",
        ));
    }
    let current = settings_row(&mut tx, role_id).await?;
    let settings = merged_settings(&current, write)?;
    if settings != current {
        save_settings(&mut tx, role_id, &settings, actor).await?;
    }
    if let Some(permissions) = &write.slack_channel_permissions {
        replace_permissions_in_tx(
            &mut tx,
            Grantee::Role(role_id),
            permissions.as_deref().unwrap_or_default(),
            false,
        )
        .await?;
    }
    let after = snapshot(&mut tx, role_id, name.as_deref(), team_id).await?;
    let changed = changed_keys(&before, &after);
    let row_changed = name != row.name || labels != row.labels || team_id != row.team_id;
    if row_changed || !changed.is_empty() {
        sqlx::query(
            "UPDATE roles SET name = $2, labels = $3, team_id = $4, updated_at = $5 WHERE id = $1",
        )
        .bind(role_id)
        .bind(&name)
        .bind(&labels)
        .bind(team_id)
        .bind(timestamp::now())
        .execute(&mut *tx)
        .await?;
    }
    if !changed.is_empty() {
        record_revision(
            &mut tx,
            role_id,
            Some(actor),
            "updated",
            json!({ "changed": changed, "before": before, "after": after }),
        )
        .await?;
    }
    tx.commit().await?;
    show_console_role(pool, role_id, None).await
}

// --- runtime bindings ------------------------------------------------------

/// The surface to bind. Exactly one reference is required.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct RoleBindingWrite {
    pub principal_id: Option<String>,
    pub slack_channel_id: Option<String>,
}

enum BindingTarget {
    Principal(Option<i64>),
    SlackChannel(String),
}

fn parse_binding(write: &RoleBindingWrite) -> Result<BindingTarget> {
    let principal = clean(&write.principal_id);
    let channel = clean(&write.slack_channel_id);
    if principal.is_some() == channel.is_some() {
        return Err(validation_base(
            "give exactly one of principal_id, slack_channel_id",
        ));
    }
    if let Some(oid) = principal {
        return Ok(BindingTarget::Principal(model::Principal::decode_oid(&oid)));
    }
    let channel = channel.unwrap_or_default().to_uppercase();
    if !SLACK_CHANNEL_ID.is_match(&channel) {
        return Err(validation("slack_channel_id", "is not a Slack channel id"));
    }
    Ok(BindingTarget::SlackChannel(channel))
}

/// The canonical principal for Slack channel `channel`, if one exists.
async fn slack_channel_principal<'e>(
    executor: impl PgExecutor<'e>,
    channel: &str,
    for_update: bool,
) -> Result<Option<i64>> {
    let suffix = if for_update { " FOR NO KEY UPDATE" } else { "" };
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT id FROM principals WHERE kind = 'slack_channel' AND slack_channel_id = $1 \
         ORDER BY id LIMIT 1{suffix}"
    )))
    .bind(channel)
    .fetch_optional(executor)
    .await?)
}

static SLACK_CHANNEL_ID: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"^[CG][A-Z0-9]{8,}$").expect("valid regex"));

/// Binds a runtime surface to a role. For a Slack channel, binds its single
/// canonical principal (`slack-channel-<channel_id>`), creating it if none
/// exists yet. Returns whether a new assignment was added.
pub async fn add_role_binding(
    pool: &PgPool,
    role_id: i64,
    write: &RoleBindingWrite,
    actor: i64,
) -> Result<bool> {
    let target = parse_binding(write)?;
    if let BindingTarget::SlackChannel(ref channel) = target
        && slack_channel_principal(pool, channel, false)
            .await?
            .is_none()
    {
        // Check that the role exists before creating a channel principal.
        let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM roles WHERE id = $1)")
            .bind(role_id)
            .fetch_one(pool)
            .await?;
        if !exists {
            return Err(model::Role::not_found().into());
        }
        // The agent has not been used in the channel yet. Create its canonical
        // principal (`centaur_iron_control::principal`), so the first message
        // finds the role.
        let foreign_id = format!("slack-channel-{}", channel.to_lowercase());
        let write = PrincipalWrite {
            foreign_id: Some(foreign_id.clone()),
            name: Some(Some(format!("Slack Channel {channel}"))),
            kind: Some(Some("slack_channel".to_owned())),
            slack_channel_id: Some(Some(channel.clone())),
            ..PrincipalWrite::default()
        };
        upsert_principal(pool, &foreign_id, &write, actor).await?;
    }
    let mut tx = pool.begin().await?;
    touch_role(&mut tx, role_id).await?;
    let principal_id = match target {
        BindingTarget::Principal(id) => sqlx::query_scalar(
            "SELECT id FROM principals WHERE id = $1 AND kind = ANY($2) FOR NO KEY UPDATE",
        )
        .bind(id)
        .bind(SURFACE_KINDS)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(model::Principal::not_found)?,
        BindingTarget::SlackChannel(ref channel) => {
            slack_channel_principal(&mut *tx, channel, true)
                .await?
                .ok_or_else(model::Principal::not_found)?
        }
    };
    let inserted = sqlx::query(
        "INSERT INTO principal_roles (principal_id, role_id, created_at, updated_at) \
         VALUES ($1, $2, $3, $3) ON CONFLICT (principal_id, role_id) DO NOTHING",
    )
    .bind(principal_id)
    .bind(role_id)
    .bind(timestamp::now())
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    if inserted {
        let detail = binding_detail(&mut tx, principal_id).await?;
        record_revision(&mut tx, role_id, Some(actor), "binding_added", detail).await?;
    }
    tx.commit().await?;
    Ok(inserted)
}

/// Removes the role from a surface principal.
pub async fn remove_role_binding(
    pool: &PgPool,
    role_id: i64,
    principal_oid: &str,
    actor: i64,
) -> Result<()> {
    let principal_id = model::Principal::decode_oid(principal_oid.trim())
        .ok_or_else(model::Principal::not_found)?;
    let mut tx = pool.begin().await?;
    touch_role(&mut tx, role_id).await?;
    let removed = sqlx::query(
        "DELETE FROM principal_roles pr USING principals p \
         WHERE pr.principal_id = p.id AND pr.principal_id = $1 \
           AND pr.role_id = $2 AND p.kind = ANY($3)",
    )
    .bind(principal_id)
    .bind(role_id)
    .bind(SURFACE_KINDS)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if removed == 0 {
        return Err(model::PrincipalRole::not_found().into());
    }
    let detail = binding_detail(&mut tx, principal_id).await?;
    record_revision(&mut tx, role_id, Some(actor), "binding_removed", detail).await?;
    tx.commit().await?;
    Ok(())
}

async fn binding_detail(conn: &mut PgConnection, principal_id: i64) -> Result<Value> {
    let row: Option<(Option<String>, Option<String>, String)> =
        sqlx::query_as("SELECT foreign_id, name, kind FROM principals WHERE id = $1")
            .bind(principal_id)
            .fetch_optional(&mut *conn)
            .await?;
    let (foreign_id, name, kind) = row.unwrap_or((None, None, "unknown".to_owned()));
    Ok(json!({
        "principal_id": model::Principal::oid(principal_id),
        "foreign_id": foreign_id,
        "name": name,
        "kind": kind,
    }))
}

// --- reads -----------------------------------------------------------------

#[derive(Clone, Debug, sqlx::FromRow)]
struct BindingRow {
    id: i64,
    foreign_id: Option<String>,
    name: Option<String>,
    kind: String,
    slack_channel_id: Option<String>,
    slack_channel_name: Option<String>,
}

fn build_console_role(
    row: &RoleRow,
    team: Option<RoleTeamSummary>,
    permissions: &[PermissionRow],
    settings: SettingsRow,
) -> ConsoleRolePayload {
    ConsoleRolePayload {
        role: RolePayload {
            id: model::Role::oid(row.id),
            team,
            foreign_id: row.foreign_id.clone(),
            name: row.name.clone(),
            labels: row.labels.clone(),
            slack_channel_permissions: permissions_payload(permissions, false),
            created_at: row.created_at,
            updated_at: row.updated_at,
        },
        assign_by_default: row.assign_by_default,
        description: settings.description,
        harness: settings.harness,
        model: settings.model,
        reasoning_effort: settings.reasoning_effort,
        repos: repos_from(&settings.repos),
    }
}

/// Renders a page of Console roles in three batch queries (no N+1).
pub async fn console_role_payloads(
    pool: &PgPool,
    rows: &[RoleRow],
) -> Result<Vec<ConsoleRolePayload>> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let role_ids: Vec<i64> = rows.iter().map(|row| row.id).collect();
    let team_ids: Vec<i64> = rows.iter().filter_map(|row| row.team_id).collect();

    let settings_rows: Vec<RoleSettingsRow> = sqlx::query_as(
        "SELECT role_id, description, harness, model, reasoning_effort, repos \
         FROM role_settings WHERE role_id = ANY($1)",
    )
    .bind(&role_ids)
    .fetch_all(pool)
    .await?;
    let mut settings_by_role: HashMap<i64, SettingsRow> = settings_rows
        .into_iter()
        .map(|row| (row.role_id, row.settings))
        .collect();

    let mut teams_by_id: HashMap<i64, RoleTeamSummary> = HashMap::new();
    if !team_ids.is_empty() {
        let team_rows: Vec<(i64, String, String)> =
            sqlx::query_as("SELECT id, name, slug FROM teams WHERE id = ANY($1)")
                .bind(&team_ids)
                .fetch_all(pool)
                .await?;
        for (id, name, slug) in team_rows {
            teams_by_id.insert(id, RoleTeamSummary { id, name, slug });
        }
    }

    let permission_rows: Vec<PermissionRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {PERMISSION_COLUMNS} FROM slack_channel_permissions \
         WHERE role_id = ANY($1) ORDER BY channel_id, id"
    )))
    .bind(&role_ids)
    .fetch_all(pool)
    .await?;
    let mut perms_by_role: HashMap<i64, Vec<PermissionRow>> = HashMap::new();
    for perm in permission_rows {
        if let Some(role_id) = perm.role_id {
            perms_by_role.entry(role_id).or_default().push(perm);
        }
    }

    Ok(rows
        .iter()
        .map(|row| {
            let team = row.team_id.and_then(|id| teams_by_id.get(&id).cloned());
            let perms = perms_by_role.get(&row.id).map(Vec::as_slice).unwrap_or(&[]);
            let settings = settings_by_role.remove(&row.id).unwrap_or_default();
            build_console_role(row, team, perms, settings)
        })
        .collect())
}

pub async fn show_console_role(
    pool: &PgPool,
    role_id: i64,
    viewer_id: Option<i64>,
) -> Result<ConsoleRoleDetailPayload> {
    let mut conn = role_snapshot(pool).await?;
    let row: RoleRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ROLE_COLUMNS} FROM roles WHERE {VISIBLE_ROLES} AND id = $2"
    )))
    .bind(viewer_id)
    .bind(role_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(model::Role::not_found)?;
    let team = team_summary(&mut *conn, row.team_id).await?;
    let permissions: Vec<PermissionRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {PERMISSION_COLUMNS} FROM slack_channel_permissions \
         WHERE role_id = $1 ORDER BY channel_id, id"
    )))
    .bind(role_id)
    .fetch_all(&mut *conn)
    .await?;
    let settings = settings_row(&mut conn, role_id).await?;
    let skills = linked_skills(&mut conn, role_id).await?;
    let bindings: Vec<BindingRow> = sqlx::query_as(
        "SELECT p.id, p.foreign_id, p.name, p.kind, p.slack_channel_id, \
           (SELECT c.name FROM slack_bot_channels c \
              WHERE c.channel_id = p.slack_channel_id AND c.private = false \
              ORDER BY c.channel_id LIMIT 1) AS slack_channel_name \
         FROM principal_roles pr JOIN principals p ON p.id = pr.principal_id \
         WHERE pr.role_id = $1 AND p.kind = ANY($2) ORDER BY pr.id",
    )
    .bind(role_id)
    .bind(SURFACE_KINDS)
    .fetch_all(&mut *conn)
    .await?;
    conn.commit().await?;
    Ok(ConsoleRoleDetailPayload {
        role: build_console_role(&row, team, &permissions, settings),
        skills: skills
            .into_iter()
            .map(|skill| RoleSkillPayload {
                id: model::Skill::oid(skill.id),
                name: skill.name,
                description: skill.description,
                visibility: skill.visibility,
                archived: skill.archived,
                owned: skill.owned,
            })
            .collect(),
        bindings: bindings
            .into_iter()
            .map(|binding| RoleBindingPayload {
                principal_id: model::Principal::oid(binding.id),
                foreign_id: binding.foreign_id,
                name: binding.name,
                kind: binding.kind,
                slack_channel_id: binding.slack_channel_id,
                slack_channel_name: binding.slack_channel_name,
            })
            .collect(),
    })
}

/// A role's history, newest first.
pub async fn role_history<'e>(
    executor: impl PgExecutor<'e>,
    role_id: i64,
    limit: i64,
) -> Result<Vec<RoleRevisionPayload>> {
    Ok(sqlx::query_as(
        "SELECT rr.id, rr.action, rr.detail, u.email AS actor_email, rr.created_at \
         FROM role_revisions rr LEFT JOIN users u ON u.id = rr.actor_user_id \
         WHERE rr.role_id = $1 ORDER BY rr.id DESC LIMIT $2",
    )
    .bind(role_id)
    .bind(limit.clamp(1, 500))
    .fetch_all(executor)
    .await?)
}

// --- session resolution ----------------------------------------------------

/// One skill a role gives a session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionRoleSkill {
    pub name: String,
    pub description: String,
}

/// What a principal's roles contribute to a session that runs as it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionRoleProfile {
    /// The role the run settings came from, when one sets any.
    pub role_id: Option<String>,
    pub role_name: Option<String>,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub repos: Vec<String>,
    pub skills: Vec<SessionRoleSkill>,
}

impl SessionRoleProfile {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Resolves the role profile for a principal named by `prn_...` id or
/// `foreign_id`.
///
/// Run settings come from one role: the most recently assigned role that the
/// principal holds directly and that sets any, falling back to a default role
/// that does. Skills are the union of every role the principal holds and
/// every default role.
pub async fn session_role_profile(
    pool: &PgPool,
    principal_ident: &str,
) -> Result<SessionRoleProfile> {
    let ident = principal_ident.trim();
    let principal_id: Option<i64> = match model::Principal::decode_oid(ident) {
        Some(id) => Some(id),
        None if ident.is_empty() => None,
        None => {
            sqlx::query_scalar("SELECT id FROM principals WHERE foreign_id = $1")
                .bind(ident)
                .fetch_optional(pool)
                .await?
        }
    };
    let Some(principal_id) = principal_id else {
        return Ok(SessionRoleProfile::default());
    };
    let mut profile = SessionRoleProfile::default();
    #[allow(clippy::type_complexity)]
    let settings: Option<(
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Value,
    )> = sqlx::query_as(
        "SELECT roles.id, roles.name, rs.harness, rs.model, rs.reasoning_effort, rs.repos \
         FROM roles JOIN role_settings rs ON rs.role_id = roles.id \
         LEFT JOIN principal_roles pr ON pr.role_id = roles.id AND pr.principal_id = $1 \
         WHERE (pr.id IS NOT NULL OR roles.assign_by_default) \
           AND (rs.harness IS NOT NULL OR rs.model IS NOT NULL \
                OR rs.reasoning_effort IS NOT NULL OR jsonb_array_length(rs.repos) > 0) \
         ORDER BY roles.assign_by_default ASC, pr.id DESC NULLS LAST, roles.id DESC LIMIT 1",
    )
    .bind(principal_id)
    .fetch_optional(pool)
    .await?;
    if let Some((role_id, name, harness, model_name, reasoning_effort, repos)) = settings {
        profile.role_id = Some(model::Role::oid(role_id));
        profile.role_name = name;
        profile.harness = harness;
        profile.model = model_name;
        profile.reasoning_effort = reasoning_effort;
        profile.repos = repos_from(&repos);
    }
    let skills: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT DISTINCT skills.id, skills.name, skills.description \
         FROM role_skills rs JOIN skills ON skills.id = rs.skill_id \
         JOIN effective_principal_roles epr ON epr.role_id = rs.role_id \
         WHERE skills.archived_at IS NULL AND epr.principal_id = $1 \
         ORDER BY skills.name ASC, skills.id ASC",
    )
    .bind(principal_id)
    .fetch_all(pool)
    .await?;
    profile.skills = skills
        .into_iter()
        .map(|(_, name, description)| SessionRoleSkill { name, description })
        .collect();
    Ok(profile)
}

impl From<PrincipalError> for crate::Error {
    fn from(error: PrincipalError) -> Self {
        match error {
            PrincipalError::Database(error) => Self::Database(error),
            PrincipalError::Encryption(error) => Self::Encryption(error),
            PrincipalError::NotFound(message) => Self::NotFound(message),
            PrincipalError::BadRequest(message) | PrincipalError::Internal(message) => {
                Self::InvalidData(message)
            }
            PrincipalError::Validation(errors) => Self::InvalidData(format!("{errors:?}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_references_must_be_owner_slash_name() {
        assert!(valid_repo("acme/widgets"));
        assert!(valid_repo("acme/widgets.js"));
        assert!(!valid_repo("widgets"));
        assert!(!valid_repo("acme/widgets/extra"));
        assert!(!valid_repo("acme/wid gets"));
        assert!(!valid_repo("/widgets"));
    }

    #[test]
    fn settings_merge_keeps_absent_fields_and_clears_nulls() {
        let current = SettingsRow {
            description: Some("Reviews pull requests".to_owned()),
            harness: Some("codex".to_owned()),
            model: Some("model-a".to_owned()),
            reasoning_effort: None,
            repos: json!(["acme/widgets"]),
        };
        let write: ConsoleRoleWrite =
            serde_json::from_value(json!({ "model": null, "reasoning_effort": "high" })).unwrap();
        let merged = merged_settings(&current, &write).unwrap();
        assert_eq!(merged.harness.as_deref(), Some("codex"));
        assert_eq!(merged.model, None);
        assert_eq!(merged.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(merged.repos, json!(["acme/widgets"]));
    }

    #[test]
    fn settings_merge_rejects_unknown_values() {
        let write: ConsoleRoleWrite = serde_json::from_value(json!({
            "harness": "abacus",
            "reasoning_effort": "extreme",
            "repos": ["not a repo"],
        }))
        .unwrap();
        let error = merged_settings(
            &SettingsRow {
                repos: json!([]),
                ..SettingsRow::default()
            },
            &write,
        )
        .unwrap_err();
        let PrincipalError::Validation(errors) = error else {
            panic!("expected validation errors");
        };
        let attributes: Vec<&str> = errors.entries().map(|(attribute, _)| attribute).collect();
        assert_eq!(attributes, ["harness", "reasoning_effort", "repos"]);
    }

    #[test]
    fn changed_keys_names_only_what_differs() {
        let before = json!({ "name": "a", "model": null, "repos": [] });
        let after = json!({ "name": "a", "model": "m", "repos": [] });
        assert_eq!(changed_keys(&before, &after), ["model"]);
    }
}
