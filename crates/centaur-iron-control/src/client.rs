//! The iron-control client api-rs registers principals, roles, secrets,
//! grants, and proxies with.
//!
//! Every call runs directly against the Console database through the same
//! `centaur_console_db` functions the Console handlers use, so validation,
//! reconciliation, cache invalidation, and timestamps match the Console API.
//! Writes are attributed to the Console system user
//! (`centaur_console_db::SYSTEM_USER_EMAIL`), not to any operator.

use std::collections::BTreeMap;

use centaur_console_db::areas::admin::{
    PROXY_LIST_FROM, PROXY_LIST_ORDER, PROXY_SELECT, ProxyChange, ProxyRow, admin_proxy,
    create_proxy as db_create_proxy, delete_proxy as db_delete_proxy,
    update_proxy as db_update_proxy,
};
use centaur_console_db::areas::principals::{
    GrantWrite, Grantee as DbGrantee, PermissionWrite, PrincipalError, PrincipalRow,
    PrincipalWrite, RoleWrite, assign_role as db_assign_role, create_grant as db_create_grant,
    grant_payload, list_grants, upsert_principal as db_upsert_principal,
    upsert_role as db_upsert_role,
    upsert_slack_channel_permission as db_upsert_slack_channel_permission,
};
use centaur_console_db::areas::secrets::{
    AwsAuthRequest, HmacRequest, OauthTokenRequest, SecretDocumentPayload, SecretKind, SecretRow,
    WriteDocument, WriteOptions, WriteTarget, write_secret as db_write_secret,
};
use centaur_console_db::{
    find_principal, find_principal_by_console_user_id, find_principal_by_foreign_id,
    find_principal_by_slack_identity, find_user_id_by_email, find_user_id_by_slack_identity,
    slack_bot_home_team,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

use crate::error::{IronControlError, Result};
use crate::models::{
    AwsAuthSecretInput, EffectiveConfig, GcpAuthSecretInput, GcpIdTokenSecretInput, Grant,
    GrantSecret, Grantee, HmacSecretInput, IdentityInput, OAuthTokenSecretInput, PgDsnSecretInput,
    Principal, PrincipalInput, Proxy, Role, SecretRecord, SlackChannelPermissionInput,
    StaticSecretInput,
};
use crate::registry::RoleSecretWriter;

const PRINCIPAL_OID_PREFIX: &str = "prn_";
const ROLE_OID_PREFIX: &str = "role_";
const PROXY_OID_PREFIX: &str = "prx_";
const TOKEN_PREFIX: &str = "iprx_";
const SANDBOX_REPO_CACHE_LABEL: &str = "centaur.sandbox_repo_cache";
const USER_KIND: &str = "user";

/// Registers Centaur's Console model directly through the Console database.
#[derive(Clone, Debug)]
pub struct IronControlClient {
    pool: PgPool,
}

impl IronControlClient {
    /// A client writing through `pool`, a writable Console database pool.
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    async fn operator_id(&self) -> Result<i64> {
        centaur_console_db::system_user_id(&self.pool)
            .await
            .map_err(IronControlError::ConsoleDb)
    }

    // ----- principals & roles ---------------------------------------------

    /// Upsert a principal by ``foreign_id`` (create if absent, update if changed;
    /// no-op when Console already stores identical fields).
    pub async fn upsert_principal(&self, input: &PrincipalInput) -> Result<Principal> {
        let operator = self.operator_id().await?;
        let write = principal_write(input);
        let (view, _) = db_upsert_principal(&self.pool, &input.foreign_id, &write, operator)
            .await
            .map_err(|error| principal_error("upsert principal", error))?;
        principal_from_row(view.row)
    }

    /// Upsert a role by ``foreign_id``.
    pub async fn upsert_role(&self, input: &IdentityInput) -> Result<Role> {
        let operator = self.operator_id().await?;
        let (view, _) = db_upsert_role(
            &self.pool,
            &input.foreign_id,
            &RoleWrite {
                foreign_id: Some(input.foreign_id.clone()),
                name: Some(Some(input.name.clone())),
                labels: (!input.labels.is_empty()).then(|| string_map(&input.labels)),
                slack_channel_permissions: None,
            },
            operator,
        )
        .await
        .map_err(|error| principal_error("upsert role", error))?;
        Ok(Role {
            id: centaur_console_db::oid("role", view.row.id),
            foreign_id: view.row.foreign_id,
            name: view.row.name.unwrap_or_default(),
            labels: string_labels(view.row.labels)?,
        })
    }

    /// The principal's effective config: the secrets and Postgres listeners
    /// its proxy would sync. Accepts the principal OID (``prn_…``) or a
    /// ``foreign_id``.
    pub async fn effective_config(&self, ident: &str) -> Result<EffectiveConfig> {
        let row = find_principal_ident(&self.pool, ident)
            .await?
            .ok_or_else(|| not_found("principal", ident))?;
        let config = centaur_console_db::effective_config(&self.pool, row.id)
            .await?
            .ok_or_else(|| not_found("principal", ident))?;
        serde_json::from_value(json!({ "secrets": config.secrets, "postgres": config.postgres }))
            .map_err(|error| invalid_data(format!("effective config for {ident}: {error}")))
    }

    /// Fetch a principal by OID (``prn_…``) or ``foreign_id``. Never creates it.
    pub async fn get_principal(&self, ident: &str) -> Result<Principal> {
        let row = find_principal_ident(&self.pool, ident)
            .await?
            .ok_or_else(|| not_found("principal", ident))?;
        principal_from_db(row)
    }

    /// Look up an existing principal by natural identity (`(slack_team_id,
    /// slack_user_id)`, `foreign_id`, or—when `allow_email_match` is true—an
    /// unlinked home-team Console user principal). Never creates it.
    ///
    /// Preapproved-only admission passes `allow_email_match = false` so a Console
    /// SSO login never implicitly preapproves a Slack DM without an explicit Slack
    /// principal binding.
    pub async fn find_principal_for_input(
        &self,
        input: &PrincipalInput,
        allow_email_match: bool,
    ) -> Result<Option<Principal>> {
        find_row_for_input(&self.pool, input, allow_email_match)
            .await?
            .map(principal_from_db)
            .transpose()
    }

    /// Assign a role (by OID) to a principal (by OID).
    pub async fn assign_role(&self, principal_id: &str, role_id: &str) -> Result<()> {
        let id = decode_oid(PRINCIPAL_OID_PREFIX, principal_id)
            .ok_or_else(|| not_found("principal", principal_id))?;
        if !role_id.starts_with(ROLE_OID_PREFIX) {
            return Err(not_found("role", role_id));
        }
        db_assign_role(&self.pool, id, role_id)
            .await
            .map(|_| ())
            .map_err(|error| principal_error("assign role", error))
    }

    /// Create or update one Slack channel permission row on a principal without
    /// replacing that principal's other Slack permissions (no-op when unchanged).
    pub async fn upsert_slack_channel_permission(
        &self,
        principal_id: &str,
        input: &SlackChannelPermissionInput,
    ) -> Result<()> {
        let id = decode_oid(PRINCIPAL_OID_PREFIX, principal_id)
            .ok_or_else(|| not_found("principal", principal_id))?;
        let write = PermissionWrite {
            channel_id: Some(input.channel_id.clone()),
            upload_enabled: Some(input.upload_enabled),
            download_enabled: Some(input.download_enabled),
            history_enabled: Some(input.history_enabled),
        };
        db_upsert_slack_channel_permission(&self.pool, DbGrantee::Principal(id), &write)
            .await
            .map(|_| ())
            .map_err(|error| principal_error("upsert slack channel permission", error))
    }

    // ----- secrets and grants ---------------------------------------------

    async fn write_secret(
        &self,
        kind: SecretKind,
        target: WriteTarget,
        document: WriteDocument,
        operation: &'static str,
    ) -> Result<SecretRecord> {
        let operator = self.operator_id().await?;
        let result = db_write_secret(
            &self.pool,
            kind,
            target,
            document,
            Some(operator),
            WriteOptions::default(),
        )
        .await
        .map_err(|error| write_error(operation, error))?;
        Ok(secret_record(result.row))
    }

    /// Upsert a static secret by ``foreign_id``.
    pub async fn upsert_static_secret(&self, input: &StaticSecretInput) -> Result<SecretRecord> {
        self.write_secret(
            SecretKind::Static,
            WriteTarget::ForeignId(input.foreign_id.clone()),
            document(input, "static secret")?,
            "static secret",
        )
        .await
    }

    /// Upsert an OAuth token secret by ``foreign_id``.
    pub async fn upsert_oauth_token_secret(
        &self,
        input: &OAuthTokenSecretInput,
    ) -> Result<SecretRecord> {
        self.write_secret(
            SecretKind::OauthToken,
            WriteTarget::ForeignId(input.foreign_id.clone()),
            deserialize_request::<OauthTokenRequest>(input, "oauth token secret")?.into(),
            "oauth token secret",
        )
        .await
    }

    /// Upsert a GCP auth secret by ``foreign_id``, or create one without.
    pub async fn upsert_gcp_auth_secret(&self, input: &GcpAuthSecretInput) -> Result<SecretRecord> {
        let target = match &input.foreign_id {
            Some(foreign_id) => WriteTarget::ForeignId(foreign_id.clone()),
            None => WriteTarget::New,
        };
        self.write_secret(
            SecretKind::GcpAuth,
            target,
            document(input, "GCP auth secret")?,
            "GCP auth secret",
        )
        .await
    }

    /// Upsert a GCP ID token secret by ``foreign_id``.
    pub async fn upsert_gcp_id_token_secret(
        &self,
        input: &GcpIdTokenSecretInput,
    ) -> Result<SecretRecord> {
        self.write_secret(
            SecretKind::GcpIdToken,
            WriteTarget::ForeignId(input.foreign_id.clone()),
            document(input, "GCP ID token secret")?,
            "GCP ID token secret",
        )
        .await
    }

    /// Upsert a Postgres DSN secret by ``foreign_id``.
    pub async fn upsert_pg_dsn_secret(&self, input: &PgDsnSecretInput) -> Result<SecretRecord> {
        self.write_secret(
            SecretKind::PgDsn,
            WriteTarget::ForeignId(input.foreign_id.clone()),
            document(input, "Postgres DSN secret")?,
            "Postgres DSN secret",
        )
        .await
    }

    /// Upsert an HMAC signing secret by ``foreign_id``.
    pub async fn upsert_hmac_secret(&self, input: &HmacSecretInput) -> Result<SecretRecord> {
        self.write_secret(
            SecretKind::Hmac,
            WriteTarget::ForeignId(input.foreign_id.clone()),
            deserialize_request::<HmacRequest>(input, "HMAC secret")?.into(),
            "HMAC secret",
        )
        .await
    }

    /// Upsert an AWS auth secret by ``foreign_id``.
    pub async fn upsert_aws_auth_secret(&self, input: &AwsAuthSecretInput) -> Result<SecretRecord> {
        self.write_secret(
            SecretKind::AwsAuth,
            WriteTarget::ForeignId(input.foreign_id.clone()),
            deserialize_request::<AwsAuthRequest>(input, "AWS auth secret")?.into(),
            "AWS auth secret",
        )
        .await
    }

    /// Attach a secret to a grantee (principal or role).
    pub async fn create_grant(&self, grantee: &Grantee, secret: &GrantSecret) -> Result<Grant> {
        let operator = self.operator_id().await?;
        let write = grant_write(grantee, secret);
        let (row, _) = db_create_grant(&self.pool, &write, operator)
            .await
            .map_err(|error| principal_error("create grant", error))?;
        let payload =
            grant_payload(&row).map_err(|error| principal_error("create grant", error))?;
        Ok(grant_from_payload(payload))
    }

    /// The grants attached to a role (by OID).
    pub async fn list_role_grants(&self, role: &str) -> Result<Vec<Grant>> {
        let id = decode_oid(ROLE_OID_PREFIX, role).ok_or_else(|| not_found("role", role))?;
        let rows = list_grants(&self.pool, DbGrantee::Role(id))
            .await
            .map_err(|error| principal_error("list role grants", error))?;
        rows.iter()
            .map(|row| {
                grant_payload(row)
                    .map(grant_from_payload)
                    .map_err(|error| principal_error("list role grants", error))
            })
            .collect()
    }

    // ----- proxies ---------------------------------------------------------

    /// Register a proxy owned by ``principal_id``, optionally bound to the
    /// requesting user's principal for the current turn. The returned
    /// [`Proxy::token`] is the plaintext ``iprx_`` bearer and is only
    /// available here.
    pub async fn create_proxy(
        &self,
        name: impl Into<String>,
        principal_id: impl Into<String>,
        requester_principal_id: Option<String>,
        labels: BTreeMap<String, String>,
    ) -> Result<Proxy> {
        let name = name.into();
        let principal = principal_id.into();
        if name.trim().is_empty() {
            return Err(invalid_data("proxy name can't be blank".to_owned()));
        }
        let principal_id = resolve_principal(&self.pool, Some(&principal))
            .await?
            .ok_or_else(|| not_found("principal", &principal))?;
        let requester_principal_id =
            resolve_principal(&self.pool, requester_principal_id.as_deref()).await?;
        let mut bytes = [0_u8; 32];
        getrandom::fill(&mut bytes).map_err(|error| IronControlError::InProcess {
            operation: "create proxy",
            message: format!("could not generate a proxy token: {error}"),
        })?;
        let token = format!("{TOKEN_PREFIX}{}", hex::encode(bytes));
        let token_hash = hex::encode(Sha256::digest(token.as_bytes()));
        let row = db_create_proxy(
            &self.pool,
            &name,
            &string_map_value(&labels),
            &token_hash,
            Some(principal_id),
            requester_principal_id,
        )
        .await
        .map_err(IronControlError::ConsoleDb)?;
        proxy_from_row(row, Some(token))
    }

    /// Reassign a proxy to a different principal. The ``iprx_`` token is
    /// unchanged; the proxy picks up the new principal's grants on its next
    /// sync from proxy-sync. The requester principal is re-bound (or cleared)
    /// on every assignment.
    pub async fn assign_proxy_principal(
        &self,
        id: &str,
        principal_id: &str,
        requester_principal_id: Option<&str>,
        labels: &BTreeMap<String, String>,
    ) -> Result<Proxy> {
        let proxy_id = decode_oid(PROXY_OID_PREFIX, id).ok_or_else(|| not_found("proxy", id))?;
        let principal_id = resolve_principal(&self.pool, Some(principal_id))
            .await?
            .ok_or_else(|| not_found("principal", principal_id))?;
        let requester_principal_id = resolve_principal(&self.pool, requester_principal_id).await?;
        let change = ProxyChange {
            name: None,
            labels: (!labels.is_empty()).then(|| string_map_value(labels)),
            principal_id: Some(Some(principal_id)),
            // Always re-bind: an omitted requester is an explicit clear on a turn
            // with no requester.
            requester_principal_id: Some(requester_principal_id),
        };
        let row = db_update_proxy(&self.pool, proxy_id, &change)
            .await
            .map_err(IronControlError::ConsoleDb)?
            .ok_or_else(|| not_found("proxy", id))?;
        proxy_from_row(row, None)
    }

    /// Deregister a proxy by OID.
    pub async fn delete_proxy(&self, id: &str) -> Result<()> {
        let proxy_id = decode_oid(PROXY_OID_PREFIX, id).ok_or_else(|| not_found("proxy", id))?;
        admin_proxy(&self.pool, proxy_id)
            .await
            .map_err(IronControlError::ConsoleDb)?
            .ok_or_else(|| not_found("proxy", id))?;
        db_delete_proxy(&self.pool, proxy_id)
            .await
            .map_err(IronControlError::ConsoleDb)
    }

    /// List proxies whose labels contain every entry in `labels`. The tokens
    /// are never returned: this is a sweep/reconciliation listing.
    pub async fn list_proxies_by_labels(
        &self,
        labels: &BTreeMap<String, String>,
    ) -> Result<Vec<Proxy>> {
        let rows: Vec<ProxyRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{PROXY_SELECT} {PROXY_LIST_FROM} {PROXY_LIST_ORDER}"
        )))
        .bind(None::<i64>)
        .bind(string_map_value(labels))
        .fetch_all(&self.pool)
        .await
        .map_err(centaur_console_db::Error::from)?;
        rows.into_iter()
            .map(|row| proxy_from_row(row, None))
            .collect()
    }
}

