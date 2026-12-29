//! Console's database column encryption and legacy-to-v2 re-encryption helpers.
//!
//! Built once from `CENTAUR_KMS_KEY_NAME`, `CENTAUR_ENVELOPE_WRITE_V2`, and
//! `CENTAUR_CONSOLE_AR_ENCRYPTION_*` environment variables.

use std::sync::{Arc, OnceLock};

use centaur_crypto::{CryptoError, SecretCipher, Zeroizing, is_v2_ciphertext};
use sqlx::{PgPool, Postgres, pool::PoolConnection};

use crate::{Error, Result};

/// Advisory lock key pair (`"CENT"`, `"KMS2"`) ensuring only one re-encryption
/// job runs at a time across all `api-rs` replicas.
const REENCRYPTION_LOCK_CLASS: i32 = 0x4345_4e54;
const REENCRYPTION_LOCK_OBJ: i32 = 0x4b4d_5332;
const REENCRYPT_BATCH_SIZE: i64 = 100;

/// Every Console `(table, columns)` group storing encrypted secret material.
const ENCRYPTED_TABLES: &[(&str, &[&str])] = &[
    ("secret_sources", &["secret"]),
    ("oauth_apps", &["client_secret"]),
    (
        "broker_credentials",
        &[
            "access_token",
            "refresh_token",
            "client_secret",
            "username",
            "password",
            "api_key",
            "private_key",
            "token_endpoint_headers",
        ],
    ),
    (
        "bots",
        &["slack_bot_token", "slack_signing_secret", "slack_app_token"],
    ),
];

/// Aggregate counts of legacy Active Record vs KMS v2 ciphertexts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EncryptionCounts {
    pub legacy_count: i64,
    pub v2_count: i64,
}

/// Summary counters for a legacy-to-v2 re-encryption run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReencryptReport {
    pub rewritten: u64,
    pub skipped: u64,
    pub failed: u64,
}

/// Guard holding the cluster-wide re-encryption advisory lock on a dedicated
/// Postgres connection. Always closes/detaches the connection rather than
/// returning a session-locked connection to the pool.
pub struct ReencryptionLock {
    conn: Option<PoolConnection<Postgres>>,
}

impl ReencryptionLock {
    pub async fn release(mut self) {
        if let Some(mut conn) = self.conn.take() {
            let _ = sqlx::query("SELECT pg_advisory_unlock($1, $2)")
                .bind(REENCRYPTION_LOCK_CLASS)
                .bind(REENCRYPTION_LOCK_OBJ)
                .execute(&mut *conn)
                .await;
            let _ = conn.close().await;
        }
    }
}

impl Drop for ReencryptionLock {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            // Detach so a panic/drop closes the raw session instead of
            // returning a still-locked connection to the pool.
            drop(conn.detach());
        }
    }
}

static CIPHER: OnceLock<std::result::Result<Arc<SecretCipher>, String>> = OnceLock::new();

pub fn global_cipher() -> Result<Arc<SecretCipher>> {
    CIPHER
        .get_or_init(|| {
            SecretCipher::from_env(
                "CENTAUR_CONSOLE_AR_ENCRYPTION_PRIMARY_KEY",
                "CENTAUR_CONSOLE_AR_ENCRYPTION_KEY_DERIVATION_SALT",
            )
            .map(Arc::new)
            .map_err(|error| error.to_string())
        })
        .as_ref()
        .map(Arc::clone)
        .map_err(|message| Error::InvalidData(message.clone()))
}

pub async fn encrypt(plaintext: &str) -> Result<String> {
    Ok(global_cipher()?.encrypt(plaintext).await?)
}

pub async fn decrypt(ciphertext: &str) -> Result<String> {
    Ok(global_cipher()?.decrypt(ciphertext).await?)
}

/// Counts legacy Active Record (`{...}`) and KMS v2 (`v2.*`) ciphertexts across
/// all encrypted Console tables (one scan per table).
pub async fn count_encrypted_fields(pool: &PgPool) -> Result<EncryptionCounts> {
    let mut counts = EncryptionCounts::default();
    for &(table, cols) in ENCRYPTED_TABLES {
        let legacy_sum = cols
            .iter()
            .map(|c| format!("COUNT(*) FILTER (WHERE {c} LIKE '{{%')"))
            .collect::<Vec<_>>()
            .join(" + ");
        let v2_sum = cols
            .iter()
            .map(|c| format!("COUNT(*) FILTER (WHERE {c} LIKE 'v2.%')"))
            .collect::<Vec<_>>()
            .join(" + ");
        let sql = format!("SELECT ({legacy_sum})::bigint, ({v2_sum})::bigint FROM public.{table}");
        let (legacy, v2): (i64, i64) = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .fetch_one(pool)
            .await?;
        counts.legacy_count += legacy;
        counts.v2_count += v2;
    }
    Ok(counts)
}

