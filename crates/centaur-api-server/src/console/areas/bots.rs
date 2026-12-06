//! Console area: named Slack bots backed by Centaur brain + Code Mode.

use axum::{
    extract::{Path, State},
    response::Response,
    routing::get,
};
use centaur_console_db::{
    ConsoleUser,
    areas::bots::{
        BotError, CreateBotInput, UpdateBotInput, create_bot, delete_bot, list_bots, show_bot,
        update_bot,
    },
    model::{ConsoleModel, Role as RoleModel},
};
use serde::Deserialize;
use serde_json::json;

use crate::{
    AppState,
    console::{
        guard::GuardedRoutes,
        http::{ConsoleError, created_data, json_data, no_content},
        request::ConsoleData,
    },
};

pub(crate) fn console(routes: GuardedRoutes) -> GuardedRoutes {
    routes
        .console_admin("/bots", get(list_handler).post(create_handler))
        .console_admin(
            "/bots/{id}",
            get(show_handler)
                .patch(update_handler)
                .delete(delete_handler),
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
    slack_app_id: Option<String>,
    #[serde(default)]
    slack_bot_user_id: Option<String>,
    #[serde(default)]
    slack_bot_token: Option<String>,
    #[serde(default)]
    slack_signing_secret: Option<String>,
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
    #[serde(default, deserialize_with = "deserialize_nullable")]
    slack_app_id: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    slack_bot_user_id: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    slack_bot_token: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    slack_signing_secret: Option<Option<String>>,
    #[serde(default)]
    enabled: Option<bool>,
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

async fn list_handler(State(state): State<AppState>) -> Result<Response, ConsoleError> {
    let pool = state.console_session_db().map_err(ConsoleError::internal)?;
    let bots = list_bots(&pool).await.map_err(ConsoleError::internal)?;
    Ok(json_data(bots))
}

async fn show_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, ConsoleError> {
    let pool = state.console_session_db().map_err(ConsoleError::internal)?;
    let bot = show_bot(&pool, &id).await.map_err(map_bot_error)?;
    Ok(json_data(bot))
}

async fn create_handler(
    State(state): State<AppState>,
    user: ConsoleUser,
    ConsoleData(body): ConsoleData<CreateBotBody>,
) -> Result<Response, ConsoleError> {
    let pool = state.console_session_db().map_err(ConsoleError::internal)?;
    let allowed_role_ids = resolve_role_refs(&pool, &body.allowed_role_ids).await?;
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
            slack_app_id: body.slack_app_id,
            slack_bot_user_id: body.slack_bot_user_id,
            slack_bot_token: body.slack_bot_token,
            slack_signing_secret: body.slack_signing_secret,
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
    let allowed_role_ids = match &body.allowed_role_ids {
        Some(refs) => Some(resolve_role_refs(&pool, refs).await?),
        None => None,
    };
    let bot = update_bot(
        &pool,
        &id,
        UpdateBotInput {
            name: body.name,
            description: body.description,
            system_prompt: body.system_prompt,
            model: body.model,
            thinking_level: body.thinking_level,
            access_mode: body.access_mode,
            allowed_role_ids,
            slack_app_id: body.slack_app_id,
            slack_bot_user_id: body.slack_bot_user_id,
            slack_bot_token: body.slack_bot_token,
            slack_signing_secret: body.slack_signing_secret,
            enabled: body.enabled,
        },
        user.id,
    )
    .await
    .map_err(map_bot_error)?;
    Ok(json_data(bot))
}

async fn delete_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, ConsoleError> {
    let pool = state.console_session_db().map_err(ConsoleError::internal)?;
    delete_bot(&pool, &id).await.map_err(map_bot_error)?;
    Ok(no_content())
}
