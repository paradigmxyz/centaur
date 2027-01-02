//! Console's bots area: named Slack bots backed by Centaur brain + Code Mode,
//! each with its own prompt, dedicated principal, encrypted Slack app
//! credentials, and role-based invocation policy.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use sqlx::{PgConnection, PgPool};
use time::PrimitiveDateTime;

use crate::areas::encryption;
use crate::areas::principals::{PrincipalWrite, create_principal_in_tx, delete_principal_in_tx};
use crate::model::{
    Bot as BotModel, ConsoleModel, Principal as PrincipalModel, Role as RoleModel,
    User as UserModel,
};
use crate::timestamp;
use crate::validation::rules::matches;
use crate::{FieldErrors, Result};

pub const BOT_ACCESS_MODES: &[&str] = &["everyone", "roles"];
pub const BOT_THINKING_LEVELS: &[&str] =
    &["none", "low", "medium", "high", "xhigh", "max", "ultra"];
pub const BOT_SLUG_PATTERN: &str = r"^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$";
pub const BOT_SYSTEM_PROMPT_MAX_BYTES: usize = 32 * 1024;
pub const BOT_MODEL_MAX_CHARS: usize = 128;

const BOT_COLUMNS: &str = "id, slug, name, description, principal_id, system_prompt, \
    model, thinking_level, \
    access_mode, slack_app_id, slack_bot_user_id, slack_bot_token, slack_signing_secret, slack_app_token, \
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
            crate::Error::Crypto(error) => Self::Internal(error.to_string()),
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
    pub principal_id: Option<i64>,
    pub system_prompt: Option<String>,
    pub model: Option<String>,
    pub thinking_level: Option<String>,
    pub access_mode: String,
    pub slack_app_id: Option<String>,
    pub slack_bot_user_id: Option<String>,
    pub slack_bot_token: Option<String>,
    pub slack_signing_secret: Option<String>,
    pub slack_app_token: Option<String>,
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
pub struct BotEditorRef {
    pub id: String,
    pub email: String,
    pub name: Option<String>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct BotPayload {
    pub id: String,
    pub slug: String,
    pub name: String,
    pub description: Option<String>,
    pub principal_id: Option<String>,
    pub principal_foreign_id: Option<String>,
    pub principal_name: Option<String>,
    pub system_prompt: Option<String>,
    pub model: Option<String>,
    pub thinking_level: Option<String>,
    pub access_mode: String,
    pub allowed_roles: Vec<BotRoleRef>,
    pub editors: Vec<BotEditorRef>,
    pub slack_app_id: Option<String>,
    pub slack_bot_user_id: Option<String>,
    pub slack_mode: Option<String>,
    pub enabled: bool,
    #[serde(with = "crate::timestamp::primitive")]
    pub created_at: PrimitiveDateTime,
    #[serde(with = "crate::timestamp::primitive")]
    pub updated_at: PrimitiveDateTime,
}

/// Decrypted Slack credentials for `slackbotv2` to register webhook or Socket Mode adapters.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct BotSlackRuntime {
    pub id: String,
    pub slug: String,
    pub name: String,
    pub bot_token: String,
    pub signing_secret: Option<String>,
    pub app_token: Option<String>,
    pub bot_user_id: String,
    pub app_id: String,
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
    pub principal_id: Option<i64>,
    pub principal_foreign_id: Option<String>,
    pub system_prompt: Option<String>,
    pub model: Option<String>,
    pub thinking_level: Option<String>,
    pub access_mode: String,
    pub allowed_role_ids: Vec<i64>,
    pub enabled: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SlackCallerRoles {
    pub user_role_ids: Vec<i64>,
    pub channel_role_ids: Vec<i64>,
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
    pub model: Option<String>,
    pub thinking_level: Option<String>,
    pub access_mode: String,
    pub allowed_role_ids: Vec<i64>,
    pub editor_ids: Vec<i64>,
    pub slack_app_id: Option<String>,
    pub slack_bot_user_id: Option<String>,
    pub slack_bot_token: Option<String>,
    pub slack_signing_secret: Option<String>,
    pub slack_app_token: Option<String>,
    pub enabled: bool,
}

#[derive(Clone, Debug, Default)]
pub struct UpdateBotInput {
    pub name: Option<String>,
    pub description: Option<Option<String>>,
    pub system_prompt: Option<Option<String>>,
    pub model: Option<Option<String>>,
    pub thinking_level: Option<Option<String>>,
    pub access_mode: Option<String>,
    pub allowed_role_ids: Option<Vec<i64>>,
    pub editor_ids: Option<Vec<i64>>,
    pub slack_app_id: Option<Option<String>>,
    pub slack_bot_user_id: Option<Option<String>>,
    pub slack_bot_token: Option<Option<String>>,
    pub slack_signing_secret: Option<Option<String>>,
    pub slack_app_token: Option<Option<String>>,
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
struct BotEditorRow {
    bot_id: i64,
    user_id: i64,
    email: String,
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
            "must be lowercase letters, numbers, and hyphens (1-63 chars)",
        );
    }
}

