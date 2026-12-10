//! Human ownership and Console visibility for roles.

use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgExecutor, PgPool};
use time::PrimitiveDateTime;

use crate::FieldErrors;
use crate::areas::principals::{PrincipalError, Result, present};
use crate::model::{ConsoleModel, Role, Team, User};
use crate::timestamp;

pub const TEAM_NAME_MAX_CHARS: usize = 120;
pub const TEAM_DESCRIPTION_MAX_CHARS: usize = 2000;

#[derive(Clone, Debug, Default, Deserialize)]
pub struct TeamWrite {
    #[serde(default, deserialize_with = "present")]
    pub name: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    pub slug: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    pub description: Option<Option<String>>,
}

#[derive(Clone, Debug, sqlx::FromRow)]
struct TeamRow {
    id: i64,
    slug: String,
    name: String,
    description: Option<String>,
}

#[derive(Clone, Debug, Serialize, sqlx::FromRow, PartialEq, Eq)]
pub struct RoleTeamSummary {
    #[serde(serialize_with = "serialize_oid::<Team, _>")]
    pub id: i64,
    pub slug: String,
    pub name: String,
}

fn serialize_oid<M: ConsoleModel, S: serde::Serializer>(
    id: &i64,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    serializer.serialize_str(&M::oid(*id))
}

#[derive(Serialize, sqlx::FromRow)]
pub struct TeamPayload {
    #[serde(flatten)]
    #[sqlx(flatten)]
    pub team: RoleTeamSummary,
    pub description: Option<String>,
    pub member_count: i64,
    pub role_count: i64,
    #[serde(with = "crate::timestamp::primitive")]
    pub created_at: PrimitiveDateTime,
    #[serde(with = "crate::timestamp::primitive")]
    pub updated_at: PrimitiveDateTime,
}

#[derive(Serialize)]
pub struct TeamMember {
    pub user_id: String,
    pub email: String,
    pub name: Option<String>,
    #[serde(with = "crate::timestamp::primitive")]
    pub added_at: PrimitiveDateTime,
}

#[derive(Serialize, sqlx::FromRow)]
pub struct TeamRole {
    #[serde(serialize_with = "serialize_oid::<Role, _>")]
    pub id: i64,
    pub name: Option<String>,
    pub description: Option<String>,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub skill_count: i64,
    pub binding_count: i64,
}

#[derive(Serialize)]
pub struct TeamDetail {
    #[serde(flatten)]
    pub team: TeamPayload,
    pub members: Vec<TeamMember>,
    pub roles: Vec<TeamRole>,
}

pub async fn team_summary<'e, E>(
    executor: E,
    id: Option<i64>,
) -> crate::Result<Option<RoleTeamSummary>>
where
    E: PgExecutor<'e>,
{
    let Some(id) = id else {
        return Ok(None);
    };
    Ok(
        sqlx::query_as("SELECT id, slug, name FROM teams WHERE id = $1")
            .bind(id)
            .fetch_optional(executor)
            .await?,
    )
}

pub async fn has_membership(pool: &PgPool, user_id: i64) -> crate::Result<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM team_members WHERE user_id = $1)")
            .bind(user_id)
            .fetch_one(pool)
            .await?,
    )
}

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

pub(crate) async fn resolve_team(conn: &mut PgConnection, oid: &str) -> Result<i64> {
    let id = Team::decode_oid(oid.trim());
    sqlx::query_scalar("SELECT id FROM teams WHERE id = $1 FOR KEY SHARE")
        .bind(id)
        .fetch_optional(conn)
        .await?
        .ok_or_else(|| validation("team_id", "does not identify an existing team"))
}

const TEAMS: &str = "\
    SELECT t.id, t.slug, t.name, t.description, t.created_at, t.updated_at, \
           (SELECT count(*) FROM team_members tm WHERE tm.team_id = t.id) AS member_count, \
           (SELECT count(*) FROM roles r WHERE r.team_id = t.id) AS role_count \
    FROM teams t WHERE ($1::bigint IS NULL OR EXISTS ( \
        SELECT 1 FROM team_members tm WHERE tm.team_id = t.id AND tm.user_id = $1 \
    ))";

