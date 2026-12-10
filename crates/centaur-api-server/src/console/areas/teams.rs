//! Console team ownership and membership routes.

use axum::{
    extract::{Path, State},
    http::Method,
    response::Response,
    routing::{delete, get, post},
};
use centaur_console_db::{
    ConsoleUser,
    areas::teams::{self, TeamWrite},
    model::{ConsoleModel, Team, User},
};
use serde::Deserialize;

use super::pool;
use crate::{
    AppState,
    auth::Capability::{ConsoleAdmin, ConsoleUser as ConsoleUserAccess},
    console::{
        guard::GuardedRoutes,
        http::{ConsoleError, created_data, json_data, no_content},
        request::ConsoleData,
    },
};

pub(super) fn console(routes: GuardedRoutes) -> GuardedRoutes {
    routes
        .methods(
            "/teams",
            get(list).post(create),
            [
                (Method::GET, ConsoleUserAccess),
                (Method::HEAD, ConsoleUserAccess),
                (Method::POST, ConsoleAdmin),
            ],
        )
        .methods(
            "/teams/{id}",
            get(show).patch(update).delete(destroy),
            [
                (Method::GET, ConsoleUserAccess),
                (Method::HEAD, ConsoleUserAccess),
                (Method::PATCH, ConsoleAdmin),
                (Method::DELETE, ConsoleAdmin),
            ],
        )
        .console_admin("/teams/{id}/members", post(add_member))
        .console_admin("/teams/{id}/members/{user_id}", delete(remove_member))
}

fn team_id(id: &str) -> Result<i64, ConsoleError> {
    Ok(Team::decode_oid(id).ok_or_else(Team::not_found)?)
}

async fn list(State(state): State<AppState>, user: ConsoleUser) -> Result<Response, ConsoleError> {
    let pool = pool(&state)?;
    Ok(json_data(
        teams::list_teams(&pool, (!user.admin).then_some(user.id)).await?,
    ))
}

async fn show(
    State(state): State<AppState>,
    user: ConsoleUser,
    Path(id): Path<String>,
) -> Result<Response, ConsoleError> {
    let pool = pool(&state)?;
    let team = teams::show_team(&pool, team_id(&id)?, (!user.admin).then_some(user.id)).await?;
    Ok(json_data(team))
}

async fn create(
    State(state): State<AppState>,
    user: ConsoleUser,
    ConsoleData(write): ConsoleData<TeamWrite>,
) -> Result<Response, ConsoleError> {
    let team = teams::create_team(&pool(&state)?, &write, user.id).await?;
    Ok(created_data(team))
}

async fn update(
    State(state): State<AppState>,
    Path(id): Path<String>,
    ConsoleData(write): ConsoleData<TeamWrite>,
) -> Result<Response, ConsoleError> {
    let team = teams::update_team(&pool(&state)?, team_id(&id)?, &write).await?;
    Ok(json_data(team))
}

async fn destroy(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, ConsoleError> {
    teams::delete_team(&pool(&state)?, team_id(&id)?).await?;
    Ok(no_content())
}

#[derive(Deserialize)]
struct AddMember {
    email: String,
}

async fn add_member(
    State(state): State<AppState>,
    user: ConsoleUser,
    Path(id): Path<String>,
    ConsoleData(write): ConsoleData<AddMember>,
) -> Result<Response, ConsoleError> {
    let member = teams::add_member(&pool(&state)?, team_id(&id)?, &write.email, user.id).await?;
    Ok(created_data(member))
}

async fn remove_member(
    State(state): State<AppState>,
    Path((id, user_id)): Path<(String, String)>,
) -> Result<Response, ConsoleError> {
    let user_id = User::decode_oid(&user_id).ok_or_else(User::not_found)?;
    teams::remove_member(&pool(&state)?, team_id(&id)?, user_id).await?;
    Ok(no_content())
}
