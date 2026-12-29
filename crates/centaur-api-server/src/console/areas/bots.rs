//! Console area: named bots backed by Centaur brain + Code Mode, with
//! optional dedicated Slack app identity and per-bot non-admin editors.

use axum::{
    Extension,
    extract::{Path, State},
    http::StatusCode,
    response::Response,
    routing::{delete, get, post},
};
use centaur_console_db::{
    ConsoleUser,
    areas::bots::{
        BotError, CreateBotInput, UpdateBotInput, create_bot, delete_bot, find_bot_by_ident,
        is_bot_editor, list_bots, list_bots_for_editor, show_bot, update_bot,
    },
    model::{ConsoleModel, Role as RoleModel, User as UserModel},
};
use serde::Deserialize;
use serde_json::json;

use crate::{
    AppState,
    auth::Capability,
    console::{
        guard::GuardedRoutes,
        http::{ConsoleError, created_data, json_data, no_content},
        request::ConsoleData,
        sandbox::{SandboxContext, sandbox_actor},
    },
};

pub(crate) fn console(routes: GuardedRoutes) -> GuardedRoutes {
    routes
        .console_user("/bots", get(list_handler))
        .console_admin("/bots", post(create_handler))
        .console_user("/bots/{id}", get(show_handler).patch(update_handler))
        .console_admin("/bots/{id}", delete(delete_handler))
}

pub(crate) fn sandbox(routes: GuardedRoutes) -> GuardedRoutes {
    routes
        .sandbox(
            "/bots",
            get(sandbox_list_handler),
            Capability::SandboxPermissions,
        )
        .sandbox(
            "/bots/{id}",
            get(sandbox_show_handler).patch(sandbox_update_handler),
            Capability::SandboxPermissions,
        )
}

#[derive(Deserialize)]
struct CreateBotBody {
    slug: String,
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    system_prompt: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    thinking_level: Option<String>,
    #[serde(default = "default_access_mode")]
    access_mode: String,
    #[serde(default)]
    allowed_role_ids: Vec<String>,
    #[serde(default)]
    editor_ids: Vec<String>,
    #[serde(default)]
    slack_app_id: Option<String>,
    #[serde(default)]
    slack_bot_user_id: Option<String>,
    #[serde(default)]
    slack_bot_token: Option<String>,
    #[serde(default)]
    slack_signing_secret: Option<String>,
    #[serde(default)]
    slack_app_token: Option<String>,
    #[serde(default = "default_enabled")]
    enabled: bool,
}

fn default_access_mode() -> String {
    "roles".to_owned()
}

fn default_enabled() -> bool {
    true
}

#[derive(Deserialize)]
struct UpdateBotBody {
    #[serde(default)]
    name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    description: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    system_prompt: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    model: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    thinking_level: Option<Option<String>>,
    #[serde(default)]
    access_mode: Option<String>,
    #[serde(default)]
    allowed_role_ids: Option<Vec<String>>,
    #[serde(default)]
    editor_ids: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    slack_app_id: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    slack_bot_user_id: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    slack_bot_token: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    slack_signing_secret: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    slack_app_token: Option<Option<String>>,
    #[serde(default)]
    enabled: Option<bool>,
}

impl UpdateBotBody {
    /// Fields only a Console admin may change. Non-admin editors may update
    /// behavioral fields (name, description, system_prompt, model,
    /// thinking_level).
    fn touches_admin_only_fields(&self) -> bool {
        self.access_mode.is_some()
            || self.allowed_role_ids.is_some()
            || self.editor_ids.is_some()
            || self.slack_app_id.is_some()
            || self.slack_bot_user_id.is_some()
            || self.slack_bot_token.is_some()
            || self.slack_signing_secret.is_some()
            || self.slack_app_token.is_some()
            || self.enabled.is_some()
    }
}

fn deserialize_nullable<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Some(Option::deserialize(deserializer)?))
}

fn map_bot_error(error: BotError) -> ConsoleError {
    match error {
        BotError::NotFound(message) => ConsoleError::not_found(message),
        BotError::BadRequest(message) => ConsoleError::bad_request(message),
        BotError::Validation(errors) => ConsoleError::from(errors),
        BotError::Database(error) => ConsoleError::internal(error),
        BotError::Encryption(error) => ConsoleError::internal(error),
        BotError::Internal(message) => ConsoleError::internal(message),
    }
}

