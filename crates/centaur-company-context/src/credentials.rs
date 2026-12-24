use std::{str::FromStr, sync::Arc};

use anyhow::{Context, Result, bail};
use centaur_crypto::SecretCipher;
use chrono::{NaiveDateTime, Utc};
use sqlx::{
    PgPool, Row,
    postgres::{PgConnectOptions, PgPoolOptions},
    types::Json,
};

use tokio::sync::OnceCell;

use crate::{
    config::Config,
    slack::{AuthTest, SlackClient, SlackReply, conversation_types},
};

/// A Google product synchronized through the Google OAuth app's per-user
/// credentials. Each needs its own scope and has its own sync limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GoogleProduct {
    Drive,
    Calendar,
}

impl GoogleProduct {
    fn scope(self) -> &'static str {
        match self {
            Self::Drive => "https://www.googleapis.com/auth/drive.readonly",
            Self::Calendar => "https://www.googleapis.com/auth/calendar.readonly",
        }
    }

    /// The product's name in errors.
    pub fn name(self) -> &'static str {
        match self {
            Self::Drive => "Drive",
            Self::Calendar => "Calendar",
        }
    }

    /// The product's upstream label in telemetry.
    pub fn upstream(self) -> &'static str {
        match self {
            Self::Drive => "drive",
            Self::Calendar => "calendar",
        }
    }
}

/// The credential ID the Slack app's bot token syncs under. Broker credentials
/// get positive IDs, so it cannot collide with one.
pub const SLACK_BOT_CREDENTIAL_ID: i64 = 0;
/// Conversation types the bot token syncs. Direct messages with the bot are
/// left out: no principal is the bot, so none could see them.
const SLACK_BOT_CONVERSATION_TYPES: [&str; 2] = ["public_channel", "private_channel"];

#[derive(Clone)]
pub struct ConsoleCredentials {
    pool: PgPool,
    encryption: Arc<SecretCipher>,
    /// Whether Drive sync is scheduled; readiness requires a Drive credential
    /// only then.
    drive_enabled: bool,
    google_oauth_app_slug: String,
    granola_oauth_app_slug: String,
    slack_oauth_app_slug: String,
    slack_bot_token: String,
    /// Resolves the bot's Slack user ID, needed only to match a user limit.
    slack: SlackClient,
    slack_bot_user_id: Arc<OnceCell<String>>,
    /// Sync limits; an empty list allows every credential.
    google_drive_user_emails: Vec<String>,
    google_calendar_user_emails: Vec<String>,
    granola_user_emails: Vec<String>,
    slack_user_ids: Vec<String>,
    slack_conversation_types: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct SlackCredential {
    pub id: i64,
    pub access_token: String,
    /// Conversation types the credential's scopes can list and read.
    pub conversation_types: Vec<&'static str>,
    /// Whether the credential's scopes can download files.
    pub can_read_files: bool,
}

#[derive(Clone, Debug)]
pub struct GranolaCredential {
    pub id: i64,
    pub access_token: String,
    pub provider_email: String,
    pub provider_subject: String,
}

#[derive(Clone, Debug)]
pub struct GoogleCredential {
    pub id: i64,
    pub access_token: String,
    pub provider_email: String,
    pub provider_subject: String,
    pub revision: String,
}

/// The provider identities a Console principal is known by. Google and
/// Granola identities are the subjects of the live broker credentials granted
/// directly to the principal, the accounts it can already use through the
/// proxy; principal labels are not trusted. The principal and its roles are
/// also known by their Console IDs, which custom document grants name.
/// Slack channels it may read the history of, directly or through a role,
/// are readable without a Slack user identity.
#[derive(Clone, Debug, Default, sqlx::FromRow)]
pub struct PrincipalIdentity {
    pub principal_id: i64,
    pub principal_foreign_id: Option<String>,
    pub role_ids: Vec<i64>,
    pub role_foreign_ids: Vec<String>,
    pub slack_user_id: Option<String>,
    /// The workspace `slack_user_id` belongs to; Slack user IDs are scoped to
    /// a workspace.
    pub slack_team_id: Option<String>,
    /// The Slack channels whose history the principal may read through the
    /// proxy, by a permission granted to it or one of its roles.
    pub slack_history_channel_ids: Vec<String>,
    pub google_subjects: Vec<String>,
    pub granola_subjects: Vec<String>,
}

impl ConsoleCredentials {
    pub async fn connect(config: &Config) -> Result<Self> {
        let mut options = PgConnectOptions::from_str(&config.console_database_url)
            .context("parse IRON_CONTROL_DATABASE_URL")?;
        if let Some(database_name) = &config.console_database_name {
            options = options.database(database_name);
        }
        let pool = PgPoolOptions::new()
            .max_connections(5)
            .connect_with(options)
            .await
            .context("connect to Console database")?;
        let encryption = Arc::new(
            match (
                config.active_record_primary_key.as_deref(),
                config.active_record_key_derivation_salt.as_deref(),
            ) {
                (Some(pk), Some(salt)) => SecretCipher::legacy_only(pk, salt),
                _ => SecretCipher::from_env(
                    "IRON_CONTROL_AR_ENCRYPTION_PRIMARY_KEY",
                    "IRON_CONTROL_AR_ENCRYPTION_KEY_DERIVATION_SALT",
                )
                .context("configure Console database encryption")?,
            },
        );
        let credentials = Self {
            pool,
            encryption,
            drive_enabled: config.drive_enabled,
            google_oauth_app_slug: config.google_oauth_app_slug.clone(),
            granola_oauth_app_slug: config.granola_oauth_app_slug.clone(),
            slack_oauth_app_slug: config.slack_oauth_app_slug.clone(),
            slack_bot_token: config.slack_bot_token.clone(),
            slack: SlackClient::new(config)?,
            slack_bot_user_id: Arc::new(OnceCell::new()),
            google_drive_user_emails: config.google_drive_user_emails.clone(),
            google_calendar_user_emails: config.google_calendar_user_emails.clone(),
            granola_user_emails: config.granola_user_emails.clone(),
            slack_user_ids: config.slack_user_ids.clone(),
            slack_conversation_types: config.slack_conversation_types.clone(),
        };
        credentials
            .google_credential_ids(GoogleProduct::Drive)
            .await?;
        Ok(credentials)
    }

