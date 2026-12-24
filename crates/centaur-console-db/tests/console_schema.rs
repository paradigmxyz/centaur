//! Tests against a Postgres database holding Console's schema.
//!
//! Set `CONSOLE_DB_TEST_DATABASE_URL` to a database migrated with
//! `cargo run -p centaur-console-db --example migrate -- <url>`. Each test inserts uniquely named rows, so tests can
//! share one database and run in parallel.

use centaur_console_db::{
    ApiClient, ApiClientPrincipal, REDACTED, SecretValues, Subject, api_client_principals,
    build_config, find_api_client, find_principal, find_principal_by_foreign_id, models::Config,
};
use centaur_crypto::SecretCipher;
use serde_json::{Value, json};
use sqlx::PgPool;

mod common;

use common::database;

const PRIMARY_KEY: &str = "dev_ar_encryption_primary_key_0000000000000000";
const SALT: &str = "dev_ar_encryption_key_derivation_salt_000000000";
/// "known secret" encrypted by Active Record with the keys above.
const ENCRYPTED: &str =
    r#"{"p":"xOiyro9XYBkfABUF","h":{"iv":"pCjJC5SxH78ZN0Nm","at":"s9DIUyHAkF8ZAthKO6ROtw=="}}"#;
const PLAINTEXT: &str = "known secret";

struct Fixture {
    pool: PgPool,
    admin: i64,
    unique: String,
}

impl Fixture {
    async fn new() -> Option<Self> {
        let pool = database().await?;
        let unique = format!("{:032x}", rand::random::<u128>());
        let admin = sqlx::query_scalar(
            "INSERT INTO users (email, admin, status, created_at, updated_at) \
             VALUES ($1, true, 'active', now(), now()) RETURNING id",
        )
        .bind(format!("admin-{unique}@example.com"))
        .fetch_one(&pool)
        .await
        .unwrap();
        Some(Self {
            pool,
            admin,
            unique,
        })
    }

    fn name(&self, label: &str) -> String {
        format!("{label}-{}", self.unique)
    }