async fn resolve_role_refs(pool: &sqlx::PgPool, refs: &[String]) -> Result<Vec<i64>, ConsoleError> {
    let mut ids = Vec::with_capacity(refs.len());
    for raw in refs {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(id) = RoleModel::decode_oid(trimmed) {
            ids.push(id);
            continue;
        }
        let found: Option<i64> =
            sqlx::query_scalar("SELECT id FROM public.roles WHERE foreign_id = $1")
                .bind(trimmed)
                .fetch_optional(pool)
                .await
                .map_err(ConsoleError::internal)?;
        let Some(id) = found else {
            return Err(ConsoleError::validation_failed(json!({
                "allowed_role_ids": [format!("unknown role {trimmed:?}")]
            })));
        };
        ids.push(id);
    }
    Ok(ids)
}

async fn resolve_editor_refs(
    pool: &sqlx::PgPool,
    refs: &[String],
) -> Result<Vec<i64>, ConsoleError> {
    let mut ids = Vec::with_capacity(refs.len());
    for raw in refs {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(id) = UserModel::decode_oid(trimmed) {
            ids.push(id);
            continue;
        }
        let found: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM public.users
             WHERE lower(email) = lower($1) AND status = 'active' AND email <> $2",
        )
        .bind(trimmed)
        .bind(centaur_console_db::SYSTEM_USER_EMAIL)
        .fetch_optional(pool)
        .await
        .map_err(ConsoleError::internal)?;
        let Some(id) = found else {
            return Err(ConsoleError::validation_failed(json!({
                "editor_ids": [format!("unknown or inactive user {trimmed:?}")]
            })));
        };
        ids.push(id);
    }
    Ok(ids)
}

async fn require_can_access_bot(
    pool: &sqlx::PgPool,
    ident: &str,
    user_id: i64,
    is_admin: bool,
) -> Result<(), ConsoleError> {
    if is_admin {
        return Ok(());
    }
    let Some(row) = find_bot_by_ident(pool, ident)
        .await
        .map_err(ConsoleError::internal)?
    else {
        return Err(ConsoleError::not_found("Bot not found"));
    };
    if !is_bot_editor(pool, row.id, user_id)
        .await
        .map_err(ConsoleError::internal)?
    {
        return Err(ConsoleError::not_found("Bot not found"));
    }
    Ok(())
}

async fn list_for_actor(
    pool: &sqlx::PgPool,
    user_id: i64,
    is_admin: bool,
) -> Result<Response, ConsoleError> {
    let bots = if is_admin {
        list_bots(pool).await
    } else {
        list_bots_for_editor(pool, user_id).await
    }
    .map_err(ConsoleError::internal)?;
    Ok(json_data(bots))
}

async fn show_for_actor(
    pool: &sqlx::PgPool,
    ident: &str,
    user_id: i64,
    is_admin: bool,
) -> Result<Response, ConsoleError> {
    require_can_access_bot(pool, ident, user_id, is_admin).await?;
    let bot = show_bot(pool, ident).await.map_err(map_bot_error)?;
    Ok(json_data(bot))
}

async fn update_for_actor(
    pool: &sqlx::PgPool,
    ident: &str,
    user_id: i64,
    is_admin: bool,
    body: UpdateBotBody,
) -> Result<Response, ConsoleError> {
    require_can_access_bot(pool, ident, user_id, is_admin).await?;
    if !is_admin && body.touches_admin_only_fields() {
        return Err(ConsoleError::new(
            StatusCode::FORBIDDEN,
            "only Console admins may change Slack app, access, enabled, or editor settings",
        ));
    }
    let allowed_role_ids = match &body.allowed_role_ids {
        Some(refs) => Some(resolve_role_refs(pool, refs).await?),
        None => None,
    };
    let editor_ids = match &body.editor_ids {
        Some(refs) => Some(resolve_editor_refs(pool, refs).await?),
        None => None,
    };
    let bot = update_bot(
        pool,
        ident,
        UpdateBotInput {
            name: body.name,
            description: body.description,
            system_prompt: body.system_prompt,
            model: body.model,
            thinking_level: body.thinking_level,
            access_mode: body.access_mode,
            allowed_role_ids,
            editor_ids,
            slack_app_id: body.slack_app_id,
            slack_bot_user_id: body.slack_bot_user_id,
            slack_bot_token: body.slack_bot_token,
            slack_signing_secret: body.slack_signing_secret,
            slack_app_token: body.slack_app_token,
            enabled: body.enabled,
        },
        user_id,
    )
    .await
    .map_err(map_bot_error)?;
    Ok(json_data(bot))
}