    fn google_user_emails(&self, product: GoogleProduct) -> &[String] {
        match product {
            GoogleProduct::Drive => &self.google_drive_user_emails,
            GoogleProduct::Calendar => &self.google_calendar_user_emails,
        }
    }

    pub async fn google_credential_ids(&self, product: GoogleProduct) -> Result<Vec<i64>> {
        let rows = sqlx::query(
            r#"
            SELECT credentials.id, credentials.scopes
            FROM broker_credentials credentials
            JOIN oauth_apps app ON app.id = credentials.oauth_app_id
            WHERE app.provider = 'google'
              AND app.slug = $1
              AND app.enabled = TRUE
              AND credentials.dead = FALSE
              AND (
                  cardinality($2::text[]) = 0
                  OR LOWER(credentials.provider_email) = ANY($2::text[])
              )
              AND credentials.access_token IS NOT NULL
              AND (
                  credentials.expires_at IS NULL
                  OR credentials.expires_at > NOW()
              )
            ORDER BY credentials.id
            "#,
        )
        .bind(&self.google_oauth_app_slug)
        .bind(self.google_user_emails(product))
        .fetch_all(&self.pool)
        .await
        .context("list Google broker credentials from Console")?;

        let mut ids = Vec::new();
        for row in rows {
            let Json(scopes): Json<Vec<String>> = row
                .try_get("scopes")
                .context("decode Google broker credential scopes")?;
            if scopes.iter().any(|scope| scope == product.scope()) {
                ids.push(
                    row.try_get("id")
                        .context("decode Google broker credential ID")?,
                );
            }
        }
        Ok(ids)
    }

    pub async fn retained_google_credential_ids(&self, product: GoogleProduct) -> Result<Vec<i64>> {
        sqlx::query_scalar(
            r#"
            SELECT credentials.id
            FROM broker_credentials credentials
            JOIN oauth_apps app ON app.id = credentials.oauth_app_id
            WHERE app.provider = 'google'
              AND app.slug = $1
              AND credentials.dead = FALSE
              AND (
                  cardinality($2::text[]) = 0
                  OR LOWER(credentials.provider_email) = ANY($2::text[])
              )
            ORDER BY credentials.id
            "#,
        )
        .bind(&self.google_oauth_app_slug)
        .bind(self.google_user_emails(product))
        .fetch_all(&self.pool)
        .await
        .context("list retained Google broker credentials from Console")
    }