fn validate_name(name: &str, errors: &mut FieldErrors) {
    if name.trim().is_empty() {
        errors.add("name", "can't be blank");
    } else if name.chars().count() > 35 {
        errors.add("name", "is too long (maximum is 35 characters)");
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

fn validate_model(model: Option<&str>, errors: &mut FieldErrors) {
    let Some(model) = model else {
        return;
    };
    if model.chars().count() > BOT_MODEL_MAX_CHARS {
        errors.add(
            "model",
            format!("is too long (maximum is {BOT_MODEL_MAX_CHARS} characters)"),
        );
        return;
    }
    if model.chars().any(|c| c.is_whitespace() || c.is_control())
        || model.starts_with('/')
        || model.ends_with('/')
    {
        errors.add("model", "must be a valid model identifier");
    }
}

fn validate_thinking_level(level: Option<&str>, errors: &mut FieldErrors) {
    if let Some(level) = level
        && !BOT_THINKING_LEVELS.contains(&level)
    {
        errors.add("thinking_level", "is not included in the list");
    }
}

fn require_present<T>(field: &'static str, value: &Option<T>, errors: &mut FieldErrors) {
    if value.is_none() {
        errors.add(field, "can't be blank");
    }
}

fn validate_slack_app_token(token: Option<&str>, errors: &mut FieldErrors) {
    if let Some(raw) = token
        && !raw.starts_with("xapp-")
    {
        errors.add("slack_app_token", "must start with xapp-");
    }
}

fn validate_slack_transport_credentials(
    has_signing_secret: bool,
    has_app_token: bool,
    errors: &mut FieldErrors,
) {
    match (has_signing_secret, has_app_token) {
        (false, false) => errors.add(
            "slack_signing_secret",
            "can't be blank unless slack_app_token is provided",
        ),
        (true, true) => errors.add(
            "slack_app_token",
            "cannot be set together with slack_signing_secret",
        ),
        _ => {}
    }
}

fn bot_principal_foreign_id(slug: &str) -> String {
    format!("bot-{slug}")
}

fn principal_foreign_id_for(slug: &str, principal: Option<&PrincipalBrief>) -> String {
    principal
        .and_then(|p| p.foreign_id.clone())
        .unwrap_or_else(|| bot_principal_foreign_id(slug))
}

async fn ensure_bot_principal_free<'e, E: sqlx::PgExecutor<'e>>(
    executor: E,
    slug: &str,
    errors: &mut FieldErrors,
) -> Result<String> {
    let foreign_id = bot_principal_foreign_id(slug);
    let existing: Option<i64> =
        sqlx::query_scalar("SELECT id FROM public.principals WHERE foreign_id = $1")
            .bind(&foreign_id)
            .fetch_optional(executor)
            .await?;
    if existing.is_some() {
        errors.add("slug", "principal foreign_id already exists");
    }
    Ok(foreign_id)
}

async fn create_bot_principal_in_tx(
    tx: &mut PgConnection,
    foreign_id: String,
    name: &str,
    actor_id: i64,
) -> BotResult<i64> {
    let principal_write = PrincipalWrite {
        foreign_id: Some(foreign_id),
        name: Some(Some(format!("Bot {name}"))),
        kind: Some(Some("bot".to_owned())),
        ..PrincipalWrite::default()
    };
    let principal = create_principal_in_tx(tx, &principal_write, actor_id)
        .await
        .map_err(|error| {
            BotError::Internal(format!("failed to create bot principal: {error:?}"))
        })?;
    Ok(principal.id)
}

async fn find_bot_by_ident_with<'e, E: sqlx::PgExecutor<'e>>(
    executor: E,
    ident: &str,
    for_update: bool,
) -> Result<Option<BotRow>> {
    let ident = ident.trim();
    let lock = if for_update { " FOR UPDATE" } else { "" };
    if let Some(id) = BotModel::decode_oid(ident) {
        return sqlx::query_as::<_, BotRow>(sqlx::AssertSqlSafe(format!(
            "SELECT {BOT_COLUMNS} FROM public.bots WHERE id = $1{lock}"
        )))
        .bind(id)
        .fetch_optional(executor)
        .await
        .map_err(Into::into);
    }
    sqlx::query_as::<_, BotRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {BOT_COLUMNS} FROM public.bots WHERE slug = $1{lock}"
    )))
    .bind(ident)
    .fetch_optional(executor)
    .await
    .map_err(Into::into)
}