/// Returns `true` when any database session holds the re-encryption advisory lock.
pub async fn is_reencryption_locked(pool: &PgPool) -> Result<bool> {
    let locked: bool = sqlx::query_scalar(
        "SELECT EXISTS ( \
            SELECT 1 FROM pg_locks \
            WHERE locktype = 'advisory' \
              AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
              AND classid = $1 AND objid = $2 AND objsubid = 2 AND granted \
        )",
    )
    .bind(REENCRYPTION_LOCK_CLASS)
    .bind(REENCRYPTION_LOCK_OBJ)
    .fetch_one(pool)
    .await?;
    Ok(locked)
}

/// Acquires the cluster-wide re-encryption advisory lock on a dedicated connection.
pub async fn try_acquire_reencryption_lock(pool: &PgPool) -> Result<Option<ReencryptionLock>> {
    let mut conn = pool.acquire().await?;
    // Never return this connection to the pool even if the request future is
    // cancelled while `pg_try_advisory_lock` is in flight.
    conn.close_on_drop();
    let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1, $2)")
        .bind(REENCRYPTION_LOCK_CLASS)
        .bind(REENCRYPTION_LOCK_OBJ)
        .fetch_one(&mut *conn)
        .await?;
    Ok(locked.then_some(ReencryptionLock { conn: Some(conn) }))
}

/// Rewrites every legacy Active Record ciphertext (`{...}`) across all
/// encrypted Console columns to KMS v2 using optimistic compare-and-swap updates
/// and read-back verification before overwriting.
pub async fn reencrypt_legacy_fields(
    pool: &PgPool,
    cipher: &SecretCipher,
) -> Result<ReencryptReport> {
    if !cipher.writes_v2() {
        return Err(Error::InvalidData(
            "KMS v2 encryption is not enabled for writes".to_owned(),
        ));
    }
    if !cipher.has_legacy_key() {
        return Err(Error::InvalidData(
            "legacy Active Record encryption keys are not configured".to_owned(),
        ));
    }

    // Ensure a write DEK is minted/available before scanning rows.
    cipher.pin_write_dek().await?;

    let mut report = ReencryptReport::default();
    for &(table, cols) in ENCRYPTED_TABLES {
        for &col in cols {
            let select_sql = format!(
                "SELECT id, {col} FROM public.{table} \
                 WHERE id > $1 AND {col} LIKE '{{%' \
                 ORDER BY id LIMIT $2"
            );
            let update_sql =
                format!("UPDATE public.{table} SET {col} = $2 WHERE id = $1 AND {col} = $3");

            let mut last_id: i64 = 0;
            loop {
                let rows: Vec<(i64, String)> =
                    sqlx::query_as(sqlx::AssertSqlSafe(select_sql.clone()))
                        .bind(last_id)
                        .bind(REENCRYPT_BATCH_SIZE)
                        .fetch_all(pool)
                        .await?;
                if rows.is_empty() {
                    break;
                }
                for (id, old_ct) in rows {
                    last_id = id;
                    let plaintext = match cipher.decrypt(&old_ct).await {
                        Ok(val) => Zeroizing::new(val),
                        Err(_) => {
                            report.failed += 1;
                            continue;
                        }
                    };
                    let new_ct = match cipher.encrypt(&plaintext).await {
                        Ok(val) => val,
                        Err(
                            err @ (CryptoError::KmsTransient(_) | CryptoError::KmsPermanent(_)),
                        ) => {
                            return Err(err.into());
                        }
                        Err(_) => {
                            report.failed += 1;
                            continue;
                        }
                    };
                    // Local round-trip check before overwriting the only copy.
                    if !is_v2_ciphertext(&new_ct) {
                        report.failed += 1;
                        continue;
                    }
                    match cipher.decrypt(&new_ct).await {
                        Ok(rt) => {
                            if Zeroizing::new(rt) != plaintext {
                                report.failed += 1;
                                continue;
                            }
                        }
                        Err(
                            err @ (CryptoError::KmsTransient(_) | CryptoError::KmsPermanent(_)),
                        ) => {
                            return Err(err.into());
                        }
                        Err(_) => {
                            report.failed += 1;
                            continue;
                        }
                    }
                    let done = sqlx::query(sqlx::AssertSqlSafe(update_sql.clone()))
                        .bind(id)
                        .bind(&new_ct)
                        .bind(&old_ct)
                        .execute(pool)
                        .await?;
                    if done.rows_affected() == 1 {
                        report.rewritten += 1;
                    } else {
                        report.skipped += 1;
                    }
                }
            }
        }
    }
    Ok(report)
}
