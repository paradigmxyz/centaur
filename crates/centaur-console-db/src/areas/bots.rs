//! Console's bots area: named Slack bots backed by Centaur brain + Code Mode,
//! each with its own prompt, dedicated principal, encrypted Slack app
//! credentials, and role-based invocation policy.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use sqlx::{PgConnection, PgPool};
use time::PrimitiveDateTime;

use crate::areas::encryption;
use crate::areas::principals::{
    PrincipalWrite, create_principal, delete_principal, load_principal_view,
};
use crate::model::{Bot as BotModel, ConsoleModel, Principal as PrincipalModel, Role as RoleModel};
use crate::timestamp;
use crate::validation::rules::matches;
use crate::{FieldErrors, Result};

pub const BOT_ACCESS_MODES: &[&str] = &["everyone", "roles"];
pub const BOT_SLUG_PATTERN: &str = r"^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$";
pub const BOT_SYSTEM_PROMPT_MAX_BYTES: usize = 32 * 1024;

const BOT_COLUMNS: &str = "id, slug, name, description, principal_id, system_prompt, \
    access_mode, slack_app_id, slack_bot_user_id, slack_bot_token, slack_signing_secret, \
    enabled, created_by_id, created_at, updated_at";

#[derive(Debug)]
pub enum BotError {
    NotFound(String),
    Validation(FieldErrors),
    BadRequest(String),
    Database(sqlx::Error),
    Encryption(active_record_encryption::Error),
    Internal(String),
}