/// Resolve a bot path identifier (`bot_...` OID or slug).
pub async fn find_bot_by_ident(pool: &PgPool, ident: &str) -> Result<Option<BotRow>> {
    find_bot_by_ident_with(pool, ident, false).await
}

/// Resolve and decrypt the Slack bot token for an enabled bot identified by
/// `bot_...` OID or slug.
pub async fn resolve_bot_slack_token(pool: &PgPool, ident: &str) -> BotResult<String> {
    let ident = ident.trim();
    if ident.is_empty() {
        return Err(BotError::BadRequest("bot_id must not be empty".to_owned()));
    }
    let row = find_bot_by_ident(pool, ident)
        .await?
        .ok_or_else(|| BotError::NotFound(format!("bot {ident:?} not found")))?;
    if !row.enabled {
        return Err(BotError::BadRequest(format!("bot {ident:?} is disabled")));
    }
    let encrypted_token = row.slack_bot_token.as_deref().ok_or_else(|| {
        BotError::BadRequest(format!(
            "bot {ident:?} does not have a Slack app configured"
        ))
    })?;
    let token = encryption::decrypt(encrypted_token).await?;
    if token.trim().is_empty() {
        return Err(BotError::Internal(format!(
            "bot {ident:?} has an empty Slack bot token"
        )));
    }
    Ok(token)
}

pub async fn list_bots(pool: &PgPool) -> Result<Vec<BotPayload>> {
    let rows: Vec<BotRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {BOT_COLUMNS} FROM public.bots ORDER BY name ASC, id ASC"
    )))
    .fetch_all(pool)
    .await?;
    hydrate_payloads(pool, rows).await
}

/// Bots that `user_id` is explicitly listed as an editor of.
pub async fn list_bots_for_editor(pool: &PgPool, user_id: i64) -> Result<Vec<BotPayload>> {
    let rows: Vec<BotRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {BOT_COLUMNS} FROM public.bots
         WHERE id IN (SELECT bot_id FROM public.bot_editors WHERE user_id = $1)
         ORDER BY name ASC, id ASC"
    )))
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    hydrate_payloads(pool, rows).await
}

/// Whether `user_id` is listed as an editor of `bot_id`.
pub async fn is_bot_editor(pool: &PgPool, bot_id: i64, user_id: i64) -> Result<bool> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM public.bot_editors WHERE bot_id = $1 AND user_id = $2)",
    )
    .bind(bot_id)
    .bind(user_id)
    .fetch_one(pool)
    .await?;
    Ok(exists)
}