impl RoleSecretWriter for IronControlClient {
    type Error = crate::IronControlError;

    async fn list_role_grants(&self, role: &str) -> Result<Vec<Grant>> {
        IronControlClient::list_role_grants(self, role).await
    }
    async fn upsert_static_secret(&self, input: &StaticSecretInput) -> Result<SecretRecord> {
        IronControlClient::upsert_static_secret(self, input).await
    }
    async fn upsert_oauth_token_secret(
        &self,
        input: &OAuthTokenSecretInput,
    ) -> Result<SecretRecord> {
        IronControlClient::upsert_oauth_token_secret(self, input).await
    }
    async fn upsert_gcp_auth_secret(&self, input: &GcpAuthSecretInput) -> Result<SecretRecord> {
        IronControlClient::upsert_gcp_auth_secret(self, input).await
    }
    async fn upsert_gcp_id_token_secret(
        &self,
        input: &GcpIdTokenSecretInput,
    ) -> Result<SecretRecord> {
        IronControlClient::upsert_gcp_id_token_secret(self, input).await
    }
    async fn upsert_pg_dsn_secret(&self, input: &PgDsnSecretInput) -> Result<SecretRecord> {
        IronControlClient::upsert_pg_dsn_secret(self, input).await
    }
    async fn upsert_hmac_secret(&self, input: &HmacSecretInput) -> Result<SecretRecord> {
        IronControlClient::upsert_hmac_secret(self, input).await
    }
    async fn upsert_aws_auth_secret(&self, input: &AwsAuthSecretInput) -> Result<SecretRecord> {
        IronControlClient::upsert_aws_auth_secret(self, input).await
    }
    async fn create_grant(&self, grantee: &Grantee, secret: &GrantSecret) -> Result<Grant> {
        IronControlClient::create_grant(self, grantee, secret).await
    }
}