    pub async fn google_credential(
        &self,
        credential_id: i64,
        product: GoogleProduct,
    ) -> Result<GoogleCredential> {
        let row = sqlx::query(
            r#"
            SELECT credentials.id,
                   credentials.access_token,
                   credentials.expires_at,
                   credentials.scopes,
                   credentials.provider_email,
                   credentials.provider_subject,
                   credentials.updated_at
            FROM broker_credentials credentials
            JOIN oauth_apps app ON app.id = credentials.oauth_app_id
            WHERE credentials.id = $1
              AND app.provider = 'google'
              AND app.slug = $2
              AND app.enabled = TRUE
              AND credentials.dead = FALSE
              AND (
                  cardinality($3::text[]) = 0
                  OR LOWER(credentials.provider_email) = ANY($3::text[])
              )
            "#,
        )
        .bind(credential_id)
        .bind(&self.google_oauth_app_slug)
        .bind(self.google_user_emails(product))
        .fetch_optional(&self.pool)
        .await
        .context("load Google broker credential from Console")?
        .with_context(|| format!("Google broker credential {credential_id} is not syncable"))?;

        let expires_at: Option<NaiveDateTime> = row.try_get("expires_at")?;
        if expires_at.is_some_and(|expires_at| expires_at <= Utc::now().naive_utc()) {
            bail!("Google broker credential {credential_id} is expired");
        }
        let Json(scopes): Json<Vec<String>> = row.try_get("scopes")?;
        if !scopes.iter().any(|scope| scope == product.scope()) {
            bail!(
                "Google broker credential {credential_id} lacks {} read access",
                product.name()
            );
        }
        Ok(GoogleCredential {
            id: credential_id,
            access_token: self
                .decrypt_required(row.try_get("access_token")?, "Google broker access token")
                .await?,
            provider_email: row
                .try_get::<Option<String>, _>("provider_email")?
                .unwrap_or_default(),
            provider_subject: row
                .try_get::<Option<String>, _>("provider_subject")?
                .unwrap_or_default(),
            revision: row
                .try_get::<NaiveDateTime, _>("updated_at")?
                .and_utc()
                .to_rfc3339(),
        })
    }

    pub async fn granola_credential_ids(&self) -> Result<Vec<i64>> {
        sqlx::query_scalar(
            r#"
            SELECT credentials.id
            FROM broker_credentials credentials
            JOIN oauth_apps app ON app.id = credentials.oauth_app_id
            WHERE app.provider = 'granola'
              AND app.slug = $1
              AND app.enabled = TRUE
              AND credentials.dead = FALSE
              AND (
                  cardinality($2::text[]) = 0
                  OR LOWER(credentials.provider_email) = ANY($2::text[])
              )
              AND credentials.access_token IS NOT NULL
              AND (
                  credentials.expires_at IS NULL
                  OR credentials.expires_at > NOW()
              )
            ORDER BY credentials.id
            "#,
        )
        .bind(&self.granola_oauth_app_slug)
        .bind(&self.granola_user_emails)
        .fetch_all(&self.pool)
        .await
        .context("list Granola broker credentials from Console")
    }

    pub async fn retained_granola_credential_ids(&self) -> Result<Vec<i64>> {
        sqlx::query_scalar(
            r#"
            SELECT credentials.id
            FROM broker_credentials credentials
            JOIN oauth_apps app ON app.id = credentials.oauth_app_id
            WHERE app.provider = 'granola'
              AND app.slug = $1
              AND credentials.dead = FALSE
              AND (
                  cardinality($2::text[]) = 0
                  OR LOWER(credentials.provider_email) = ANY($2::text[])
              )
            ORDER BY credentials.id
            "#,
        )
        .bind(&self.granola_oauth_app_slug)
        .bind(&self.granola_user_emails)
        .fetch_all(&self.pool)
        .await
        .context("list retained Granola broker credentials from Console")
    }

    pub async fn granola_credential(&self, credential_id: i64) -> Result<GranolaCredential> {
        let row = sqlx::query(
            r#"
            SELECT credentials.access_token,
                   credentials.expires_at,
                   credentials.provider_email,
                   credentials.provider_subject
            FROM broker_credentials credentials
            JOIN oauth_apps app ON app.id = credentials.oauth_app_id
            WHERE credentials.id = $1
              AND app.provider = 'granola'
              AND app.slug = $2
              AND app.enabled = TRUE
              AND credentials.dead = FALSE
              AND (
                  cardinality($3::text[]) = 0
                  OR LOWER(credentials.provider_email) = ANY($3::text[])
              )
            "#,
        )
        .bind(credential_id)
        .bind(&self.granola_oauth_app_slug)
        .bind(&self.granola_user_emails)
        .fetch_optional(&self.pool)
        .await
        .context("load Granola broker credential from Console")?
        .with_context(|| format!("Granola broker credential {credential_id} is not syncable"))?;

        let expires_at: Option<NaiveDateTime> = row.try_get("expires_at")?;
        if expires_at.is_some_and(|expires_at| expires_at <= Utc::now().naive_utc()) {
            bail!("Granola broker credential {credential_id} is expired");
        }
        Ok(GranolaCredential {
            id: credential_id,
            access_token: self
                .decrypt_required(row.try_get("access_token")?, "Granola broker access token")
                .await?,
            provider_email: row
                .try_get::<Option<String>, _>("provider_email")?
                .unwrap_or_default(),
            provider_subject: row
                .try_get::<Option<String>, _>("provider_subject")?
                .unwrap_or_default(),
        })
    }