/// Whether `user_id` is listed as an editor of at least one bot.
pub async fn is_any_bot_editor(pool: &PgPool, user_id: i64) -> Result<bool> {
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM public.bot_editors WHERE user_id = $1)")
            .bind(user_id)
            .fetch_one(pool)
            .await?;
    Ok(exists)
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
    let model = clean_optional(input.model);
    let thinking_level = clean_optional(input.thinking_level).map(|s| s.to_ascii_lowercase());
    let access_mode = input.access_mode.trim().to_owned();
    let slack_app_id = clean_optional(input.slack_app_id);
    let slack_bot_user_id = clean_optional(input.slack_bot_user_id);
    let slack_bot_token = clean_optional(input.slack_bot_token);
    let slack_signing_secret = clean_optional(input.slack_signing_secret);
    let slack_app_token = clean_optional(input.slack_app_token);
    let has_slack = slack_app_id.is_some()
        || slack_bot_user_id.is_some()
        || slack_bot_token.is_some()
        || slack_signing_secret.is_some()
        || slack_app_token.is_some();

    let mut errors = FieldErrors::new();
    validate_slug(&slug, &mut errors);
    validate_name(&name, &mut errors);
    validate_access_mode(&access_mode, &mut errors);
    validate_system_prompt(system_prompt.as_deref(), &mut errors);
    validate_model(model.as_deref(), &mut errors);
    validate_thinking_level(thinking_level.as_deref(), &mut errors);
    if has_slack {
        require_present("slack_app_id", &slack_app_id, &mut errors);
        require_present("slack_bot_user_id", &slack_bot_user_id, &mut errors);
        require_present("slack_bot_token", &slack_bot_token, &mut errors);
        validate_slack_app_token(slack_app_token.as_deref(), &mut errors);
        validate_slack_transport_credentials(
            slack_signing_secret.is_some(),
            slack_app_token.is_some(),
            &mut errors,
        );
    }

    let existing_slug: Option<i64> =
        sqlx::query_scalar("SELECT id FROM public.bots WHERE slug = $1")
            .bind(&slug)
            .fetch_optional(pool)
            .await?;
    if existing_slug.is_some() {
        errors.add("slug", "has already been taken");
    }

    let foreign_id = if has_slack {
        Some(ensure_bot_principal_free(pool, &slug, &mut errors).await?)
    } else {
        None
    };

    let allowed_role_ids = validate_role_ids(pool, &input.allowed_role_ids, &mut errors).await?;
    let editor_ids = validate_editor_ids(pool, &input.editor_ids, &mut errors).await?;

    if !errors.is_empty() {
        return Err(BotError::Validation(errors));
    }

    let encrypted_token = match slack_bot_token.as_deref() {
        Some(raw) => Some(encryption::encrypt(raw).await?),
        None => None,
    };
    let encrypted_secret = match slack_signing_secret.as_deref() {
        Some(raw) => Some(encryption::encrypt(raw).await?),
        None => None,
    };
    let encrypted_app_token = match slack_app_token.as_deref() {
        Some(raw) => Some(encryption::encrypt(raw).await?),
        None => None,
    };

    let now = timestamp::now();
    let mut tx = pool.begin().await?;
    let principal_id = match foreign_id {
        Some(foreign_id) => {
            Some(create_bot_principal_in_tx(&mut tx, foreign_id, &name, created_by).await?)
        }
        None => None,
    };
    let row = sqlx::query_as::<_, BotRow>(sqlx::AssertSqlSafe(format!(
        "INSERT INTO public.bots (
            slug, name, description, principal_id, system_prompt, model, thinking_level,
            access_mode, slack_app_id, slack_bot_user_id, slack_bot_token, slack_signing_secret, slack_app_token,
            enabled, created_by_id, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)
         RETURNING {BOT_COLUMNS}"
    )))
    .bind(&slug)
    .bind(&name)
    .bind(&description)
    .bind(principal_id)
    .bind(&system_prompt)
    .bind(&model)
    .bind(&thinking_level)
    .bind(&access_mode)
    .bind(&slack_app_id)
    .bind(&slack_bot_user_id)
    .bind(&encrypted_token)
    .bind(&encrypted_secret)
    .bind(&encrypted_app_token)
    .bind(input.enabled)
    .bind(created_by)
    .bind(now)
    .bind(now)
    .fetch_one(&mut *tx)
    .await?;
    replace_allowed_roles(&mut tx, row.id, &allowed_role_ids, now).await?;
    replace_editors(&mut tx, row.id, &editor_ids, now).await?;
    tx.commit().await?;

    show_bot(pool, &BotModel::oid(row.id)).await
}