async fn find_row_for_input(
    pool: &PgPool,
    input: &PrincipalInput,
    allow_email_match: bool,
) -> Result<Option<centaur_console_db::Principal>> {
    let team_id = input
        .slack_team_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let user_id = input
        .slack_user_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let (Some(team), Some(user)) = (team_id, user_id)
        && let Some(row) = find_principal_by_slack_identity(pool, team, user).await?
    {
        return Ok(Some(row));
    }
    if let Some(row) = find_principal_by_foreign_id(pool, &input.foreign_id).await? {
        return Ok(Some(row));
    }
    if allow_email_match
        && input.kind.as_deref() == Some(USER_KIND)
        && let Some(team) = team_id
        && slack_bot_home_team(pool, team).await?
    {
        let mut console_user_id = match user_id {
            Some(uid) => find_user_id_by_slack_identity(pool, team, uid).await?,
            None => None,
        };
        if console_user_id.is_none()
            && let Some(email) = input
                .slack_email
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_lowercase)
                .filter(|e| e != centaur_console_db::SYSTEM_USER_EMAIL)
        {
            console_user_id = find_user_id_by_email(pool, &email).await?;
        }
        if let Some(uid) = console_user_id
            && let Some(row) = find_principal_by_console_user_id(pool, uid).await?
            && row
                .slack_user_id
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
        {
            return Ok(Some(row));
        }
    }
    Ok(None)
}