    /// Lists the bot token, then the configured Slack OAuth app's credentials,
    /// narrowed to those whose scopes cover an ingested conversation type.
    pub async fn slack_credential_ids(&self) -> Result<Vec<i64>> {
        let rows = sqlx::query(
            r#"
            SELECT credentials.id, credentials.scopes
            FROM broker_credentials credentials
            JOIN oauth_apps app ON app.id = credentials.oauth_app_id
            WHERE app.provider = 'slack'
              AND app.slug = $1
              AND app.enabled = TRUE
              AND credentials.dead = FALSE
              AND (
                  cardinality($2::text[]) = 0
                  OR credentials.provider_subject = ANY($2::text[])
              )
              AND credentials.access_token IS NOT NULL
              AND (
                  credentials.expires_at IS NULL
                  OR credentials.expires_at > NOW()
              )
            ORDER BY credentials.id
            "#,
        )
        .bind(&self.slack_oauth_app_slug)
        .bind(&self.slack_user_ids)
        .fetch_all(&self.pool)
        .await
        .context("list Slack broker credentials from Console")?;

        let mut ids = Vec::new();
        if self.slack_bot_syncs().await? {
            ids.push(SLACK_BOT_CREDENTIAL_ID);
        }
        for row in rows {
            let Json(scopes): Json<Vec<String>> = row
                .try_get("scopes")
                .context("decode Slack broker credential scopes")?;
            if !conversation_types(&scopes, &self.slack_conversation_types).is_empty() {
                ids.push(
                    row.try_get("id")
                        .context("decode Slack broker credential ID")?,
                );
            }
        }
        Ok(ids)
    }

    pub async fn retained_slack_credential_ids(&self) -> Result<Vec<i64>> {
        let mut ids: Vec<i64> = sqlx::query_scalar(
            r#"
            SELECT credentials.id
            FROM broker_credentials credentials
            JOIN oauth_apps app ON app.id = credentials.oauth_app_id
            WHERE app.provider = 'slack'
              AND app.slug = $1
              AND credentials.dead = FALSE
              AND (
                  cardinality($2::text[]) = 0
                  OR credentials.provider_subject = ANY($2::text[])
              )
            ORDER BY credentials.id
            "#,
        )
        .bind(&self.slack_oauth_app_slug)
        .bind(&self.slack_user_ids)
        .fetch_all(&self.pool)
        .await
        .context("list retained Slack broker credentials from Console")?;
        if self.slack_bot_syncs().await? {
            ids.insert(0, SLACK_BOT_CREDENTIAL_ID);
        }
        Ok(ids)
    }

    /// The bot token syncs like a user credential while its conversation
    /// types are ingested and any Slack user limit includes the bot's user ID.
    async fn slack_bot_syncs(&self) -> Result<bool> {
        if self.slack_bot_conversation_types().is_empty() {
            return Ok(false);
        }
        if self.slack_user_ids.is_empty() {
            return Ok(true);
        }
        let user_id = self
            .slack_bot_user_id
            .get_or_try_init(|| async {
                let SlackReply::Ok(body) = self
                    .slack
                    .call("auth.test", &self.slack_bot_token, &[])
                    .await?
                else {
                    bail!("Slack rate limited auth.test for the bot token");
                };
                let identity: AuthTest = serde_json::from_value(body)
                    .context("decode Slack auth.test response for the bot token")?;
                Ok(identity.user_id)
            })
            .await?;
        Ok(self.slack_user_ids.contains(user_id))
    }

    fn slack_bot_conversation_types(&self) -> Vec<&'static str> {
        SLACK_BOT_CONVERSATION_TYPES
            .into_iter()
            .filter(|kind| {
                self.slack_conversation_types
                    .iter()
                    .any(|allowed| allowed == kind)
            })
            .collect()
    }