/// A missing viewer id means the caller has Console admin access.
pub async fn list_teams(pool: &PgPool, viewer_id: Option<i64>) -> Result<Vec<TeamPayload>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{TEAMS} ORDER BY lower(t.name), t.id"
    )))
    .bind(viewer_id)
    .fetch_all(pool)
    .await?)
}

async fn team_payload(
    conn: &mut PgConnection,
    id: i64,
    viewer_id: Option<i64>,
) -> Result<TeamPayload> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!("{TEAMS} AND t.id = $2")))
        .bind(viewer_id)
        .bind(id)
        .fetch_optional(conn)
        .await?
        .ok_or_else(|| Team::not_found().into())
}

pub async fn show_team(pool: &PgPool, id: i64, viewer_id: Option<i64>) -> Result<TeamDetail> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    let team = team_payload(&mut tx, id, viewer_id).await?;
    let members: Vec<(i64, String, Option<String>, PrimitiveDateTime)> = sqlx::query_as(
        "SELECT u.id, u.email, u.name, tm.created_at \
         FROM team_members tm JOIN users u ON u.id = tm.user_id \
         WHERE tm.team_id = $1 ORDER BY lower(u.email), u.id",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    let roles: Vec<TeamRole> = sqlx::query_as(
        "SELECT r.id, r.name, NULL::text AS description, NULL::text AS harness, NULL::text AS model, \
                NULL::text AS reasoning_effort, 0::bigint AS skill_count, \
                (SELECT count(*) FROM principal_roles pr WHERE pr.role_id = r.id) AS binding_count \
         FROM roles r \
         WHERE r.team_id = $1 ORDER BY r.name NULLS LAST, r.id",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(TeamDetail {
        team,
        members: members
            .into_iter()
            .map(|(user_id, email, name, added_at)| TeamMember {
                user_id: User::oid(user_id),
                email,
                name,
                added_at,
            })
            .collect(),
        roles,
    })
}

fn slug_from_name(name: &str) -> String {
    name.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_ascii_lowercase()
        .chars()
        .take(63)
        .collect::<String>()
        .trim_end_matches('-')
        .to_owned()
}

fn validation(field: &str, message: &str) -> PrincipalError {
    let mut errors = FieldErrors::new();
    errors.add(field, message);
    errors.into()
}

fn team_write_error(error: sqlx::Error) -> PrincipalError {
    match error
        .as_database_error()
        .and_then(|error| error.constraint())
    {
        Some("idx_teams_slug") => validation("slug", "has already been taken"),
        Some("idx_teams_lower_name") => validation("name", "has already been taken"),
        Some("roles_team_id_fkey") => {
            validation("base", "reassign or delete this team's roles first")
        }
        _ => error.into(),
    }
}

fn clean_description(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn validate(name: &str, slug: &str, description: Option<&str>) -> Result<()> {
    let mut errors = FieldErrors::new();
    if name.is_empty() {
        errors.add("name", "can't be blank");
    } else if name.chars().count() > TEAM_NAME_MAX_CHARS {
        errors.add(
            "name",
            format!("is too long (maximum is {TEAM_NAME_MAX_CHARS} characters)"),
        );
    }
    let mut bytes = slug.bytes();
    if slug.len() > 63
        || !bytes
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        || !bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        errors.add(
            "slug",
            "must start with a lowercase letter or number and contain at most 63 lowercase letters, numbers, or hyphens",
        );
    }
    if description.is_some_and(|text| text.chars().count() > TEAM_DESCRIPTION_MAX_CHARS) {
        errors.add(
            "description",
            format!("is too long (maximum is {TEAM_DESCRIPTION_MAX_CHARS} characters)"),
        );
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.into())
    }
}