impl From<sqlx::Error> for BotError {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

impl From<active_record_encryption::Error> for BotError {
    fn from(error: active_record_encryption::Error) -> Self {
        Self::Encryption(error)
    }
}

impl From<FieldErrors> for BotError {
    fn from(errors: FieldErrors) -> Self {
        Self::Validation(errors)
    }
}

impl From<crate::Error> for BotError {
    fn from(error: crate::Error) -> Self {
        match error {
            crate::Error::Database(error) => Self::Database(error),
            crate::Error::Encryption(error) => Self::Encryption(error),
            crate::Error::InvalidData(message) => Self::Internal(message),
            crate::Error::NotFound(message) => Self::NotFound(message),
        }
    }
}

pub type BotResult<T> = std::result::Result<T, BotError>;

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct BotRow {
    pub id: i64,
    pub slug: String,
    pub name: String,
    pub description: Option<String>,
    pub principal_id: i64,
    pub system_prompt: Option<String>,
    pub access_mode: String,
    pub slack_app_id: Option<String>,
    pub slack_bot_user_id: Option<String>,
    pub slack_bot_token: Option<String>,
    pub slack_signing_secret: Option<String>,
    pub enabled: bool,
    pub created_by_id: Option<i64>,
    pub created_at: PrimitiveDateTime,
    pub updated_at: PrimitiveDateTime,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct BotRoleRef {
    pub id: String,
    pub foreign_id: Option<String>,
    pub name: Option<String>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct BotPayload {
    pub id: String,
    pub slug: String,
    pub name: String,
    pub description: Option<String>,
    pub principal_id: String,
    pub principal_foreign_id: String,
    pub principal_name: Option<String>,
    pub system_prompt: Option<String>,
    pub access_mode: String,
    pub allowed_roles: Vec<BotRoleRef>,
    pub slack_app_id: Option<String>,
    pub slack_bot_user_id: Option<String>,
    pub slack_configured: bool,
    pub enabled: bool,
    #[serde(with = "crate::timestamp::primitive")]
    pub created_at: PrimitiveDateTime,
    #[serde(with = "crate::timestamp::primitive")]
    pub updated_at: PrimitiveDateTime,
}

/// Decrypted Slack credentials for `slackbotv2` to register webhook adapters.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct BotSlackRuntime {
    pub id: String,
    pub slug: String,
    pub name: String,
    pub bot_token: String,
    pub signing_secret: String,
    pub bot_user_id: Option<String>,
    pub app_id: Option<String>,
    pub principal_id: String,
    pub principal_foreign_id: String,
}

/// Runtime metadata `api-rs` uses when admitting and executing a bot session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BotSessionRuntime {
    pub id: i64,
    pub oid: String,
    pub slug: String,
    pub name: String,
    pub principal_id: i64,
    pub principal_oid: String,
    pub principal_foreign_id: String,
    pub system_prompt: Option<String>,
    pub access_mode: String,
    pub allowed_role_ids: Vec<i64>,
    pub enabled: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SlackCallerRoles {
    pub user_role_ids: Vec<i64>,
    pub user_role_names: Vec<String>,
    pub channel_role_ids: Vec<i64>,
    pub channel_role_names: Vec<String>,
}

impl SlackCallerRoles {
    /// Whether this caller may invoke a bot with `access_mode` and `allowed_role_ids`.
    pub fn is_allowed(&self, access_mode: &str, allowed_role_ids: &[i64]) -> bool {
        if access_mode == "everyone" {
            return true;
        }
        if allowed_role_ids.is_empty() {
            return false;
        }
        let allowed: BTreeSet<i64> = allowed_role_ids.iter().copied().collect();
        self.user_role_ids.iter().any(|id| allowed.contains(id))
            || self.channel_role_ids.iter().any(|id| allowed.contains(id))
    }
}

#[derive(Clone, Debug)]
pub struct CreateBotInput {
    pub slug: String,
    pub name: String,
    pub description: Option<String>,
    pub system_prompt: Option<String>,
    pub access_mode: String,
    pub allowed_role_ids: Vec<i64>,
    pub slack_app_id: Option<String>,
    pub slack_bot_user_id: Option<String>,
    pub slack_bot_token: Option<String>,
    pub slack_signing_secret: Option<String>,
    pub enabled: bool,
}

#[derive(Clone, Debug, Default)]
pub struct UpdateBotInput {
    pub name: Option<String>,
    pub description: Option<Option<String>>,
    pub system_prompt: Option<Option<String>>,
    pub access_mode: Option<String>,
    pub allowed_role_ids: Option<Vec<i64>>,
    pub slack_app_id: Option<Option<String>>,
    pub slack_bot_user_id: Option<Option<String>>,
    pub slack_bot_token: Option<Option<String>>,
    pub slack_signing_secret: Option<Option<String>>,
    pub enabled: Option<bool>,
}

#[derive(sqlx::FromRow)]
struct PrincipalBrief {
    id: i64,
    foreign_id: Option<String>,
    name: Option<String>,
}

#[derive(sqlx::FromRow)]
struct AllowedRoleRow {
    bot_id: i64,
    role_id: i64,
    foreign_id: Option<String>,
    name: Option<String>,
}

#[derive(sqlx::FromRow)]
struct RoleIdNameRow {
    id: i64,
    foreign_id: Option<String>,
    name: Option<String>,
}

fn clean_optional(value: Option<String>) -> Option<String> {
    value.and_then(|v| {
        let trimmed = v.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

fn validate_slug(slug: &str, errors: &mut FieldErrors) {
    if slug.is_empty() {
        errors.add("slug", "can't be blank");
    } else if !matches(BOT_SLUG_PATTERN, slug) {
        errors.add(
            "slug",
            "must be lowercase letters, numbers, and hyphens (2-63 chars)",
        );
    }
}

fn validate_name(name: &str, errors: &mut FieldErrors) {
    if name.trim().is_empty() {
        errors.add("name", "can't be blank");
    } else if name.len() > 100 {
        errors.add("name", "is too long (maximum is 100 characters)");
    }
}

fn validate_access_mode(mode: &str, errors: &mut FieldErrors) {
    if !BOT_ACCESS_MODES.contains(&mode) {
        errors.add("access_mode", "is not included in the list");
    }
}

fn validate_system_prompt(prompt: Option<&str>, errors: &mut FieldErrors) {
    if let Some(prompt) = prompt
        && prompt.len() > BOT_SYSTEM_PROMPT_MAX_BYTES
    {
        errors.add(
            "system_prompt",
            format!("is too long (maximum is {BOT_SYSTEM_PROMPT_MAX_BYTES} bytes)"),
        );
    }
}

fn encrypt_optional(value: Option<String>) -> BotResult<Option<String>> {
    match clean_optional(value) {
        Some(plaintext) => Ok(Some(encryption::encrypt(&plaintext)?)),
        None => Ok(None),
    }
}

fn bot_principal_foreign_id(slug: &str) -> String {
    format!("bot-{slug}")
}

/// Resolve a bot path identifier (`bot_...` OID or slug).
pub async fn find_bot_by_ident(pool: &PgPool, ident: &str) -> Result<Option<BotRow>> {
    if let Some(id) = BotModel::decode_oid(ident) {
        return sqlx::query_as::<_, BotRow>(&format!(
            "SELECT {BOT_COLUMNS} FROM public.bots WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(Into::into);
    }
    sqlx::query_as::<_, BotRow>(&format!(
        "SELECT {BOT_COLUMNS} FROM public.bots WHERE slug = $1"
    ))
    .bind(ident.trim())
    .fetch_optional(pool)
    .await
    .map_err(Into::into)
}

pub async fn list_bots(pool: &PgPool) -> Result<Vec<BotPayload>> {
    let rows: Vec<BotRow> = sqlx::query_as(&format!(
        "SELECT {BOT_COLUMNS} FROM public.bots ORDER BY name ASC, id ASC"
    ))
    .fetch_all(pool)
    .await?;
    hydrate_payloads(pool, rows).await
}

pub async fn show_bot(pool: &PgPool, ident: &str) -> BotResult<BotPayload> {
    let row = find_bot_by_ident(pool, ident)
        .await?
        .ok_or_else(|| BotError::NotFound("Bot not found".to_owned()))?;
    let mut payloads = hydrate_payloads(pool, vec![row]).await?;
    payloads
        .pop()
        .ok_or_else(|| BotError::NotFound("Bot not found".to_owned()))
}

pub async fn create_bot(
    pool: &PgPool,
    input: CreateBotInput,
    created_by: i64,
) -> BotResult<BotPayload> {
    let slug = input.slug.trim().to_ascii_lowercase();
    let name = input.name.trim().to_owned();
    let description = clean_optional(input.description);
    let system_prompt = clean_optional(input.system_prompt);
    let access_mode = input.access_mode.trim().to_owned();
    let slack_app_id = clean_optional(input.slack_app_id);
    let slack_bot_user_id = clean_optional(input.slack_bot_user_id);

    let mut errors = FieldErrors::new();
    validate_slug(&slug, &mut errors);
    validate_name(&name, &mut errors);
    validate_access_mode(&access_mode, &mut errors);
    validate_system_prompt(system_prompt.as_deref(), &mut errors);

    let existing_slug: Option<i64> =
        sqlx::query_scalar("SELECT id FROM public.bots WHERE slug = $1")
            .bind(&slug)
            .fetch_optional(pool)
            .await?;
    if existing_slug.is_some() {
        errors.add("slug", "has already been taken");
    }

    let foreign_id = bot_principal_foreign_id(&slug);
    let existing_principal: Option<i64> =
        sqlx::query_scalar("SELECT id FROM public.principals WHERE foreign_id = $1")
            .bind(&foreign_id)
            .fetch_optional(pool)
            .await?;
    if existing_principal.is_some() {
        errors.add("slug", "principal foreign_id already exists");
    }

    let allowed_role_ids = validate_role_ids(pool, &input.allowed_role_ids, &mut errors).await?;

    if !errors.is_empty() {
        return Err(BotError::Validation(errors));
    }

    let encrypted_token = encrypt_optional(input.slack_bot_token)?;
    let encrypted_secret = encrypt_optional(input.slack_signing_secret)?;

    let principal_write = PrincipalWrite {
        foreign_id: Some(foreign_id.clone()),
        name: Some(Some(format!("Bot {name}"))),
        kind: Some(Some("bot".to_owned())),
        ..PrincipalWrite::default()
    };
    let principal = create_principal(pool, &principal_write, created_by)
        .await
        .map_err(|error| BotError::Internal(format!("failed to create bot principal: {error:?}")))?;
    let principal_id = principal.row.id;

    let now = timestamp::now();
    let mut tx = pool.begin().await?;
    let insert_result = sqlx::query_as::<_, BotRow>(&format!(
        "INSERT INTO public.bots (
            slug, name, description, principal_id, system_prompt, access_mode,
            slack_app_id, slack_bot_user_id, slack_bot_token, slack_signing_secret,
            enabled, created_by_id, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
         RETURNING {BOT_COLUMNS}"
    ))
    .bind(&slug)
    .bind(&name)
    .bind(&description)
    .bind(principal_id)
    .bind(&system_prompt)
    .bind(&access_mode)
    .bind(&slack_app_id)
    .bind(&slack_bot_user_id)
    .bind(&encrypted_token)
    .bind(&encrypted_secret)
    .bind(input.enabled)
    .bind(created_by)
    .bind(now)
    .bind(now)
    .fetch_one(&mut *tx)
    .await;

    let row = match insert_result {
        Ok(row) => row,
        Err(error) => {
            let _ = tx.rollback().await;
            let _ = delete_principal(pool, &principal).await;
            return Err(BotError::Database(error));
        }
    };

    replace_allowed_roles(&mut tx, row.id, &allowed_role_ids, now).await?;
    tx.commit().await?;

    show_bot(pool, &BotModel::oid(row.id)).await
}

pub async fn update_bot(pool: &PgPool, ident: &str, input: UpdateBotInput) -> BotResult<BotPayload> {
    let existing = find_bot_by_ident(pool, ident)
        .await?
        .ok_or_else(|| BotError::NotFound("Bot not found".to_owned()))?;

    let mut errors = FieldErrors::new();
    let name = match input.name {
        Some(name) => {
            let trimmed = name.trim().to_owned();
            validate_name(&trimmed, &mut errors);
            trimmed
        }
        None => existing.name.clone(),
    };
    let description = match input.description {
        Some(value) => clean_optional(value),
        None => existing.description.clone(),
    };
    let system_prompt = match input.system_prompt {
        Some(value) => {
            let cleaned = clean_optional(value);
            validate_system_prompt(cleaned.as_deref(), &mut errors);
            cleaned
        }
        None => existing.system_prompt.clone(),
    };
    let access_mode = match input.access_mode {
        Some(mode) => {
            let trimmed = mode.trim().to_owned();
            validate_access_mode(&trimmed, &mut errors);
            trimmed
        }
        None => existing.access_mode.clone(),
    };
    let slack_app_id = match input.slack_app_id {
        Some(value) => clean_optional(value),
        None => existing.slack_app_id.clone(),
    };
    let slack_bot_user_id = match input.slack_bot_user_id {
        Some(value) => clean_optional(value),
        None => existing.slack_bot_user_id.clone(),
    };
    let enabled = input.enabled.unwrap_or(existing.enabled);

    let replace_roles = match &input.allowed_role_ids {
        Some(ids) => Some(validate_role_ids(pool, ids, &mut errors).await?),
        None => None,
    };

    if !errors.is_empty() {
        return Err(BotError::Validation(errors));
    }

    let slack_bot_token = match input.slack_bot_token {
        Some(value) => encrypt_optional(value)?,
        None => existing.slack_bot_token.clone(),
    };
    let slack_signing_secret = match input.slack_signing_secret {
        Some(value) => encrypt_optional(value)?,
        None => existing.slack_signing_secret.clone(),
    };

    let now = timestamp::now();
    let mut tx = pool.begin().await?;
    sqlx::query(
        "UPDATE public.bots
         SET name = $1,
             description = $2,
             system_prompt = $3,
             access_mode = $4,
             slack_app_id = $5,
             slack_bot_user_id = $6,
             slack_bot_token = $7,
             slack_signing_secret = $8,
             enabled = $9,
             updated_at = $10
         WHERE id = $11",
    )
    .bind(&name)
    .bind(&description)
    .bind(&system_prompt)
    .bind(&access_mode)
    .bind(&slack_app_id)
    .bind(&slack_bot_user_id)
    .bind(&slack_bot_token)
    .bind(&slack_signing_secret)
    .bind(enabled)
    .bind(now)
    .bind(existing.id)
    .execute(&mut *tx)
    .await?;

    if name != existing.name {
        sqlx::query("UPDATE public.principals SET name = $1, updated_at = $2 WHERE id = $3")
            .bind(format!("Bot {name}"))
            .bind(now)
            .bind(existing.principal_id)
            .execute(&mut *tx)
            .await?;
    }

    if let Some(role_ids) = replace_roles {
        replace_allowed_roles(&mut tx, existing.id, &role_ids, now).await?;
    }

    tx.commit().await?;
    show_bot(pool, &BotModel::oid(existing.id)).await
}

pub async fn delete_bot(pool: &PgPool, ident: &str) -> BotResult<()> {
    let existing = find_bot_by_ident(pool, ident)
        .await?
        .ok_or_else(|| BotError::NotFound("Bot not found".to_owned()))?;
    sqlx::query("DELETE FROM public.bots WHERE id = $1")
        .bind(existing.id)
        .execute(pool)
        .await?;
    if let Ok(Some(view)) = load_principal_view(pool, existing.principal_id).await {
        let _ = delete_principal(pool, &view).await;
    }
    Ok(())
}

/// Active bots that have both Slack bot token and signing secret configured.
pub async fn list_active_slack_bots(pool: &PgPool) -> Result<Vec<BotSlackRuntime>> {
    let rows: Vec<BotRow> = sqlx::query_as(&format!(
        "SELECT {BOT_COLUMNS} FROM public.bots
         WHERE enabled = true
           AND slack_bot_token IS NOT NULL
           AND slack_signing_secret IS NOT NULL
         ORDER BY id ASC"
    ))
    .fetch_all(pool)
    .await?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let principals = load_principals_map(pool, &rows).await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(enc_token) = row.slack_bot_token.as_deref() else {
            continue;
        };
        let Some(enc_secret) = row.slack_signing_secret.as_deref() else {
            continue;
        };
        let bot_token = encryption::decrypt(enc_token)?;
        let signing_secret = encryption::decrypt(enc_secret)?;
        let principal = principals.get(&row.principal_id);
        let principal_foreign_id = principal
            .and_then(|p| p.foreign_id.clone())
            .unwrap_or_else(|| bot_principal_foreign_id(&row.slug));
        out.push(BotSlackRuntime {
            id: BotModel::oid(row.id),
            slug: row.slug,
            name: row.name,
            bot_token,
            signing_secret,
            bot_user_id: row.slack_bot_user_id,
            app_id: row.slack_app_id,
            principal_id: PrincipalModel::oid(row.principal_id),
            principal_foreign_id,
        });
    }
    Ok(out)
}

/// Look up a bot by slug for session creation / execution admission.
pub async fn find_bot_runtime_by_slug(
    pool: &PgPool,
    slug: &str,
) -> Result<Option<BotSessionRuntime>> {
    let Some(row) = find_bot_by_ident(pool, slug).await? else {
        return Ok(None);
    };
    let principal: Option<PrincipalBrief> =
        sqlx::query_as("SELECT id, foreign_id, name FROM public.principals WHERE id = $1")
            .bind(row.principal_id)
            .fetch_optional(pool)
            .await?;
    let allowed_role_ids: Vec<i64> = sqlx::query_scalar(
        "SELECT role_id FROM public.bot_allowed_roles WHERE bot_id = $1 ORDER BY role_id ASC",
    )
    .bind(row.id)
    .fetch_all(pool)
    .await?;
    let principal_foreign_id = principal
        .and_then(|p| p.foreign_id)
        .unwrap_or_else(|| bot_principal_foreign_id(&row.slug));
    Ok(Some(BotSessionRuntime {
        id: row.id,
        oid: BotModel::oid(row.id),
        slug: row.slug,
        name: row.name,
        principal_id: row.principal_id,
        principal_oid: PrincipalModel::oid(row.principal_id),
        principal_foreign_id,
        system_prompt: row.system_prompt,
        access_mode: row.access_mode,
        allowed_role_ids,
        enabled: row.enabled,
    }))
}

/// Look up a bot's decrypted Slack bot token by its principal OID or foreign ID.
/// Used by `/api/slack/*` proxy routes so bot tool calls act as the bot's Slack app.
pub async fn find_bot_slack_token_by_principal_ident(
    pool: &PgPool,
    principal_ident: &str,
) -> Result<Option<String>> {
    let principal_id = if let Some(id) = PrincipalModel::decode_oid(principal_ident) {
        id
    } else {
        let Some(id): Option<i64> =
            sqlx::query_scalar("SELECT id FROM public.principals WHERE foreign_id = $1")
                .bind(principal_ident)
                .fetch_optional(pool)
                .await?
        else {
            return Ok(None);
        };
        id
    };
    let enc_token: Option<Option<String>> = sqlx::query_scalar(
        "SELECT slack_bot_token FROM public.bots WHERE principal_id = $1 AND enabled = true",
    )
    .bind(principal_id)
    .fetch_optional(pool)
    .await?;
    match enc_token.flatten() {
        Some(ciphertext) => Ok(Some(encryption::decrypt(&ciphertext)?)),
        None => Ok(None),
    }
}

/// Resolve the Console roles held by the Slack acting user's `slack_dm` principal
/// and the Slack channel's `slack_channel` principal.
pub async fn resolve_slack_caller_roles(
    pool: &PgPool,
    slack_team_id: Option<&str>,
    slack_user_id: Option<&str>,
    slack_channel_id: Option<&str>,
) -> Result<SlackCallerRoles> {
    let mut roles = SlackCallerRoles::default();

    if let Some(user_id) = slack_user_id.map(str::trim).filter(|s| !s.is_empty()) {
        let user_rows: Vec<RoleIdNameRow> = if let Some(team_id) =
            slack_team_id.map(str::trim).filter(|s| !s.is_empty())
        {
            sqlx::query_as(
                "SELECT DISTINCT r.id, r.foreign_id, r.name
                 FROM public.principals p
                 JOIN public.principal_roles pr ON pr.principal_id = p.id
                 JOIN public.roles r ON r.id = pr.role_id
                 WHERE p.kind = 'slack_dm'
                   AND p.slack_user_id = $1
                   AND (p.slack_team_id = $2 OR p.slack_team_id IS NULL)
                 ORDER BY r.id ASC",
            )
            .bind(user_id)
            .bind(team_id)
            .fetch_all(pool)
            .await?
        } else {
            sqlx::query_as(
                "SELECT DISTINCT r.id, r.foreign_id, r.name
                 FROM public.principals p
                 JOIN public.principal_roles pr ON pr.principal_id = p.id
                 JOIN public.roles r ON r.id = pr.role_id
                 WHERE p.kind = 'slack_dm'
                   AND p.slack_user_id = $1
                 ORDER BY r.id ASC",
            )
            .bind(user_id)
            .fetch_all(pool)
            .await?
        };
        for row in user_rows {
            roles.user_role_ids.push(row.id);
            if let Some(label) = row.foreign_id.or(row.name) {
                roles.user_role_names.push(label);
            }
        }
    }

    if let Some(channel_id) = slack_channel_id
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with('D'))
    {
        let channel_rows: Vec<RoleIdNameRow> = sqlx::query_as(
            "SELECT DISTINCT r.id, r.foreign_id, r.name
             FROM public.principals p
             JOIN public.principal_roles pr ON pr.principal_id = p.id
             JOIN public.roles r ON r.id = pr.role_id
             WHERE p.kind = 'slack_channel'
               AND p.slack_channel_id = $1
             ORDER BY r.id ASC",
        )
        .bind(channel_id)
        .fetch_all(pool)
        .await?;
        for row in channel_rows {
            roles.channel_role_ids.push(row.id);
            if let Some(label) = row.foreign_id.or(row.name) {
                roles.channel_role_names.push(label);
            }
        }
    }

    Ok(roles)
}

async fn validate_role_ids(
    pool: &PgPool,
    ids: &[i64],
    errors: &mut FieldErrors,
) -> Result<Vec<i64>> {
    let unique: Vec<i64> = ids
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if unique.is_empty() {
        return Ok(unique);
    }
    let found: Vec<i64> = sqlx::query_scalar("SELECT id FROM public.roles WHERE id = ANY($1)")
        .bind(&unique)
        .fetch_all(pool)
        .await?;
    if found.len() != unique.len() {
        errors.add("allowed_role_ids", "contains an unknown role");
    }
    Ok(unique)
}

async fn replace_allowed_roles(
    conn: &mut PgConnection,
    bot_id: i64,
    role_ids: &[i64],
    now: PrimitiveDateTime,
) -> Result<()> {
    sqlx::query("DELETE FROM public.bot_allowed_roles WHERE bot_id = $1")
        .bind(bot_id)
        .execute(&mut *conn)
        .await?;
    for role_id in role_ids {
        sqlx::query(
            "INSERT INTO public.bot_allowed_roles (bot_id, role_id, created_at)
             VALUES ($1, $2, $3)
             ON CONFLICT (bot_id, role_id) DO NOTHING",
        )
        .bind(bot_id)
        .bind(role_id)
        .bind(now)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

async fn load_principals_map(
    pool: &PgPool,
    rows: &[BotRow],
) -> Result<BTreeMap<i64, PrincipalBrief>> {
    let ids: Vec<i64> = rows.iter().map(|r| r.principal_id).collect();
    let briefs: Vec<PrincipalBrief> =
        sqlx::query_as("SELECT id, foreign_id, name FROM public.principals WHERE id = ANY($1)")
            .bind(&ids)
            .fetch_all(pool)
            .await?;
    Ok(briefs.into_iter().map(|b| (b.id, b)).collect())
}

async fn hydrate_payloads(pool: &PgPool, rows: Vec<BotRow>) -> Result<Vec<BotPayload>> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let principals = load_principals_map(pool, &rows).await?;
    let bot_ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
    let role_rows: Vec<AllowedRoleRow> = sqlx::query_as(
        "SELECT bar.bot_id, r.id AS role_id, r.foreign_id, r.name
         FROM public.bot_allowed_roles bar
         JOIN public.roles r ON r.id = bar.role_id
         WHERE bar.bot_id = ANY($1)
         ORDER BY r.name ASC NULLS LAST, r.id ASC",
    )
    .bind(&bot_ids)
    .fetch_all(pool)
    .await?;

    let mut roles_by_bot: BTreeMap<i64, Vec<BotRoleRef>> = BTreeMap::new();
    for rr in role_rows {
        roles_by_bot.entry(rr.bot_id).or_default().push(BotRoleRef {
            id: RoleModel::oid(rr.role_id),
            foreign_id: rr.foreign_id,
            name: rr.name,
        });
    }

    Ok(rows
        .into_iter()
        .map(|row| {
            let principal = principals.get(&row.principal_id);
            let principal_foreign_id = principal
                .and_then(|p| p.foreign_id.clone())
                .unwrap_or_else(|| bot_principal_foreign_id(&row.slug));
            let principal_name = principal.and_then(|p| p.name.clone());
            let slack_configured =
                row.slack_bot_token.is_some() && row.slack_signing_secret.is_some();
            BotPayload {
                id: BotModel::oid(row.id),
                slug: row.slug,
                name: row.name,
                description: row.description,
                principal_id: PrincipalModel::oid(row.principal_id),
                principal_foreign_id,
                principal_name,
                system_prompt: row.system_prompt,
                access_mode: row.access_mode,
                allowed_roles: roles_by_bot.remove(&row.id).unwrap_or_default(),
                slack_app_id: row.slack_app_id,
                slack_bot_user_id: row.slack_bot_user_id,
                slack_configured,
                enabled: row.enabled,
                created_at: row.created_at,
                updated_at: row.updated_at,
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caller_roles_allow_everyone_regardless_of_roles() {
        let caller = SlackCallerRoles::default();
        assert!(caller.is_allowed("everyone", &[]));
        assert!(!caller.is_allowed("roles", &[]));
        assert!(!caller.is_allowed("roles", &[10, 20]));
    }

    #[test]
    fn caller_roles_allow_matching_user_or_channel_role() {
        let user_only = SlackCallerRoles {
            user_role_ids: vec![10],
            user_role_names: vec!["ea".to_owned()],
            channel_role_ids: vec![],
            channel_role_names: vec![],
        };
        assert!(user_only.is_allowed("roles", &[10, 20]));
        assert!(!user_only.is_allowed("roles", &[30]));

        let channel_only = SlackCallerRoles {
            user_role_ids: vec![],
            user_role_names: vec![],
            channel_role_ids: vec![20],
            channel_role_names: vec!["incidents".to_owned()],
        };
        assert!(channel_only.is_allowed("roles", &[10, 20]));
        assert!(!channel_only.is_allowed("roles", &[30]));
    }
}