    pub async fn slack_credential(&self, credential_id: i64) -> Result<SlackCredential> {
        if credential_id == SLACK_BOT_CREDENTIAL_ID {
            if !self.slack_bot_syncs().await? {
                bail!("Slack bot token is not syncable");
            }
            // The bot's scopes are not recorded; a call it lacks a scope for
            // is rejected like any other credential's.
            return Ok(SlackCredential {
                id: credential_id,
                access_token: self.slack_bot_token.clone(),
                conversation_types: self.slack_bot_conversation_types(),
                can_read_files: true,
            });
        }
        let row = sqlx::query(
            r#"
            SELECT credentials.access_token,
                   credentials.expires_at,
                   credentials.scopes
            FROM broker_credentials credentials
            JOIN oauth_apps app ON app.id = credentials.oauth_app_id
            WHERE credentials.id = $1
              AND app.provider = 'slack'
              AND app.slug = $2
              AND app.enabled = TRUE
              AND credentials.dead = FALSE
              AND (
                  cardinality($3::text[]) = 0
                  OR credentials.provider_subject = ANY($3::text[])
              )
            "#,
        )
        .bind(credential_id)
        .bind(&self.slack_oauth_app_slug)
        .bind(&self.slack_user_ids)
        .fetch_optional(&self.pool)
        .await
        .context("load Slack broker credential from Console")?
        .with_context(|| format!("Slack broker credential {credential_id} is not syncable"))?;

        let expires_at: Option<NaiveDateTime> = row.try_get("expires_at")?;
        if expires_at.is_some_and(|expires_at| expires_at <= Utc::now().naive_utc()) {
            bail!("Slack broker credential {credential_id} is expired");
        }
        let Json(scopes): Json<Vec<String>> = row.try_get("scopes")?;
        Ok(SlackCredential {
            id: credential_id,
            access_token: self
                .decrypt_required(row.try_get("access_token")?, "Slack broker access token")
                .await?,
            conversation_types: conversation_types(&scopes, &self.slack_conversation_types),
            can_read_files: scopes.iter().any(|scope| scope == "files:read"),
        })
    }

    pub async fn principal_identity(&self, principal_id: i64) -> Result<Option<PrincipalIdentity>> {
        sqlx::query_as(
            r#"
            WITH granted AS (
                SELECT app.provider, app.slug, credentials.provider_subject
                FROM grants
                JOIN static_secrets secrets ON secrets.id = grants.static_secret_id
                JOIN broker_credentials credentials
                  ON credentials.id = secrets.broker_credential_id
                JOIN oauth_apps app ON app.id = credentials.oauth_app_id
                WHERE grants.principal_id = $1
                  AND app.enabled = TRUE
                  AND credentials.dead = FALSE
                  AND credentials.provider_subject <> ''
            )
            SELECT p.id AS principal_id,
                   NULLIF(p.foreign_id, '') AS principal_foreign_id,
                   ARRAY(
                       SELECT r.id FROM principal_roles pr
                       JOIN roles r ON r.id = pr.role_id
                       WHERE pr.principal_id = p.id
                       ORDER BY r.id
                   ) AS role_ids,
                   ARRAY(
                       SELECT r.foreign_id FROM principal_roles pr
                       JOIN roles r ON r.id = pr.role_id
                       WHERE pr.principal_id = p.id AND r.foreign_id <> ''
                       ORDER BY r.foreign_id
                   ) AS role_foreign_ids,
                   CASE WHEN EXISTS (
                       SELECT 1 FROM oauth_apps app
                       WHERE app.provider = 'slack' AND app.slug = $4 AND app.enabled = TRUE
                   ) THEN COALESCE(
                       NULLIF(BTRIM(p.slack_user_id), ''),
                       (
                           SELECT NULLIF(BTRIM(ui.subject), '')
                           FROM user_identities ui
                           WHERE ui.user_id = p.console_user_id AND ui.provider = 'slack'
                           ORDER BY ui.email_verified DESC, ui.id ASC
                           LIMIT 1
                       )
                   ) END AS slack_user_id,
                   COALESCE(
                       NULLIF(BTRIM(p.slack_team_id), ''),
                       (
                           SELECT NULLIF(BTRIM(ui.team_id), '')
                           FROM user_identities ui
                           WHERE ui.user_id = p.console_user_id AND ui.provider = 'slack'
                           ORDER BY ui.email_verified DESC, ui.id ASC
                           LIMIT 1
                       )
                   ) AS slack_team_id,
                   CASE WHEN EXISTS (
                       SELECT 1 FROM oauth_apps app
                       WHERE app.provider = 'slack' AND app.slug = $4 AND app.enabled = TRUE
                   ) THEN ARRAY(
                       SELECT permissions.channel_id
                       FROM slack_channel_permissions permissions
                       WHERE permissions.principal_id = p.id
                          OR permissions.role_id IN (
                              SELECT role_id FROM principal_roles WHERE principal_id = p.id
                          )
                       GROUP BY permissions.channel_id
                       HAVING bool_or(permissions.history_enabled)
                       ORDER BY permissions.channel_id
                   ) ELSE ARRAY[]::text[] END AS slack_history_channel_ids,
                   ARRAY(
                       SELECT DISTINCT provider_subject FROM granted
                       WHERE provider = 'google' AND slug = $2
                       ORDER BY provider_subject
                   ) AS google_subjects,
                   ARRAY(
                       SELECT DISTINCT provider_subject FROM granted
                       WHERE provider = 'granola' AND slug = $3
                       ORDER BY provider_subject
                   ) AS granola_subjects
            FROM principals p
            WHERE p.id = $1
            "#,
        )
        .bind(principal_id)
        .bind(&self.google_oauth_app_slug)
        .bind(&self.granola_oauth_app_slug)
        .bind(&self.slack_oauth_app_slug)
        .fetch_optional(&self.pool)
        .await
        .context("load principal from Console")
    }