async fn find_principal_ident(
    pool: &PgPool,
    ident: &str,
) -> Result<Option<centaur_console_db::Principal>> {
    if ident.starts_with(PRINCIPAL_OID_PREFIX) {
        return match decode_oid(PRINCIPAL_OID_PREFIX, ident) {
            Some(id) => Ok(find_principal(pool, id).await?),
            None => Ok(None),
        };
    }
    Ok(find_principal_by_foreign_id(pool, ident).await?)
}

async fn resolve_principal(pool: &PgPool, reference: Option<&str>) -> Result<Option<i64>> {
    let Some(reference) = reference.filter(|reference| !reference.trim().is_empty()) else {
        return Ok(None);
    };
    let id = decode_oid(PRINCIPAL_OID_PREFIX, reference)
        .ok_or_else(|| not_found("principal", reference))?;
    find_principal(pool, id)
        .await
        .map_err(IronControlError::ConsoleDb)?
        .map(|principal| principal.id)
        .map(Some)
        .ok_or_else(|| not_found("principal", reference))
}

fn principal_write(input: &PrincipalInput) -> PrincipalWrite {
    PrincipalWrite {
        foreign_id: Some(input.foreign_id.clone()),
        name: Some(Some(input.name.clone())),
        kind: input.kind.clone().map(Some),
        labels: (!input.labels.is_empty()).then(|| string_map(&input.labels)),
        slack_user_id: input.slack_user_id.clone().map(Some),
        slack_channel_id: input.slack_channel_id.clone().map(Some),
        slack_team_id: input.slack_team_id.clone().map(Some),
        slack_email: input.slack_email.clone().map(Some),
        ..PrincipalWrite::default()
    }
}

