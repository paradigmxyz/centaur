//! Read-only Console API endpoint for the canonical harness/model/reasoning
//! catalog, merged with deployment-level `CODEX_CUSTOM_PROVIDERS`.

use std::env;

use axum::{response::Response, routing::get};
use centaur_console_db::ConsoleUser;
use centaur_session_core::catalog::catalog;

use crate::console::{guard::GuardedRoutes, http::json_data};

pub(crate) fn console(routes: GuardedRoutes) -> GuardedRoutes {
    routes.console_user("/model_catalog", get(show_handler))
}

async fn show_handler(_user: ConsoleUser) -> Response {
    let custom_providers = env::var("CODEX_CUSTOM_PROVIDERS").ok();
    let payload = catalog().with_runtime_overlay(custom_providers.as_deref(), None);
    json_data(payload)
}