    async fn principal(&self, label: &str) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO principals (foreign_id, name, kind, labels, slack_user_id, created_by_id, created_at, updated_at) \
             VALUES ($1, 'Example', 'external_slack_user', '{\"team\": \"core\"}', 'U12345678', $2, now(), now()) RETURNING id",
        )
        .bind(self.name(label))
        .bind(self.admin)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn grant(&self, principal: i64, column: &str, secret: i64) {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO grants (principal_id, {column}, priority, created_by_id, created_at, updated_at) \
             VALUES ($1, $2, 100, $3, now(), now())"
        )))
        .bind(principal)
        .bind(secret)
        .bind(self.admin)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    async fn rule(&self, column: &str, secret: i64, host: &str) {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO request_rules ({column}, host, position, created_at, updated_at) \
             VALUES ($1, $2, 0, now(), now())"
        )))
        .bind(secret)
        .bind(host)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    async fn static_secret(&self, label: &str, inject: Value, replace: Option<Value>) -> i64 {
        let (inject, replace) = match replace {
            Some(replace) => (None, Some(replace)),
            None => (Some(inject), None),
        };
        sqlx::query_scalar(
            "INSERT INTO static_secrets (foreign_id, inject_config, replace_config, created_by_id, created_at, updated_at) \
             VALUES ($1, $2, $3, $4, now(), now()) RETURNING id",
        )
        .bind(self.name(label))
        .bind(inject)
        .bind(replace)
        .bind(self.admin)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn broker_credential(&self, label: &str) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO broker_credentials (foreign_id, token_endpoint, access_token, created_by_id, created_at, updated_at) \
             VALUES ($1, 'https://idp.example/token', $2, $3, now(), now()) RETURNING id",
        )
        .bind(self.name(label))
        .bind(ENCRYPTED)
        .bind(self.admin)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn source(
        &self,
        column: &str,
        owner: i64,
        source_type: &str,
        secret: Option<&str>,
        broker: Option<i64>,
    ) {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO secret_sources ({column}, source_type, config, secret, broker_credential_id, created_at, updated_at) \
             VALUES ($1, $2, '{{}}', $3, $4, now(), now())"
        )))
        .bind(owner)
        .bind(source_type)
        .bind(secret)
        .bind(broker)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    /// Grants `principal` a stored inject secret, a brokered secret, a replace
    /// secret, and a GCP keyfile transform, all with encrypted values.
    async fn grant_secret_values(&self, principal: i64) {
        let inject = self
            .static_secret("inject", json!({ "header": "X-Api-Key" }), None)
            .await;
        self.source(
            "static_secret_id",
            inject,
            "control_plane",
            Some(ENCRYPTED),
            None,
        )
        .await;
        self.rule("static_secret_id", inject, "inject.example")
            .await;
        self.grant(principal, "static_secret_id", inject).await;

        let broker = self.broker_credential("broker").await;
        let brokered = self
            .static_secret("brokered", json!({ "header": "Authorization" }), None)
            .await;
        self.source(
            "static_secret_id",
            brokered,
            "token_broker",
            None,
            Some(broker),
        )
        .await;
        self.rule("static_secret_id", brokered, "brokered.example")
            .await;
        self.grant(principal, "static_secret_id", brokered).await;

        let replace = self
            .static_secret(
                "replace",
                Value::Null,
                Some(json!({ "proxy_value": "PLACEHOLDER", "match_headers": ["X-Token"] })),
            )
            .await;
        self.source(
            "static_secret_id",
            replace,
            "control_plane",
            Some(ENCRYPTED),
            None,
        )
        .await;
        self.rule("static_secret_id", replace, "replace.example")
            .await;
        self.grant(principal, "static_secret_id", replace).await;

        let gcp: i64 = sqlx::query_scalar(
            "INSERT INTO gcp_auth_secrets (foreign_id, scopes, created_by_id, created_at, updated_at) \
             VALUES ($1, '[]', $2, now(), now()) RETURNING id",
        )
        .bind(self.name("gcp"))
        .bind(self.admin)
        .fetch_one(&self.pool)
        .await
        .unwrap();
        self.source(
            "gcp_auth_secret_id",
            gcp,
            "control_plane",
            Some(ENCRYPTED),
            None,
        )
        .await;
        self.rule("gcp_auth_secret_id", gcp, "gcp.example").await;
        self.grant(principal, "gcp_auth_secret_id", gcp).await;
    }
}

fn to_json(config: &Config) -> Value {
    json!({
        "secrets": config.secrets,
        "transforms": config.transforms,
        "postgres": config.postgres,
    })
}

/// Console's redaction: every inline control_plane value becomes `[redacted]`.
fn redact(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut redacted: serde_json::Map<String, Value> = map
                .iter()
                .map(|(key, value)| (key.clone(), redact(value)))
                .collect();
            if map.get("type") == Some(&json!("control_plane")) && map.contains_key("value") {
                redacted.insert("value".to_owned(), json!(REDACTED));
            }
            Value::Object(redacted)
        }
        Value::Array(items) => Value::Array(items.iter().map(redact).collect()),
        other => other.clone(),
    }
}

#[tokio::test]
async fn redacted_config_is_the_live_config_without_secret_values() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let principal = fixture.principal("principal").await;
    fixture.grant_secret_values(principal).await;
    let empty = json!([]);
    let labels = json!({});
    let subject = Subject {
        principal_id: principal,
        principal: None,
        console_user_id: None,
        console_user_email: None,
        slack_history_channel_ids: &empty,
        proxy_labels: &labels,
    };
    let encryption = SecretCipher::legacy_only(PRIMARY_KEY, SALT);

    let live = build_config(
        &fixture.pool,
        SecretValues::Live(&encryption),
        &subject,
        None,
        None,
    )
    .await
    .unwrap();
    let redacted = build_config(&fixture.pool, SecretValues::Redacted, &subject, None, None)
        .await
        .unwrap();

    let live = to_json(&live);
    assert_eq!(live["secrets"].as_array().unwrap().len(), 3);
    assert!(live.to_string().contains(PLAINTEXT));
    let redacted = to_json(&redacted);
    assert!(!redacted.to_string().contains(PLAINTEXT));
    assert_eq!(redacted, redact(&live));
}