fn principal_from_db(row: centaur_console_db::Principal) -> Result<Principal> {
    principal_from_parts(
        row.id,
        row.foreign_id,
        row.name,
        row.labels,
        row.sandbox_repo_cache,
        row.sandbox_observability_enabled,
    )
}

fn principal_from_row(row: PrincipalRow) -> Result<Principal> {
    principal_from_parts(
        row.id,
        row.foreign_id,
        row.name,
        row.labels,
        row.sandbox_repo_cache,
        row.sandbox_observability_enabled,
    )
}

fn principal_from_parts(
    id: i64,
    foreign_id: Option<String>,
    name: Option<String>,
    labels: Value,
    sandbox_repo_cache: String,
    sandbox_observability_enabled: bool,
) -> Result<Principal> {
    let mut labels = string_labels(labels)?;
    labels.insert(SANDBOX_REPO_CACHE_LABEL.to_owned(), sandbox_repo_cache);
    Ok(Principal {
        id: centaur_console_db::oid("prn", id),
        foreign_id,
        name: name.unwrap_or_default(),
        labels,
        sandbox_observability_enabled,
    })
}

fn grant_write(grantee: &Grantee, secret: &GrantSecret) -> GrantWrite {
    let mut write = GrantWrite::default();
    match grantee {
        Grantee::Principal(id) => write.principal_id = Some(id.clone()),
        Grantee::Role(id) => write.role_id = Some(id.clone()),
    }
    let id = secret.oid().to_owned();
    match secret {
        GrantSecret::Static(_) => write.static_secret_id = Some(id),
        GrantSecret::GcpAuth(_) => write.gcp_auth_secret_id = Some(id),
        GrantSecret::GcpIdToken(_) => write.gcp_id_token_secret_id = Some(id),
        GrantSecret::OAuthToken(_) => write.oauth_token_secret_id = Some(id),
        GrantSecret::PgDsn(_) => write.pg_dsn_secret_id = Some(id),
        GrantSecret::Hmac(_) => write.hmac_secret_id = Some(id),
        GrantSecret::AwsAuth(_) => write.aws_auth_secret_id = Some(id),
        GrantSecret::SshKey(_) => write.ssh_key_secret_id = Some(id),
    }
    write
}

