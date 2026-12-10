//! Independent schema migrator for `centaur-watch`.
//!
//! Tracks applied migrations in `centaur_watch_migrations._sqlx_migrations`
//! (mirroring `centaur-brain`'s migrator) so Watch migrations never collide
//! with upstream `centaur-session-sqlx` (`00NN`) sequences.

use sqlx::{PgPool, migrate::Migrator};

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

const TRACKING_SCHEMA: &str = "centaur_watch_migrations";

/// Applies `centaur-watch` migrations using a dedicated connection from `pool`,
/// resetting `search_path` before returning the connection to the pool.
pub async fn run(pool: &PgPool) -> Result<(), sqlx::Error> {
    let mut conn = pool.acquire().await?;
    let result = async {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "create schema if not exists {TRACKING_SCHEMA}"
        )))
        .execute(&mut *conn)
        .await?;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "set search_path to {TRACKING_SCHEMA}, public"
        )))
        .execute(&mut *conn)
        .await?;
        MIGRATOR
            .run(&mut *conn)
            .await
            .map_err(|error| sqlx::Error::Protocol(format!("centaur-watch migration failed: {error}")))
    }
    .await;

    // Always restore default search_path before releasing back to the pool.
    let _ = sqlx::raw_sql("set search_path to public")
        .execute(&mut *conn)
        .await;
    result
}