pub async fn update_bot(
    pool: &PgPool,
    ident: &str,
    input: UpdateBotInput,
    actor_id: i64,
) -> BotResult<BotPayload> {
    let mut tx = pool.begin().await?;
    let existing = find_bot_by_ident_with(&mut *tx, ident, true)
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
    let model = match input.model {
        Some(value) => {
            let cleaned = clean_optional(value);
            validate_model(cleaned.as_deref(), &mut errors);
            cleaned
        }
        None => existing.model.clone(),
    };
    let thinking_level = match input.thinking_level {
        Some(value) => {
            let cleaned = clean_optional(value).map(|s| s.to_ascii_lowercase());
            validate_thinking_level(cleaned.as_deref(), &mut errors);
            cleaned
        }
        None => existing.thinking_level.clone(),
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
    // Distinguish explicit `null` (clear) from an empty/omitted secret string
    // (keep the stored encrypted value when staying connected).
    let slack_bot_token = match input.slack_bot_token {
        Some(None) => None,
        Some(Some(raw)) if !raw.trim().is_empty() => Some(encryption::encrypt(raw.trim()).await?),
        _ => existing.slack_bot_token.clone(),
    };
    let slack_signing_secret = match input.slack_signing_secret {
        Some(None) => None,
        Some(Some(raw)) if !raw.trim().is_empty() => Some(encryption::encrypt(raw.trim()).await?),
        _ => existing.slack_signing_secret.clone(),
    };
    let slack_app_token = match input.slack_app_token {
        Some(None) => None,
        Some(Some(raw)) if !raw.trim().is_empty() => {
            let trimmed = raw.trim();
            validate_slack_app_token(Some(trimmed), &mut errors);
            Some(encryption::encrypt(trimmed).await?)
        }
        _ => existing.slack_app_token.clone(),
    };

    let has_slack = slack_app_id.is_some()
        || slack_bot_user_id.is_some()
        || slack_bot_token.is_some()
        || slack_signing_secret.is_some()
        || slack_app_token.is_some();
    if has_slack {
        require_present("slack_app_id", &slack_app_id, &mut errors);
        require_present("slack_bot_user_id", &slack_bot_user_id, &mut errors);
        require_present("slack_bot_token", &slack_bot_token, &mut errors);
        validate_slack_transport_credentials(
            slack_signing_secret.is_some(),
            slack_app_token.is_some(),
            &mut errors,
        );
    }

    let enabled = input.enabled.unwrap_or(existing.enabled);

    let replace_roles = match &input.allowed_role_ids {
        Some(ids) => Some(validate_role_ids(pool, ids, &mut errors).await?),
        None => None,
    };
    let replace_editor_ids = match &input.editor_ids {
        Some(ids) => Some(validate_editor_ids(pool, ids, &mut errors).await?),
        None => None,
    };

    let new_principal_foreign_id = if has_slack && existing.principal_id.is_none() {
        Some(ensure_bot_principal_free(&mut *tx, &existing.slug, &mut errors).await?)
    } else {
        None
    };

    if !errors.is_empty() {
        return Err(BotError::Validation(errors));
    }

    let now = timestamp::now();
    let retired_principal_id = (!has_slack).then_some(existing.principal_id).flatten();
    let principal_id = if !has_slack {
        None
    } else if let Some(foreign_id) = new_principal_foreign_id {
        Some(create_bot_principal_in_tx(&mut tx, foreign_id, &name, actor_id).await?)
    } else {
        existing.principal_id
    };

    sqlx::query(
        "UPDATE public.bots
         SET name = $1,
             description = $2,
             principal_id = $3,
             system_prompt = $4,
             model = $5,
             thinking_level = $6,
             access_mode = $7,
             slack_app_id = $8,
             slack_bot_user_id = $9,
             slack_bot_token = $10,
             slack_signing_secret = $11,
             slack_app_token = $12,
             enabled = $13,
             updated_at = $14
         WHERE id = $15",
    )
    .bind(&name)
    .bind(&description)
    .bind(principal_id)
    .bind(&system_prompt)
    .bind(&model)
    .bind(&thinking_level)
    .bind(&access_mode)
    .bind(&slack_app_id)
    .bind(&slack_bot_user_id)
    .bind(&slack_bot_token)
    .bind(&slack_signing_secret)
    .bind(&slack_app_token)
    .bind(enabled)
    .bind(now)
    .bind(existing.id)
    .execute(&mut *tx)
    .await?;

    if let Some(old_principal_id) = retired_principal_id {
        delete_principal_in_tx(&mut tx, old_principal_id)
            .await
            .map_err(|error| {
                BotError::Internal(format!("failed to delete bot principal: {error:?}"))
            })?;
    }

    if let Some(role_ids) = replace_roles {
        replace_allowed_roles(&mut tx, existing.id, &role_ids, now).await?;
    }
    if let Some(editor_ids) = replace_editor_ids {
        replace_editors(&mut tx, existing.id, &editor_ids, now).await?;
    }

    tx.commit().await?;
    show_bot(pool, &BotModel::oid(existing.id)).await
}

pub async fn delete_bot(pool: &PgPool, ident: &str) -> BotResult<()> {
    let existing = find_bot_by_ident(pool, ident)
        .await?
        .ok_or_else(|| BotError::NotFound("Bot not found".to_owned()))?;
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM public.bots WHERE id = $1")
        .bind(existing.id)
        .execute(&mut *tx)
        .await?;
    if let Some(principal_id) = existing.principal_id {
        delete_principal_in_tx(&mut tx, principal_id)
            .await
            .map_err(|error| {
                BotError::Internal(format!("failed to delete bot principal: {error:?}"))
            })?;
    }
    tx.commit().await?;
    Ok(())
}

/// Active bots with decrypted Slack credentials for `slackbotv2`.
pub async fn list_active_slack_bots(pool: &PgPool) -> Result<Vec<BotSlackRuntime>> {
    let rows: Vec<BotRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {BOT_COLUMNS} FROM public.bots
         WHERE enabled = true AND slack_app_id IS NOT NULL
         ORDER BY id ASC"
    )))
    .fetch_all(pool)
    .await?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let principals = load_principals_map(pool, &rows).await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let (Some(principal_id), Some(app_id), Some(bot_user_id), Some(encrypted_token)) = (
            row.principal_id,
            row.slack_app_id,
            row.slack_bot_user_id,
            row.slack_bot_token,
        ) else {
            continue;
        };
        if row.slack_signing_secret.is_none() && row.slack_app_token.is_none() {
            continue;
        }
        let bot_token = match decrypt_bot_secret(&encrypted_token).await? {
            Some(token) => token,
            None => continue,
        };
        let signing_secret = match row.slack_signing_secret.as_deref() {
            Some(encrypted) => match decrypt_bot_secret(encrypted).await? {
                Some(secret) => Some(secret),
                None => continue,
            },
            None => None,
        };
        let app_token = match row.slack_app_token.as_deref() {
            Some(encrypted) => match decrypt_bot_secret(encrypted).await? {
                Some(token) => Some(token),
                None => continue,
            },
            None => None,
        };
        let principal_foreign_id =
            principal_foreign_id_for(&row.slug, principals.get(&principal_id));
        out.push(BotSlackRuntime {
            id: BotModel::oid(row.id),
            slug: row.slug,
            name: row.name,
            bot_token,
            signing_secret,
            app_token,
            bot_user_id,
            app_id,
            principal_id: PrincipalModel::oid(principal_id),
            principal_foreign_id,
        });
    }
    Ok(out)
}

