//! Console admin endpoints for rewriting legacy Active Record encrypted fields
//! to the KMS v2 envelope format in the background.

use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use centaur_console_db::{
    ConsoleUser,
    areas::encryption::{
        count_encrypted_fields, global_cipher, is_reencryption_locked, reencrypt_legacy_fields,
        try_acquire_reencryption_lock,
    },
};
use serde::Serialize;
use serde_json::json;

use super::common;
use crate::{
    AppState,
    console::{
        guard::GuardedRoutes,
        http::{ConsoleError, json_data},
    },
};

#[derive(Serialize)]
struct EncryptionMigrationStatus {
    write_v2_enabled: bool,
    has_legacy_key: bool,
    running: bool,
    legacy_count: i64,
    v2_count: i64,
}

pub(super) fn console(routes: GuardedRoutes) -> GuardedRoutes {
    routes
        .console_admin("/system_settings/encryption_migration", get(status))
        .console_admin("/system_settings/encryption_migration/run", post(trigger))
}

async fn load_status(
    pool: &sqlx::PgPool,
    force_running: bool,
) -> Result<EncryptionMigrationStatus, ConsoleError> {
    let cipher = global_cipher().ok();
    let counts = count_encrypted_fields(pool).await?;
    let running = force_running || is_reencryption_locked(pool).await?;
    Ok(EncryptionMigrationStatus {
        write_v2_enabled: cipher.as_ref().is_some_and(|c| c.writes_v2()),
        has_legacy_key: cipher.as_ref().is_some_and(|c| c.has_legacy_key()),
        running,
        legacy_count: counts.legacy_count,
        v2_count: counts.v2_count,
    })
}

async fn status(
    State(state): State<AppState>,
    _user: ConsoleUser,
) -> Result<Response, ConsoleError> {
    let pool = common::pool(&state)?;
    Ok(json_data(load_status(&pool, false).await?))
}

async fn trigger(
    State(state): State<AppState>,
    user: ConsoleUser,
) -> Result<Response, ConsoleError> {
    let pool = common::pool(&state)?;
    let cipher = global_cipher()
        .map_err(|_| ConsoleError::unprocessable("Console encryption keys are not configured."))?;
    if !cipher.writes_v2() {
        return Err(ConsoleError::unprocessable(
            "KMS v2 encryption is not enabled for writes on this server.",
        ));
    }
    if !cipher.has_legacy_key() {
        return Err(ConsoleError::unprocessable(
            "Legacy Active Record encryption keys are not configured; cannot decrypt legacy fields.",
        ));
    }

    let Some(lock) = try_acquire_reencryption_lock(&pool).await? else {
        return Err(ConsoleError::new(
            StatusCode::CONFLICT,
            "An encryption migration job is already running.",
        ));
    };

    // Build the response before spawning so a failure here cannot 500 after
    // starting the job (if this fails, dropping `lock` releases it).
    let payload = load_status(&pool, true).await?;

    let bg_pool = pool.clone();
    let triggered_by = user.id;
    tokio::spawn(async move {
        tracing::info!(
            triggered_by_user_id = triggered_by,
            "console encryption migration started"
        );
        match reencrypt_legacy_fields(&bg_pool, &cipher).await {
            Ok(report) => tracing::info!(
                triggered_by_user_id = triggered_by,
                rewritten = report.rewritten,
                skipped = report.skipped,
                failed = report.failed,
                "console encryption migration finished"
            ),
            Err(error) => tracing::error!(
                triggered_by_user_id = triggered_by,
                error = %error,
                "console encryption migration failed"
            ),
        }
        lock.release().await;
    });

    Ok((StatusCode::ACCEPTED, Json(json!({ "data": payload }))).into_response())
}