pub async fn create_team(pool: &PgPool, write: &TeamWrite, actor: i64) -> Result<TeamPayload> {
    let name = write
        .name
        .as_ref()
        .and_then(|value| value.as_deref())
        .unwrap_or_default()
        .trim();
    let slug = match &write.slug {
        Some(Some(value)) => value.trim().to_owned(),
        Some(None) => String::new(),
        None => slug_from_name(name),
    };
    let description = clean_description(write.description.as_ref().and_then(|d| d.as_deref()));
    validate(name, &slug, description.as_deref())?;
    let mut tx = pool.begin().await?;
    let sql = crate::write::insert_returning_sql(
        Team::TABLE,
        &["name", "slug", "description", "created_by_id"],
        "id",
    );
    let id: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(name)
        .bind(slug)
        .bind(description.as_deref())
        .bind(actor)
        .fetch_one(&mut *tx)
        .await
        .map_err(team_write_error)?;
    let team = team_payload(&mut tx, id, None).await?;
    tx.commit().await?;
    Ok(team)
}

pub async fn update_team(pool: &PgPool, id: i64, write: &TeamWrite) -> Result<TeamPayload> {
    let mut tx = pool.begin().await?;
    let row: TeamRow =
        sqlx::query_as("SELECT id, name, slug, description FROM teams WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(Team::not_found)?;
    let name = match &write.name {
        Some(Some(value)) => value.trim(),
        Some(None) => "",
        None => &row.name,
    };
    let slug = match &write.slug {
        Some(Some(value)) => value.trim(),
        Some(None) => "",
        None => &row.slug,
    };
    let description = match &write.description {
        Some(value) => clean_description(value.as_deref()),
        None => row.description,
    };
    validate(name, slug, description.as_deref())?;
    let sql = crate::write::update_changed_sql(Team::TABLE, &["name", "slug", "description"]);
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(name)
        .bind(slug)
        .bind(description.as_deref())
        .bind(row.id)
        .execute(&mut *tx)
        .await
        .map_err(team_write_error)?;
    let team = team_payload(&mut tx, id, None).await?;
    tx.commit().await?;
    Ok(team)
}

pub async fn delete_team(pool: &PgPool, id: i64) -> Result<()> {
    let deleted = sqlx::query("DELETE FROM teams WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await
        .map_err(team_write_error)?;
    if deleted.rows_affected() == 0 {
        return Err(Team::not_found().into());
    }
    Ok(())
}

pub async fn add_member(
    pool: &PgPool,
    team_id: i64,
    email: &str,
    actor: i64,
) -> Result<TeamMember> {
    let mut tx = pool.begin().await?;
    sqlx::query_scalar::<_, i64>("SELECT id FROM teams WHERE id = $1 FOR KEY SHARE")
        .bind(team_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(Team::not_found)?;
    let (user_id, email, name): (i64, String, Option<String>) = sqlx::query_as(
        "SELECT id, email, name FROM users WHERE lower(email) = lower($1) AND status = 'active' \
         ORDER BY id LIMIT 1 FOR SHARE",
    )
    .bind(email.trim())
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| validation("email", "is not an active Console user"))?;

    let added_at = sqlx::query_scalar(
        "INSERT INTO team_members (team_id, user_id, added_by_id, created_at) \
         VALUES ($1, $2, $3, $4) \
         ON CONFLICT (team_id, user_id) DO UPDATE SET user_id = EXCLUDED.user_id \
         RETURNING created_at",
    )
    .bind(team_id)
    .bind(user_id)
    .bind(actor)
    .bind(timestamp::now())
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(TeamMember {
        user_id: User::oid(user_id),
        email,
        name,
        added_at,
    })
}

pub async fn remove_member(pool: &PgPool, team_id: i64, user_id: i64) -> Result<()> {
    let deleted = sqlx::query("DELETE FROM team_members WHERE team_id = $1 AND user_id = $2")
        .bind(team_id)
        .bind(user_id)
        .execute(pool)
        .await?;
    if deleted.rows_affected() == 0 {
        return Err(crate::Error::not_found("TeamMember").into());
    }
    Ok(())
}
