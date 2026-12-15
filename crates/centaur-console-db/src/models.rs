//! Console's credential records, in the shape proxy configuration is built from.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CredentialKind {
    Static,
    GcpAuth,
    GcpIdToken,
    CentaurIdToken,
    AwsAuth,
    OauthToken,
    PgDsn,
    Hmac,
}

impl CredentialKind {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "static" => Some(Self::Static),
            "gcp_auth" => Some(Self::GcpAuth),
            "gcp_id_token" => Some(Self::GcpIdToken),
            "centaur_id_token" => Some(Self::CentaurIdToken),
            "aws_auth" => Some(Self::AwsAuth),
            "oauth_token" => Some(Self::OauthToken),
            "pg_dsn" => Some(Self::PgDsn),
            "hmac" => Some(Self::Hmac),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub struct Credential {
    pub kind: CredentialKind,
    pub id: i64,
    pub tier: i32,
    pub priority: i32,
    pub data: CredentialData,
    pub sources: Vec<SecretSource>,
    pub rules: Vec<RequestRule>,
}

#[derive(Debug)]
pub enum CredentialData {
    Static(StaticData),
    GcpAuth(GcpAuthData),
    GcpIdToken(GcpIdTokenData),
    CentaurIdToken(CentaurIdTokenData),
    AwsAuth(AwsAuthData),
    OauthToken(OauthTokenData),
    PgDsn(PgDsnData),
    Hmac(HmacData),
}

#[derive(Debug, Deserialize)]
pub struct StaticData {
    pub inject_config: Option<Value>,
    pub replace_config: Option<Value>,
}

#[derive(Debug, Deserialize)]
pub struct GcpAuthData {
    pub credentials_provider: Option<Value>,
    pub subject: Option<String>,
    pub scopes: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct GcpIdTokenData {
    pub audience: String,
    pub header: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CentaurIdTokenData {
    pub audience: String,
}

/// Parses a `centaur_id_token` audience and returns its normalized lowercase
/// DNS hostname when valid. Requires a bare `https://<hostname>` origin: no
/// userinfo, explicit port, path, query, fragment, IP literal, or wildcard.
pub fn centaur_id_token_audience_host(audience: &str) -> Option<String> {
    let trimmed = audience.trim();
    if matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "centaur-sandbox" | "centaur-codemode" | "centaur-brain"
    ) {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || (parsed.path() != "" && parsed.path() != "/")
        || trimmed.ends_with('/')
    {
        return None;
    }
    let url::Host::Domain(domain) = parsed.host()? else {
        return None;
    };
    let host = domain.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() || host.contains('*') {
        return None;
    }
    Some(host)
}

/// A Centaur ID token injection target resolved from a principal's grants.
/// `centaur-proxy-sync` signs a short-lived Ed25519 JWT for each target when
/// the turn has a verified actor email and appends it to `Config::secrets`.
#[derive(Clone, Debug)]
pub struct CentaurIdTokenTarget {
    pub audience: String,
    pub rules: Value,
}

#[derive(Debug, Deserialize)]
pub struct AwsAuthData {
    pub allowed_regions: Vec<String>,
    pub allowed_services: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct OauthTokenData {
    pub grant: String,
    pub token_endpoint: String,
    pub audience: Option<String>,
    pub scopes: Vec<String>,
    pub header: Option<String>,
    pub value_prefix: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct PgDsnData {
    pub foreign_id: String,
    pub database: String,
    pub role: Option<String>,
    pub settings: Vec<PostgresSetting>,
}

#[derive(Debug, Deserialize)]
pub struct PostgresSetting {
    pub name: String,
    pub value: Option<Value>,
    pub value_from: Option<PostgresValueFrom>,
}

#[derive(Debug, Deserialize)]
pub struct PostgresValueFrom {
    pub principal_label: Option<String>,
    pub proxy_label: Option<String>,
    pub principal_field: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct HmacData {
    pub timestamp_format: String,
    pub signature_algorithm: String,
    pub signature_key_encoding: String,
    pub signature_output_encoding: String,
    pub signature_message: String,
    pub headers: Vec<HmacHeader>,
    pub allow_chunked_body: bool,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct HmacHeader {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Deserialize)]
pub struct SecretSource {
    pub source_type: String,
    pub config: Map<String, Value>,
    pub secret: Option<String>,
    pub broker_access_token: Option<String>,
    pub role: Option<String>,
    pub role_kind: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct RequestRule {
    pub host: Option<String>,
    pub cidr: Option<String>,
    pub http_methods: Vec<String>,
    pub paths: Vec<String>,
}

/// A principal's proxy configuration: what iron-proxy receives on sync.
#[derive(Debug, Default)]
pub struct Config {
    pub secrets: Vec<Value>,
    pub transforms: Vec<Value>,
    pub postgres: Vec<Value>,
    pub centaur_id_tokens: Vec<CentaurIdTokenTarget>,
}