async fn decrypt_bot_secret(encrypted: &str) -> Result<Option<String>> {
    match encryption::decrypt(encrypted).await {
        Ok(plaintext) => Ok(Some(plaintext)),
        Err(
            error @ crate::Error::Crypto(
                centaur_crypto::CryptoError::KmsTransient(_)
                | centaur_crypto::CryptoError::KekUnavailable
                | centaur_crypto::CryptoError::LegacyKeyUnavailable,
            ),
        ) => Err(error),
        Err(_) => Ok(None),
    }
}

async fn hydrate_bot_runtime(pool: &PgPool, row: BotRow) -> Result<BotSessionRuntime> {
    let principal: Option<PrincipalBrief> = match row.principal_id {
        Some(principal_id) => {
            sqlx::query_as("SELECT id, foreign_id, name FROM public.principals WHERE id = $1")
                .bind(principal_id)
                .fetch_optional(pool)
                .await?
        }
        None => None,
    };
    let allowed_role_ids: Vec<i64> = sqlx::query_scalar(
        "SELECT role_id FROM public.bot_allowed_roles WHERE bot_id = $1 ORDER BY role_id ASC",
    )
    .bind(row.id)
    .fetch_all(pool)
    .await?;
    let principal_foreign_id = row
        .principal_id
        .map(|_| principal_foreign_id_for(&row.slug, principal.as_ref()));
    Ok(BotSessionRuntime {
        id: row.id,
        oid: BotModel::oid(row.id),
        slug: row.slug,
        name: row.name,
        principal_id: row.principal_id,
        principal_foreign_id,
        system_prompt: row.system_prompt,
        model: row.model,
        thinking_level: row.thinking_level,
        access_mode: row.access_mode,
        allowed_role_ids,
        enabled: row.enabled,
    })
}

/// Look up a bot strictly by slug for session creation / execution admission.
pub async fn find_bot_runtime_by_slug(
    pool: &PgPool,
    slug: &str,
) -> Result<Option<BotSessionRuntime>> {
    let Some(row): Option<BotRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {BOT_COLUMNS} FROM public.bots WHERE slug = $1"
    )))
    .bind(slug.trim())
    .fetch_optional(pool)
    .await?
    else {
        return Ok(None);
    };
    hydrate_bot_runtime(pool, row).await.map(Some)
}

/// Look up the enabled default bot configured on a principal identified by
/// `prn_...` OID or `foreign_id`, if any. Used for `nanocode` sessions so
/// channels/principals can run a bot's prompt, model, and thinking level
/// without needing a dedicated Slack app identity.
pub async fn find_default_bot_for_principal(
    pool: &PgPool,
    principal_ident: &str,
) -> Result<Option<BotSessionRuntime>> {
    let ident = principal_ident.trim();
    if ident.is_empty() {
        return Ok(None);
    }
    let row: Option<BotRow> = if let Some(id) = PrincipalModel::decode_oid(ident) {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {BOT_COLUMNS} FROM public.bots
             WHERE enabled = true
               AND id = (SELECT default_bot_id FROM public.principals WHERE id = $1)"
        )))
        .bind(id)
        .fetch_optional(pool)
        .await?
    } else {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {BOT_COLUMNS} FROM public.bots
             WHERE enabled = true
               AND id = (SELECT default_bot_id FROM public.principals WHERE foreign_id = $1)"
        )))
        .bind(ident)
        .fetch_optional(pool)
        .await?
    };
    match row {
        Some(row) => hydrate_bot_runtime(pool, row).await.map(Some),
        None => Ok(None),
    }
}