fn grant_from_payload(payload: centaur_console_db::areas::principals::GrantPayload) -> Grant {
    Grant {
        id: payload.id,
        principal_id: payload.principal_id,
        role_id: payload.role_id,
        static_secret_id: payload.static_secret_id,
        oauth_token_secret_id: payload.oauth_token_secret_id,
        gcp_auth_secret_id: payload.gcp_auth_secret_id,
        gcp_id_token_secret_id: payload.gcp_id_token_secret_id,
        pg_dsn_secret_id: payload.pg_dsn_secret_id,
        hmac_secret_id: payload.hmac_secret_id,
        aws_auth_secret_id: payload.aws_auth_secret_id,
        ssh_key_secret_id: payload.ssh_key_secret_id,
    }
}

fn secret_record(row: SecretRow) -> SecretRecord {
    SecretRecord {
        id: row.oid(),
        foreign_id: row.foreign_id,
        name: row.name,
    }
}

fn proxy_from_row(row: ProxyRow, token: Option<String>) -> Result<Proxy> {
    Ok(Proxy {
        id: centaur_console_db::oid("prx", row.id),
        name: row.name,
        principal_id: row
            .principal_id
            .map(|id| centaur_console_db::oid("prn", id))
            .unwrap_or_default(),
        labels: string_labels(row.labels)?,
        token,
        created_at: Some(row.created_at),
    })
}