// --- Console handlers ------------------------------------------------------

async fn list_handler(
    State(state): State<AppState>,
    user: ConsoleUser,
) -> Result<Response, ConsoleError> {
    let pool = state.console_session_db().map_err(ConsoleError::internal)?;
    list_for_actor(&pool, user.id, user.admin).await
}

async fn show_handler(
    State(state): State<AppState>,
    user: ConsoleUser,
    Path(id): Path<String>,
) -> Result<Response, ConsoleError> {
    let pool = state.console_session_db().map_err(ConsoleError::internal)?;
    show_for_actor(&pool, &id, user.id, user.admin).await
}

async fn create_handler(
    State(state): State<AppState>,
    user: ConsoleUser,
    ConsoleData(body): ConsoleData<CreateBotBody>,
) -> Result<Response, ConsoleError> {
    let pool = state.console_session_db().map_err(ConsoleError::internal)?;
    let allowed_role_ids = resolve_role_refs(&pool, &body.allowed_role_ids).await?;
    let editor_ids = resolve_editor_refs(&pool, &body.editor_ids).await?;
    let bot = create_bot(
        &pool,
        CreateBotInput {
            slug: body.slug,
            name: body.name,
            description: body.description,
            system_prompt: body.system_prompt,
            model: body.model,
            thinking_level: body.thinking_level,
            access_mode: body.access_mode,
            allowed_role_ids,
            editor_ids,
            slack_app_id: body.slack_app_id,
            slack_bot_user_id: body.slack_bot_user_id,
            slack_bot_token: body.slack_bot_token,
            slack_signing_secret: body.slack_signing_secret,
            slack_app_token: body.slack_app_token,
            enabled: body.enabled,
        },
        user.id,
    )
    .await
    .map_err(map_bot_error)?;
    Ok(created_data(bot))
}

async fn update_handler(
    State(state): State<AppState>,
    user: ConsoleUser,
    Path(id): Path<String>,
    ConsoleData(body): ConsoleData<UpdateBotBody>,
) -> Result<Response, ConsoleError> {
    let pool = state.console_session_db().map_err(ConsoleError::internal)?;
    update_for_actor(&pool, &id, user.id, user.admin, body).await
}

async fn delete_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, ConsoleError> {
    let pool = state.console_session_db().map_err(ConsoleError::internal)?;
    delete_bot(&pool, &id).await.map_err(map_bot_error)?;
    Ok(no_content())
}

// --- Sandbox / Code Mode handlers ------------------------------------------

async fn require_sandbox_actor(
    pool: &sqlx::PgPool,
    context: &SandboxContext,
) -> Result<(ConsoleUser, bool), ConsoleError> {
    sandbox_actor(pool, context)
        .await
        .map_err(ConsoleError::internal)?
        .ok_or_else(|| {
            ConsoleError::new(
                StatusCode::FORBIDDEN,
                "sandbox principal is not linked to an active Console user",
            )
        })
}

async fn sandbox_list_handler(
    State(state): State<AppState>,
    Extension(context): Extension<SandboxContext>,
) -> Result<Response, ConsoleError> {
    let pool = state.console_session_db().map_err(ConsoleError::internal)?;
    let (user, is_admin) = require_sandbox_actor(&pool, &context).await?;
    list_for_actor(&pool, user.id, is_admin).await
}

async fn sandbox_show_handler(
    State(state): State<AppState>,
    Extension(context): Extension<SandboxContext>,
    Path(id): Path<String>,
) -> Result<Response, ConsoleError> {
    let pool = state.console_session_db().map_err(ConsoleError::internal)?;
    let (user, is_admin) = require_sandbox_actor(&pool, &context).await?;
    show_for_actor(&pool, &id, user.id, is_admin).await
}

async fn sandbox_update_handler(
    State(state): State<AppState>,
    Extension(context): Extension<SandboxContext>,
    Path(id): Path<String>,
    ConsoleData(body): ConsoleData<UpdateBotBody>,
) -> Result<Response, ConsoleError> {
    let pool = state.console_session_db().map_err(ConsoleError::internal)?;
    let (user, is_admin) = require_sandbox_actor(&pool, &context).await?;
    update_for_actor(&pool, &id, user.id, is_admin, body).await
}