/// Resolve the Console roles held by the Slack acting user's `user` principal
/// and the Slack channel's `slack_channel` principal.
///
/// Requires `slack_team_id` so user/channel lookups never match principals from
/// another Slack workspace.
pub async fn resolve_slack_caller_roles(
    pool: &PgPool,
    slack_team_id: Option<&str>,
    slack_user_id: Option<&str>,
    slack_channel_id: Option<&str>,
) -> Result<SlackCallerRoles> {
    let mut roles = SlackCallerRoles::default();
    let Some(team_id) = slack_team_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(roles);
    };

    if let Some(user_id) = slack_user_id.map(str::trim).filter(|s| !s.is_empty()) {
        roles.user_role_ids = sqlx::query_scalar(
            "SELECT DISTINCT r.id
             FROM public.principals p
             JOIN public.principal_roles pr ON pr.principal_id = p.id
             JOIN public.roles r ON r.id = pr.role_id
             LEFT JOIN public.users u
               ON u.id = p.console_user_id
              AND u.status = 'active'
             LEFT JOIN public.user_identities ui
               ON ui.user_id = u.id
              AND ui.provider = 'slack'
             WHERE (p.kind = 'user' AND ui.subject = $1 AND ui.team_id = $2)
                OR (p.kind = 'external_slack_user' AND p.slack_user_id = $1 AND p.slack_team_id = $2)
             ORDER BY r.id ASC",
        )
        .bind(user_id)
        .bind(team_id)
        .fetch_all(pool)
        .await?;
    }

    if let Some(channel_id) = slack_channel_id
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with('D'))
    {
        roles.channel_role_ids = sqlx::query_scalar(
            "SELECT DISTINCT r.id
             FROM public.principals p
             JOIN public.principal_roles pr ON pr.principal_id = p.id
             JOIN public.roles r ON r.id = pr.role_id
             WHERE p.kind = 'slack_channel'
               AND p.slack_channel_id = $1
               AND p.slack_team_id = $2
             ORDER BY r.id ASC",
        )
        .bind(channel_id)
        .bind(team_id)
        .fetch_all(pool)
        .await?;
    }

    Ok(roles)
}

/// Resolve the role IDs held directly by a Console principal (used when an MCP
/// subagent invokes a named bot).
pub async fn resolve_principal_caller_roles(
    pool: &PgPool,
    principal_id: i64,
) -> Result<SlackCallerRoles> {
    let user_role_ids = sqlx::query_scalar(
        "SELECT DISTINCT r.id
         FROM public.principal_roles pr
         JOIN public.roles r ON r.id = pr.role_id
         WHERE pr.principal_id = $1
         ORDER BY r.id ASC",
    )
    .bind(principal_id)
    .fetch_all(pool)
    .await?;
    Ok(SlackCallerRoles {
        user_role_ids,
        channel_role_ids: Vec::new(),
    })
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

async fn validate_editor_ids(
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
    let found: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM public.users WHERE id = ANY($1) AND status = 'active' AND email <> $2",
    )
    .bind(&unique)
    .bind(crate::SYSTEM_USER_EMAIL)
    .fetch_all(pool)
    .await?;
    if found.len() != unique.len() {
        errors.add("editor_ids", "contains an unknown or inactive user");
    }
    Ok(unique)
}