    pub async fn ready(&self) -> bool {
        if !self.drive_enabled {
            return sqlx::query_scalar::<_, i32>("SELECT 1")
                .fetch_one(&self.pool)
                .await
                .is_ok();
        }
        let Ok(ids) = self.google_credential_ids(GoogleProduct::Drive).await else {
            return false;
        };
        let Some(id) = ids.first() else {
            return false;
        };
        self.google_credential(*id, GoogleProduct::Drive)
            .await
            .is_ok()
    }

    pub async fn close(&self) {
        self.pool.close().await;
    }

    async fn decrypt_required(
        &self,
        encrypted: Option<String>,
        description: &str,
    ) -> Result<String> {
        let encrypted = encrypted.with_context(|| format!("{description} is absent"))?;
        let value = self
            .encryption
            .decrypt(&encrypted)
            .await
            .with_context(|| format!("decrypt {description}"))?;
        if value.trim().is_empty() {
            bail!("{description} is empty");
        }
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use std::env;

    use axum::{Json as AxumJson, Router, routing::post};
    use clap::Parser;
    use serde_json::{Value, json};
    use sqlx::Executor;

    use super::*;
    use crate::test_support::TestDatabase;

    fn test_credentials(pool: &PgPool, slack_api_base_url: &str) -> ConsoleCredentials {
        let config = Config::try_parse_from([
            "centaur-company-context",
            "--database-url",
            "postgresql://context",
            "--console-database-url",
            "postgresql://console",
            "--active-record-primary-key",
            "primary",
            "--active-record-key-derivation-salt",
            "salt",
            "--openai-api-key",
            "test-key",
            "--slack-bot-token",
            "xoxb-test",
            "--jwt-signing-secret",
            "jwt-secret",
            "--slack-api-base-url",
            slack_api_base_url,
        ])
        .unwrap();
        ConsoleCredentials {
            pool: pool.clone(),
            encryption: Arc::new(SecretCipher::legacy_only("primary", "salt")),
            drive_enabled: true,
            google_oauth_app_slug: "google".to_owned(),
            granola_oauth_app_slug: "granola".to_owned(),
            slack_oauth_app_slug: "slack".to_owned(),
            slack_bot_token: config.slack_bot_token.clone(),
            slack: SlackClient::new(&config).unwrap(),
            slack_bot_user_id: Arc::new(OnceCell::new()),
            google_drive_user_emails: Vec::new(),
            google_calendar_user_emails: Vec::new(),
            granola_user_emails: Vec::new(),
            slack_user_ids: Vec::new(),
            slack_conversation_types: Vec::new(),
        }
    }

    #[tokio::test]
    async fn principals_are_known_by_their_granted_credentials() {
        let Ok(database_url) = env::var("COMPANY_CONTEXT_TEST_DATABASE_URL") else {
            eprintln!("skipping: set COMPANY_CONTEXT_TEST_DATABASE_URL to a ParadeDB Postgres URL");
            return;
        };
        let database = TestDatabase::create(&database_url, "principal_identity").await;
        let pool = &database.pool;
        // The Console tables the identity lookup reads. Ada (1) holds direct
        // grants for a Google credential and two live Granola credentials,
        // plus a dead one and one from another app. Bob (2) has Granola only
        // through a role grant, and a Google subject only as a label. Bob has
        // roles 1 and 2, of which only 1 has a foreign ID.
        pool.execute(
            r#"
            CREATE TABLE principals (
                id bigint PRIMARY KEY, labels jsonb NOT NULL DEFAULT '{}', slack_user_id text,
                slack_team_id text, foreign_id text, console_user_id bigint
            );
            CREATE TABLE user_identities (
                id bigint PRIMARY KEY, user_id bigint NOT NULL, provider text NOT NULL,
                subject text NOT NULL, team_id text, email_verified boolean NOT NULL DEFAULT false
            );
            CREATE TABLE roles (id bigint PRIMARY KEY, foreign_id text);
            CREATE TABLE principal_roles (principal_id bigint, role_id bigint);
            CREATE TABLE oauth_apps (
                id bigint PRIMARY KEY, provider text NOT NULL, slug text NOT NULL,
                enabled boolean NOT NULL DEFAULT true
            );
            CREATE TABLE broker_credentials (
                id bigint PRIMARY KEY, oauth_app_id bigint, provider_subject text,
                provider_email text, dead boolean NOT NULL DEFAULT false
            );
            CREATE TABLE static_secrets (id bigint PRIMARY KEY, broker_credential_id bigint);
            CREATE TABLE grants (principal_id bigint, role_id bigint, static_secret_id bigint);
            CREATE TABLE slack_channel_permissions (
                principal_id bigint, role_id bigint, channel_id text NOT NULL,
                history_enabled boolean NOT NULL DEFAULT false
            );

            INSERT INTO principals (id, labels, slack_user_id, slack_team_id, foreign_id) VALUES
                (1, '{}', 'U-ADA', 'T1', 'ada'),
                (2, '{"google_subject": "G-BOB"}', NULL, NULL, NULL);
            INSERT INTO roles VALUES (1, 'eng'), (2, NULL);
            INSERT INTO principal_roles VALUES (2, 1), (2, 2);
            INSERT INTO oauth_apps VALUES
                (1, 'granola', 'granola'), (2, 'granola', 'other'), (3, 'google', 'google'),
                (4, 'slack', 'slack');
            INSERT INTO broker_credentials VALUES
                (1, 1, 'GR-ADA', 'ada@example.com', false),
                (2, 1, 'GR-ADA-2', 'ada@example.com', false),
                (3, 1, 'GR-DEAD', 'ada@example.com', true),
                (4, 2, 'GR-OTHER-APP', 'ada@example.com', false),
                (5, 3, 'G-ADA', 'ada@example.com', false),
                (6, 1, 'GR-BOB', 'bob@example.com', false);
            INSERT INTO static_secrets SELECT id, id FROM broker_credentials;
            INSERT INTO grants VALUES
                (1, NULL, 1), (1, NULL, 2), (1, NULL, 3), (1, NULL, 4), (1, NULL, 5),
                (NULL, 1, 6);
            INSERT INTO slack_channel_permissions VALUES
                (2, NULL, 'C-DIRECT', true), (2, NULL, 'C-UPLOAD-ONLY', false),
                (NULL, 1, 'C-ROLE', true), (NULL, 2, 'C-DIRECT', true),
                (1, NULL, 'C-UPLOAD-ONLY', false);
            "#,
        )
        .await
        .unwrap();
        let credentials = test_credentials(pool, "http://127.0.0.1:9");

        let ada = credentials.principal_identity(1).await.unwrap().unwrap();
        assert_eq!(ada.slack_user_id.as_deref(), Some("U-ADA"));
        assert_eq!(ada.slack_team_id.as_deref(), Some("T1"));
        assert_eq!(ada.google_subjects, ["G-ADA"]);
        assert_eq!(ada.granola_subjects, ["GR-ADA", "GR-ADA-2"]);
        assert_eq!(ada.principal_foreign_id.as_deref(), Some("ada"));
        assert!(ada.role_ids.is_empty());
        let bob = credentials.principal_identity(2).await.unwrap().unwrap();
        assert_eq!(bob.principal_id, 2);
        assert!(bob.principal_foreign_id.is_none());
        assert_eq!(bob.role_ids, [1, 2]);
        assert_eq!(bob.role_foreign_ids, ["eng"]);
        assert_eq!(bob.slack_history_channel_ids, ["C-DIRECT", "C-ROLE"]);
        assert!(ada.slack_history_channel_ids.is_empty());
        assert!(bob.google_subjects.is_empty());
        assert!(bob.granola_subjects.is_empty());
        assert!(credentials.principal_identity(3).await.unwrap().is_none());

        // Disabling an app hides the identities that reach its documents.
        pool.execute("UPDATE oauth_apps SET enabled = false WHERE provider IN ('google', 'slack')")
            .await
            .unwrap();
        let ada = credentials.principal_identity(1).await.unwrap().unwrap();
        assert!(ada.slack_user_id.is_none());
        assert!(ada.google_subjects.is_empty());
        let bob = credentials.principal_identity(2).await.unwrap().unwrap();
        assert!(bob.slack_history_channel_ids.is_empty());
        assert_eq!(ada.granola_subjects, ["GR-ADA", "GR-ADA-2"]);

        database.drop().await;
    }

    #[tokio::test]
    async fn the_bot_token_syncs_alongside_user_credentials() {
        let Ok(database_url) = env::var("COMPANY_CONTEXT_TEST_DATABASE_URL") else {
            eprintln!("skipping: set COMPANY_CONTEXT_TEST_DATABASE_URL to a ParadeDB Postgres URL");
            return;
        };
        let database = TestDatabase::create(&database_url, "slack_bot_credential").await;
        let pool = &database.pool;
        pool.execute(
            r#"
            CREATE TABLE oauth_apps (
                id bigint PRIMARY KEY, provider text NOT NULL, slug text NOT NULL,
                enabled boolean NOT NULL DEFAULT true
            );
            CREATE TABLE broker_credentials (
                id bigint PRIMARY KEY, oauth_app_id bigint, provider_subject text,
                access_token text, expires_at timestamp, scopes jsonb NOT NULL,
                dead boolean NOT NULL DEFAULT false
            );
            INSERT INTO oauth_apps VALUES (1, 'slack', 'slack');
            INSERT INTO broker_credentials VALUES
                (7, 1, 'U-ADA', 'encrypted', NULL, '["channels:read", "channels:history"]');
            "#,
        )
        .await
        .unwrap();
        // Slack identifies the bot token as the bot's user.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = Router::new().route(
            "/auth.test",
            post(|| async {
                AxumJson::<Value>(json!({ "ok": true, "team_id": "T1", "user_id": "U-BOT" }))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        let mut credentials = test_credentials(pool, &format!("http://{address}"));
        credentials.slack_conversation_types = vec!["im".to_owned(), "public_channel".to_owned()];

        assert_eq!(credentials.slack_credential_ids().await.unwrap(), [0, 7]);
        assert_eq!(
            credentials.retained_slack_credential_ids().await.unwrap(),
            [0, 7]
        );
        let bot = credentials
            .slack_credential(SLACK_BOT_CREDENTIAL_ID)
            .await
            .unwrap();
        assert_eq!(bot.access_token, "xoxb-test");
        assert_eq!(bot.conversation_types, ["public_channel"]);

        // A Slack user limit includes the bot only by its user ID.
        credentials.slack_user_ids = vec!["U-ADA".to_owned()];
        assert_eq!(credentials.slack_credential_ids().await.unwrap(), [7]);
        assert_eq!(
            credentials.retained_slack_credential_ids().await.unwrap(),
            [7]
        );
        assert!(
            credentials
                .slack_credential(SLACK_BOT_CREDENTIAL_ID)
                .await
                .is_err()
        );
        credentials.slack_user_ids = vec!["U-BOT".to_owned()];
        assert_eq!(credentials.slack_credential_ids().await.unwrap(), [0]);
        assert_eq!(
            credentials.retained_slack_credential_ids().await.unwrap(),
            [0]
        );

        server.abort();
        database.drop().await;
    }

    #[tokio::test]
    async fn readiness_requires_a_drive_credential_only_while_drive_syncs() {
        let Ok(database_url) = env::var("COMPANY_CONTEXT_TEST_DATABASE_URL") else {
            eprintln!("skipping: set COMPANY_CONTEXT_TEST_DATABASE_URL to a ParadeDB Postgres URL");
            return;
        };
        let database = TestDatabase::create(&database_url, "readiness").await;
        let pool = &database.pool;
        pool.execute(
            r#"
            CREATE TABLE oauth_apps (
                id bigint PRIMARY KEY, provider text NOT NULL, slug text NOT NULL,
                enabled boolean NOT NULL DEFAULT true
            );
            CREATE TABLE broker_credentials (
                id bigint PRIMARY KEY, oauth_app_id bigint, provider_subject text,
                provider_email text, access_token text, expires_at timestamp,
                scopes jsonb NOT NULL, dead boolean NOT NULL DEFAULT false,
                updated_at timestamp NOT NULL DEFAULT now()
            );
            INSERT INTO oauth_apps VALUES (1, 'google', 'google');
            "#,
        )
        .await
        .unwrap();
        let mut credentials = test_credentials(pool, "http://127.0.0.1:9");

        // Without a Google credential, only a deployment that does not sync
        // Drive is ready.
        assert!(!credentials.ready().await);
        credentials.drive_enabled = false;
        assert!(credentials.ready().await);

        // A live Drive credential makes a deployment that syncs Drive ready.
        let access_token = credentials.encryption.encrypt("token").await.unwrap();
        sqlx::query(
            r#"
            INSERT INTO broker_credentials (id, oauth_app_id, access_token, scopes)
            VALUES (1, 1, $1, $2)
            "#,
        )
        .bind(access_token)
        .bind(Json([GoogleProduct::Drive.scope()]))
        .execute(pool)
        .await
        .unwrap();
        credentials.drive_enabled = true;
        assert!(credentials.ready().await);

        // Without Drive, readiness still requires the Console database.
        credentials.drive_enabled = false;
        credentials.close().await;
        assert!(!credentials.ready().await);

        database.drop().await;
    }
}