fn document(input: &impl Serialize, operation: &'static str) -> Result<WriteDocument> {
    let payload: SecretDocumentPayload = deserialize_request(input, operation)?;
    Ok(payload.into())
}

fn deserialize_request<T: DeserializeOwned>(
    input: &impl Serialize,
    operation: &'static str,
) -> Result<T> {
    let value = serde_json::to_value(input).map_err(|error| IronControlError::InProcess {
        operation,
        message: format!("could not serialize the request: {error}"),
    })?;
    serde_json::from_value(value).map_err(|error| IronControlError::InProcess {
        operation,
        message: format!("request did not match Console's document: {error}"),
    })
}

fn decode_oid(prefix: &str, oid: &str) -> Option<i64> {
    centaur_console_db::decode_oid(prefix.trim_end_matches('_'), oid)
}

fn not_found(resource: &'static str, ident: &str) -> IronControlError {
    IronControlError::NotFound {
        resource,
        ident: ident.to_owned(),
    }
}

fn invalid_data(message: String) -> IronControlError {
    IronControlError::ConsoleDb(centaur_console_db::Error::InvalidData(message))
}

fn principal_error(operation: &'static str, error: PrincipalError) -> IronControlError {
    match error {
        PrincipalError::NotFound(message) => IronControlError::InProcess { operation, message },
        PrincipalError::Database(error) => IronControlError::ConsoleDb(error.into()),
        PrincipalError::Encryption(error) => {
            IronControlError::ConsoleDb(centaur_console_db::Error::Encryption(error))
        }
        PrincipalError::BadRequest(message) | PrincipalError::Internal(message) => {
            IronControlError::InProcess { operation, message }
        }
        PrincipalError::Validation(errors) => IronControlError::InProcess {
            operation,
            message: errors.to_string(),
        },
    }
}

fn write_error(
    operation: &'static str,
    error: centaur_console_db::areas::secrets::WriteError,
) -> IronControlError {
    use centaur_console_db::areas::secrets::WriteError;
    match error {
        WriteError::NotFound(message) => IronControlError::InProcess { operation, message },
        WriteError::Validation(details) => IronControlError::InProcess {
            operation,
            message: format!("validation failed: {details}"),
        },
        WriteError::BadRequest(message) => IronControlError::InProcess { operation, message },
        WriteError::Internal(error) => IronControlError::ConsoleDb(error),
    }
}

fn string_map(labels: &BTreeMap<String, String>) -> Map<String, Value> {
    labels
        .iter()
        .map(|(key, value)| (key.clone(), Value::String(value.clone())))
        .collect()
}

fn string_map_value(labels: &BTreeMap<String, String>) -> Value {
    Value::Object(string_map(labels))
}

fn string_labels(value: Value) -> Result<BTreeMap<String, String>> {
    let Value::Object(stored) = value else {
        return Err(invalid_data("labels are not an object".to_owned()));
    };
    let mut labels = BTreeMap::new();
    for (key, value) in stored {
        let Value::String(value) = value else {
            return Err(invalid_data(format!("label {key:?} is not a string")));
        };
        labels.insert(key, value);
    }
    Ok(labels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oids_decode_with_the_console_prefix() {
        let oid = centaur_console_db::oid("prn", 42);
        assert_eq!(decode_oid(PRINCIPAL_OID_PREFIX, &oid), Some(42));
        assert_eq!(decode_oid(PRINCIPAL_OID_PREFIX, "not-an-oid"), None);
    }
}