async fn replace_editors(
    conn: &mut PgConnection,
    bot_id: i64,
    user_ids: &[i64],
    now: PrimitiveDateTime,
) -> std::result::Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM public.bot_editors WHERE bot_id = $1")
        .bind(bot_id)
        .execute(&mut *conn)
        .await?;
    for user_id in user_ids {
        sqlx::query(
            "INSERT INTO public.bot_editors (bot_id, user_id, created_at)
             VALUES ($1, $2, $3)
             ON CONFLICT (bot_id, user_id) DO NOTHING",
        )
        .bind(bot_id)
        .bind(user_id)
        .bind(now)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

async fn replace_allowed_roles(
    conn: &mut PgConnection,
    bot_id: i64,
    role_ids: &[i64],
    now: PrimitiveDateTime,
) -> std::result::Result<(), sqlx::Error> {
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
    let ids: Vec<i64> = rows.iter().filter_map(|r| r.principal_id).collect();
    if ids.is_empty() {
        return Ok(BTreeMap::new());
    }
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

    let editor_rows: Vec<BotEditorRow> = sqlx::query_as(
        "SELECT be.bot_id, u.id AS user_id, u.email, u.name
         FROM public.bot_editors be
         JOIN public.users u ON u.id = be.user_id
         WHERE be.bot_id = ANY($1) AND u.status = 'active'
         ORDER BY u.email ASC, u.id ASC",
    )
    .bind(&bot_ids)
    .fetch_all(pool)
    .await?;

    let mut editors_by_bot: BTreeMap<i64, Vec<BotEditorRef>> = BTreeMap::new();
    for er in editor_rows {
        editors_by_bot
            .entry(er.bot_id)
            .or_default()
            .push(BotEditorRef {
                id: UserModel::oid(er.user_id),
                email: er.email,
                name: er.name,
            });
    }

    Ok(rows
        .into_iter()
        .map(|row| {
            let principal = row.principal_id.and_then(|pid| principals.get(&pid));
            let principal_foreign_id = row
                .principal_id
                .map(|_| principal_foreign_id_for(&row.slug, principal));
            let principal_name = principal.and_then(|p| p.name.clone());
            BotPayload {
                id: BotModel::oid(row.id),
                slug: row.slug,
                name: row.name,
                description: row.description,
                principal_id: row.principal_id.map(PrincipalModel::oid),
                principal_foreign_id,
                principal_name,
                system_prompt: row.system_prompt,
                model: row.model,
                thinking_level: row.thinking_level,
                access_mode: row.access_mode,
                allowed_roles: roles_by_bot.remove(&row.id).unwrap_or_default(),
                editors: editors_by_bot.remove(&row.id).unwrap_or_default(),
                slack_mode: if row.slack_app_token.is_some() {
                    Some("socket".to_owned())
                } else if row.slack_app_id.is_some() {
                    Some("webhook".to_owned())
                } else {
                    None
                },
                slack_app_id: row.slack_app_id,
                slack_bot_user_id: row.slack_bot_user_id,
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
            channel_role_ids: vec![],
        };
        assert!(user_only.is_allowed("roles", &[10, 20]));
        assert!(!user_only.is_allowed("roles", &[30]));

        let channel_only = SlackCallerRoles {
            user_role_ids: vec![],
            channel_role_ids: vec![20],
        };
        assert!(channel_only.is_allowed("roles", &[10, 20]));
        assert!(!channel_only.is_allowed("roles", &[30]));
    }

    #[test]
    fn validates_optional_model_and_thinking_level() {
        let mut errors = FieldErrors::new();
        validate_model(None, &mut errors);
        validate_model(Some("claude-opus-5-5"), &mut errors);
        validate_model(Some("google/gemini-4-neon"), &mut errors);
        for level in BOT_THINKING_LEVELS {
            validate_thinking_level(Some(level), &mut errors);
        }
        validate_thinking_level(None, &mut errors);
        assert!(errors.is_empty());

        let mut invalid = FieldErrors::new();
        validate_model(Some("bad model"), &mut invalid);
        validate_model(Some("google/"), &mut invalid);
        validate_thinking_level(Some("turbo"), &mut invalid);
        assert!(!invalid.is_empty());
    }

    #[test]
    fn validates_slack_app_token_prefix() {
        let mut ok = FieldErrors::new();
        validate_slack_app_token(None, &mut ok);
        validate_slack_app_token(Some("xapp-1-A123-456-abc"), &mut ok);
        assert!(ok.is_empty());

        let mut bad = FieldErrors::new();
        validate_slack_app_token(Some("xoxb-not-an-app-token"), &mut bad);
        assert!(!bad.is_empty());

        let mut both = FieldErrors::new();
        validate_slack_transport_credentials(true, true, &mut both);
        assert!(!both.is_empty());

        let mut neither = FieldErrors::new();
        validate_slack_transport_credentials(false, false, &mut neither);
        assert!(!neither.is_empty());

        let mut webhook = FieldErrors::new();
        validate_slack_transport_credentials(true, false, &mut webhook);
        assert!(webhook.is_empty());

        let mut socket = FieldErrors::new();
        validate_slack_transport_credentials(false, true, &mut socket);
        assert!(socket.is_empty());
    }
}