#[tokio::test]
async fn effective_config_is_redacted_and_absent_for_missing_principals() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let principal = fixture.principal("principal").await;
    fixture.grant_secret_values(principal).await;

    let config = centaur_console_db::effective_config(&fixture.pool, principal)
        .await
        .unwrap()
        .expect("principal exists");
    let config = to_json(&config);
    assert!(!config.to_string().contains(PLAINTEXT));
    assert_eq!(
        config["secrets"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|secret| secret["replace"]["proxy_value"].as_str())
            .collect::<Vec<_>>(),
        vec!["PLACEHOLDER"]
    );

    assert!(
        centaur_console_db::effective_config(&fixture.pool, i64::MAX)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn reads_principals_users_and_direct_slack_permissions() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let principal = fixture.principal("principal").await;
    sqlx::query(
        "INSERT INTO slack_channel_permissions (principal_id, channel_id, upload_enabled, download_enabled, history_enabled, created_at, updated_at) \
         VALUES ($1, 'D12345678', true, false, true, now(), now())",
    )
    .bind(principal)
    .execute(&fixture.pool)
    .await
    .unwrap();

    let by_id = find_principal(&fixture.pool, principal)
        .await
        .unwrap()
        .expect("principal exists");
    assert_eq!(
        by_id.foreign_id.as_deref(),
        Some(fixture.name("principal").as_str())
    );
    assert_eq!(by_id.name.as_deref(), Some("Example"));
    assert_eq!(by_id.kind, "external_slack_user");
    assert_eq!(by_id.labels, json!({ "team": "core" }));
    assert_eq!(by_id.slack_user_id.as_deref(), Some("U12345678"));
    assert_eq!(by_id.sandbox_repo_cache, "all");
    assert!(by_id.sandbox_observability_enabled);
    assert_eq!(
        find_principal_by_foreign_id(&fixture.pool, &fixture.name("principal"))
            .await
            .unwrap(),
        Some(by_id)
    );
    assert_eq!(
        find_principal_by_foreign_id(&fixture.pool, &fixture.name("missing"))
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn reads_api_clients_and_their_principals() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let default = fixture.principal("default").await;
    let other = fixture.principal("other").await;
    let client: i64 = sqlx::query_scalar(
        "INSERT INTO api_clients (name, secret_digest, scopes, disabled_at, created_by_id, created_at, updated_at) \
         VALUES ($1, $2, '[\"sessions:read\", \"sessions:write\"]', now(), $3, now(), now()) RETURNING id",
    )
    .bind(fixture.name("client"))
    .bind(fixture.name("digest"))
    .bind(fixture.admin)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    for (principal, is_default) in [(default, true), (other, false)] {
        sqlx::query(
            "INSERT INTO api_client_principals (api_client_id, principal_id, \"default\", created_at, updated_at) \
             VALUES ($1, $2, $3, now(), now())",
        )
        .bind(client)
        .bind(principal)
        .bind(is_default)
        .execute(&fixture.pool)
        .await
        .unwrap();
    }

    assert_eq!(
        find_api_client(&fixture.pool, client).await.unwrap(),
        Some(ApiClient {
            id: client,
            name: fixture.name("client"),
            secret_digest: fixture.name("digest"),
            scopes: vec!["sessions:read".to_owned(), "sessions:write".to_owned()],
            disabled: true,
        })
    );
    assert_eq!(
        find_api_client(&fixture.pool, i64::MAX).await.unwrap(),
        None
    );
    assert_eq!(
        api_client_principals(&fixture.pool, client).await.unwrap(),
        vec![
            ApiClientPrincipal {
                principal_id: default,
                foreign_id: Some(fixture.name("default")),
                default: true,
            },
            ApiClientPrincipal {
                principal_id: other,
                foreign_id: Some(fixture.name("other")),
                default: false,
            },
        ]
    );
}

#[tokio::test]
async fn dead_or_expired_broker_credentials_are_withheld() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let principal = fixture.principal("subject").await;
    let broker = fixture.broker_credential("broker").await;
    let secret = fixture
        .static_secret("brokered", json!({ "header": "Authorization" }), None)
        .await;
    fixture
        .source(
            "static_secret_id",
            secret,
            "token_broker",
            None,
            Some(broker),
        )
        .await;
    fixture
        .rule("static_secret_id", secret, "brokered.example")
        .await;
    fixture.grant(principal, "static_secret_id", secret).await;

    let encryption = SecretCipher::legacy_only(PRIMARY_KEY, SALT);
    let empty_ids = json!([]);
    let empty_labels = json!({});
    let subject = Subject {
        principal_id: principal,
        principal: None,
        console_user_id: None,
        console_user_email: None,
        slack_history_channel_ids: &empty_ids,
        proxy_labels: &empty_labels,
    };

    let live = build_config(
        &fixture.pool,
        SecretValues::Live(&encryption),
        &subject,
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(live.secrets.len(), 1);

    // Dead credential is withheld.
    sqlx::query("UPDATE broker_credentials SET dead = TRUE WHERE id = $1")
        .bind(broker)
        .execute(&fixture.pool)
        .await
        .unwrap();
    let dead = build_config(
        &fixture.pool,
        SecretValues::Live(&encryption),
        &subject,
        None,
        None,
    )
    .await
    .unwrap();
    assert!(dead.secrets.is_empty());

    // Revived but expired credential is withheld.
    sqlx::query(
        "UPDATE broker_credentials \
         SET dead = FALSE, expires_at = (CURRENT_TIMESTAMP AT TIME ZONE 'UTC') - interval '1 minute' \
         WHERE id = $1",
    )
    .bind(broker)
    .execute(&fixture.pool)
    .await
    .unwrap();
    let expired = build_config(
        &fixture.pool,
        SecretValues::Live(&encryption),
        &subject,
        None,
        None,
    )
    .await
    .unwrap();
    assert!(expired.secrets.is_empty());

    // Live credential with future expiry is delivered and reports earliest expiry.
    sqlx::query(
        "UPDATE broker_credentials \
         SET expires_at = (CURRENT_TIMESTAMP AT TIME ZONE 'UTC') + interval '1 hour' \
         WHERE id = $1",
    )
    .bind(broker)
    .execute(&fixture.pool)
    .await
    .unwrap();
    let future = build_config(
        &fixture.pool,
        SecretValues::Live(&encryption),
        &subject,
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(future.secrets.len(), 1);
    assert!(future.earliest_broker_expiry.is_some());
}

#[derive(Debug)]
struct XorTestKek([u8; 32]);

impl centaur_crypto::KekProvider for XorTestKek {
    fn wrap<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        plaintext_dek: &'life1 [u8],
        _aad: &'life2 [u8],
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<Vec<u8>, centaur_crypto::CryptoError>>
                + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        let out: Vec<u8> = plaintext_dek
            .iter()
            .enumerate()
            .map(|(i, b)| b ^ self.0[i % self.0.len()])
            .collect();
        Box::pin(async move { Ok(out) })
    }

    fn unwrap<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        wrapped_dek: &'life1 [u8],
        _aad: &'life2 [u8],
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        centaur_crypto::Zeroizing<[u8; 32]>,
                        centaur_crypto::CryptoError,
                    >,
                > + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        let mut out = centaur_crypto::Zeroizing::new([0u8; 32]);
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = wrapped_dek[i] ^ self.0[i % self.0.len()];
        }
        Box::pin(async move { Ok(out) })
    }
}

#[tokio::test]
async fn reencrypt_legacy_fields_rewrites_all_tables_and_respects_advisory_lock() {
    use centaur_console_db::areas::encryption::{
        count_encrypted_fields, is_reencryption_locked, reencrypt_legacy_fields,
        try_acquire_reencryption_lock,
    };
    use std::sync::Arc;

    // Run against a throwaway database so table-wide re-encryption never
    // mutates or races with parallel tests sharing CONSOLE_DB_TEST_DATABASE_URL.
    let Some(admin_pool) = database().await else {
        return;
    };
    let base_url = std::env::var("CONSOLE_DB_TEST_DATABASE_URL").unwrap();
    let unique = format!("{:032x}", rand::random::<u128>());
    let temp_db = format!("centaur_reenc_{}", &unique[..12]);
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {temp_db}")))
        .execute(&admin_pool)
        .await
        .unwrap();

    let mut parsed = url::Url::parse(&base_url).unwrap();
    parsed.set_path(&format!("/{temp_db}"));
    let pool = PgPool::connect(parsed.as_str()).await.unwrap();
    centaur_console_db::migrate(&pool).await.unwrap();

    let admin: i64 = sqlx::query_scalar(
        "INSERT INTO users (email, admin, status, created_at, updated_at) \
         VALUES ('admin@example.com', true, 'active', now(), now()) RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let fixture = Fixture {
        pool: pool.clone(),
        admin,
        unique,
    };

    let legacy = SecretCipher::legacy_only(PRIMARY_KEY, SALT);
    let v2 = SecretCipher::new(
        Some(Arc::new(XorTestKek([0x5a; 32]))),
        Some(centaur_crypto::ActiveRecordEncryption::new(
            PRIMARY_KEY,
            SALT,
        )),
        true,
    )
    .unwrap();

    let static_id = fixture.static_secret("reenc", json!({}), None).await;
    let source_id: i64 = sqlx::query_scalar(
        "INSERT INTO secret_sources (static_secret_id, source_type, secret, config, created_at, updated_at) \
         VALUES ($1, 'control_plane', $2, '{}'::jsonb, now(), now()) RETURNING id",
    )
    .bind(static_id)
    .bind(legacy.encrypt("inline-val").await.unwrap())
    .fetch_one(&fixture.pool)
    .await
    .unwrap();

    let app_id: i64 = sqlx::query_scalar(
        "INSERT INTO oauth_apps (slug, provider, client_id, client_secret, created_by_id, created_at, updated_at) \
         VALUES ($1, 'slack', 'cid', $2, $3, now(), now()) RETURNING id",
    )
    .bind(fixture.name("oauth-app"))
    .bind(legacy.encrypt("oauth-sec").await.unwrap())
    .bind(fixture.admin)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();

    let broker_id: i64 = sqlx::query_scalar(
        "INSERT INTO broker_credentials \
         (foreign_id, name, token_endpoint, access_token, refresh_token, client_secret, \
          username, password, api_key, private_key, token_endpoint_headers, created_by_id, created_at, updated_at) \
         VALUES ($1, 'reenc', 'https://auth.example/token', $2, $3, $4, $5, $6, $7, $8, $9, $10, now(), now()) RETURNING id",
    )
    .bind(fixture.name("broker"))
    .bind(legacy.encrypt("bc-access").await.unwrap())
    .bind(legacy.encrypt("bc-refresh").await.unwrap())
    .bind(legacy.encrypt("bc-client").await.unwrap())
    .bind(legacy.encrypt("bc-user").await.unwrap())
    .bind(legacy.encrypt("bc-pass").await.unwrap())
    .bind(legacy.encrypt("bc-key").await.unwrap())
    .bind(legacy.encrypt("bc-pem").await.unwrap())
    .bind(legacy.encrypt(r#"{"X":"1"}"#).await.unwrap())
    .bind(fixture.admin)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();

    let bot_p = fixture.principal("bot-p").await;
    let bot_id: i64 = sqlx::query_scalar(
        "INSERT INTO bots (slug, name, principal_id, slack_app_id, slack_bot_user_id, slack_bot_token, slack_signing_secret, created_by_id) \
         VALUES ($1, 'Bot', $2, 'A1', 'U1', $3, $4, $5) RETURNING id",
    )
    .bind(fixture.name("bot"))
    .bind(bot_p)
    .bind(legacy.encrypt("xoxb-tok").await.unwrap())
    .bind(legacy.encrypt("sign-sec").await.unwrap())
    .bind(fixture.admin)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();

    assert!(
        reencrypt_legacy_fields(&fixture.pool, &legacy)
            .await
            .is_err()
    );

    let lock = try_acquire_reencryption_lock(&fixture.pool)
        .await
        .unwrap()
        .expect("acquire lock");
    assert!(is_reencryption_locked(&fixture.pool).await.unwrap());
    assert!(
        try_acquire_reencryption_lock(&fixture.pool)
            .await
            .unwrap()
            .is_none()
    );
    lock.release().await;
    assert!(!is_reencryption_locked(&fixture.pool).await.unwrap());

    assert_eq!(
        count_encrypted_fields(&fixture.pool)
            .await
            .unwrap()
            .legacy_count,
        12
    );
    let report = reencrypt_legacy_fields(&fixture.pool, &v2).await.unwrap();
    assert_eq!(report.rewritten, 12);
    assert_eq!(report.failed, 0);

    let checks: Vec<(String, &str)> = vec![
        (
            sqlx::query_scalar("SELECT secret FROM secret_sources WHERE id = $1")
                .bind(source_id)
                .fetch_one(&fixture.pool)
                .await
                .unwrap(),
            "inline-val",
        ),
        (
            sqlx::query_scalar("SELECT client_secret FROM oauth_apps WHERE id = $1")
                .bind(app_id)
                .fetch_one(&fixture.pool)
                .await
                .unwrap(),
            "oauth-sec",
        ),
        (
            sqlx::query_scalar("SELECT access_token FROM broker_credentials WHERE id = $1")
                .bind(broker_id)
                .fetch_one(&fixture.pool)
                .await
                .unwrap(),
            "bc-access",
        ),
        (
            sqlx::query_scalar("SELECT private_key FROM broker_credentials WHERE id = $1")
                .bind(broker_id)
                .fetch_one(&fixture.pool)
                .await
                .unwrap(),
            "bc-pem",
        ),
        (
            sqlx::query_scalar("SELECT slack_bot_token FROM bots WHERE id = $1")
                .bind(bot_id)
                .fetch_one(&fixture.pool)
                .await
                .unwrap(),
            "xoxb-tok",
        ),
    ];
    for (ct, expected) in checks {
        assert!(centaur_crypto::is_v2_ciphertext(&ct));
        assert_eq!(v2.decrypt(&ct).await.unwrap(), expected);
    }

    assert_eq!(
        count_encrypted_fields(&fixture.pool)
            .await
            .unwrap()
            .legacy_count,
        0
    );
    assert_eq!(
        count_encrypted_fields(&fixture.pool)
            .await
            .unwrap()
            .v2_count,
        12
    );
    assert_eq!(
        reencrypt_legacy_fields(&fixture.pool, &v2)
            .await
            .unwrap()
            .rewritten,
        0
    );

    drop(fixture);
    pool.close().await;
    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS {temp_db} WITH (FORCE)"
    )))
    .execute(&admin_pool)
    .await;
}
