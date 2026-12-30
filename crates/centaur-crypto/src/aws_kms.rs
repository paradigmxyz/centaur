use std::{
    collections::BTreeMap,
    fmt,
    net::IpAddr,
    path::PathBuf,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::sync::Mutex;
use url::{Host, Url};
use zeroize::Zeroizing;

use crate::{CryptoError, KekProvider};

const AWS_KMS_SERVICE: &str = "kms";
const AWS_KMS_CONTENT_TYPE: &str = "application/x-amz-json-1.1";
const AWS_KMS_ENCRYPT_TARGET: &str = "TrentService.Encrypt";
const AWS_KMS_DECRYPT_TARGET: &str = "TrentService.Decrypt";
const AWS_IMDS_BASE_URL: &str = "http://169.254.169.254";
const IMDS_TOKEN_TTL_SECS: &str = "21600";
const DEFAULT_WEB_IDENTITY_SESSION_NAME: &str = "centaur-kms";
const ENCRYPTION_CONTEXT_AAD_KEY: &str = "centaur_aad";
const CREDENTIAL_REFRESH_MARGIN: Duration = Duration::from_secs(60);
const MAX_CREDENTIAL_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const KMS_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const KMS_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const KMS_TRANSIENT_RETRY_DELAY: Duration = Duration::from_millis(200);

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedAwsKmsKeyArn {
    arn: String,
    partition: String,
    region: String,
}

impl ParsedAwsKmsKeyArn {
    fn dns_suffix(&self) -> &'static str {
        match self.partition.as_str() {
            "aws-cn" => "amazonaws.com.cn",
            _ => "amazonaws.com",
        }
    }

    fn kms_endpoint(&self) -> String {
        format!("https://kms.{}.{}", self.region, self.dns_suffix())
    }

    fn sts_endpoint(&self) -> String {
        format!("https://sts.{}.{}", self.region, self.dns_suffix())
    }
}

/// Validates an AWS KMS key ARN:
/// `arn:<partition>:kms:<region>:<account-id>:key/<key-id>`.
pub fn validate_aws_kms_key_arn(arn: &str) -> Result<String, CryptoError> {
    parse_aws_kms_key_arn(arn).map(|parsed| parsed.arn)
}

fn parse_aws_kms_key_arn(arn: &str) -> Result<ParsedAwsKmsKeyArn, CryptoError> {
    let trimmed = arn.trim();
    let parts: Vec<&str> = trimmed.split(':').collect();
    if parts.len() != 6 || parts[0] != "arn" || parts[2] != "kms" {
        return Err(invalid_arn_error());
    }
    let partition = parts[1];
    if !matches!(partition, "aws" | "aws-cn" | "aws-us-gov") {
        return Err(invalid_arn_error());
    }
    let region = parts[3];
    if !is_valid_aws_region(region) {
        return Err(invalid_arn_error());
    }
    let account_id = parts[4];
    if account_id.len() != 12 || !account_id.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid_arn_error());
    }
    let Some(key_id) = parts[5].strip_prefix("key/") else {
        return Err(invalid_arn_error());
    };
    if key_id.is_empty()
        || key_id == "."
        || key_id == ".."
        || !key_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(invalid_arn_error());
    }
    Ok(ParsedAwsKmsKeyArn {
        arn: trimmed.to_owned(),
        partition: partition.to_owned(),
        region: region.to_owned(),
    })
}

fn is_valid_aws_region(region: &str) -> bool {
    let bytes = region.as_bytes();
    !bytes.is_empty()
        && bytes[0].is_ascii_lowercase()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
        && !region.contains("--")
}

fn invalid_arn_error() -> CryptoError {
    CryptoError::KmsPermanent(
        "invalid AWS KMS key ARN; expected arn:<partition>:kms:<region>:<account-id>:key/<key-id>"
            .to_owned(),
    )
}

#[derive(Clone)]
struct AwsCredentials {
    access_key_id: String,
    secret_access_key: Zeroizing<String>,
    session_token: Option<Zeroizing<String>>,
}

struct CachedAwsCredentials {
    credentials: AwsCredentials,
    expires_at: Instant,
}

enum CredentialSource {
    Static(AwsCredentials),
    Container {
        uri: String,
        auth_token_file: Option<PathBuf>,
        auth_token: Option<Zeroizing<String>>,
    },
    WebIdentity {
        role_arn: String,
        token_file: PathBuf,
        session_name: String,
        sts_endpoint: String,
    },
    Imds {
        base_url: String,
    },
}

/// AWS KMS KEK provider authenticating via standard AWS credentials:
/// static environment variables, EKS Pod Identity / container credentials,
/// IRSA (`AssumeRoleWithWebIdentity`), or EC2 IMDSv2.
pub struct AwsKmsKekProvider {
    kms_client: reqwest::Client,
    metadata_client: reqwest::Client,
    key_arn: String,
    region: String,
    kms_endpoint: String,
    kms_host: String,
    credential_source: CredentialSource,
    credentials_cache: Mutex<Option<CachedAwsCredentials>>,
}

impl fmt::Debug for AwsKmsKekProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AwsKmsKekProvider")
            .field("key_arn", &self.key_arn)
            .field("region", &self.region)
            .finish_non_exhaustive()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct KmsEncryptRequest<'a> {
    key_id: &'a str,
    plaintext: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    encryption_context: Option<BTreeMap<&'static str, String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct KmsEncryptResponse {
    ciphertext_blob: String,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct KmsDecryptRequest<'a> {
    key_id: &'a str,
    ciphertext_blob: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    encryption_context: Option<BTreeMap<&'static str, String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct KmsDecryptResponse {
    plaintext: String,
}

#[derive(Deserialize)]
struct AwsJsonError {
    #[serde(rename = "__type")]
    error_type: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct MetadataCredentialsResponse {
    access_key_id: String,
    secret_access_key: String,
    token: Option<String>,
    expiration: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct StsWebIdentityJsonResponse {
    assume_role_with_web_identity_response: StsWebIdentityJsonResultWrapper,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct StsWebIdentityJsonResultWrapper {
    assume_role_with_web_identity_result: StsWebIdentityJsonResult,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct StsWebIdentityJsonResult {
    credentials: StsJsonCredentials,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct StsJsonCredentials {
    access_key_id: String,
    secret_access_key: String,
    session_token: String,
    expiration: StsExpiration,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StsExpiration {
    EpochSeconds(f64),
    Rfc3339(String),
}

impl AwsKmsKekProvider {
    pub fn new(key_arn: impl AsRef<str>) -> Result<Self, CryptoError> {
        let parsed = parse_aws_kms_key_arn(key_arn.as_ref())?;
        let credential_source = resolve_credential_source_from_env(&parsed.sts_endpoint())?;
        Self::with_config(parsed, None, credential_source, true)
    }

    fn with_config(
        parsed: ParsedAwsKmsKeyArn,
        kms_endpoint_override: Option<String>,
        credential_source: CredentialSource,
        https_only: bool,
    ) -> Result<Self, CryptoError> {
        let kms_endpoint = kms_endpoint_override.unwrap_or_else(|| parsed.kms_endpoint());
        let kms_host = extract_host_header(&kms_endpoint)?;
        let kms_client = reqwest::Client::builder()
            .https_only(https_only)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(KMS_CONNECT_TIMEOUT)
            .timeout(KMS_REQUEST_TIMEOUT)
            .build()
            .map_err(|_| CryptoError::KmsPermanent("failed to build KMS HTTP client".to_owned()))?;
        let metadata_client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(KMS_CONNECT_TIMEOUT)
            .timeout(KMS_REQUEST_TIMEOUT)
            .build()
            .map_err(|_| {
                CryptoError::KmsPermanent("failed to build metadata HTTP client".to_owned())
            })?;
        Ok(Self {
            kms_client,
            metadata_client,
            key_arn: parsed.arn,
            region: parsed.region,
            kms_endpoint,
            kms_host,
            credential_source,
            credentials_cache: Mutex::new(None),
        })
    }

    async fn credentials(&self, force_refresh: bool) -> Result<AwsCredentials, CryptoError> {
        if let CredentialSource::Static(creds) = &self.credential_source {
            return Ok(creds.clone());
        }

        let mut guard = self.credentials_cache.lock().await;
        if !force_refresh
            && let Some(cached) = guard.as_ref()
            && cached.expires_at > Instant::now()
        {
            return Ok(cached.credentials.clone());
        }

        let cached = match &self.credential_source {
            CredentialSource::Static(_) => unreachable!(),
            CredentialSource::Container {
                uri,
                auth_token_file,
                auth_token,
            } => {
                self.fetch_container_credentials(
                    uri,
                    auth_token_file.as_deref(),
                    auth_token.as_deref().map(String::as_str),
                )
                .await?
            }
            CredentialSource::WebIdentity {
                role_arn,
                token_file,
                session_name,
                sts_endpoint,
            } => {
                self.fetch_web_identity_credentials(
                    sts_endpoint,
                    role_arn,
                    token_file,
                    session_name,
                )
                .await?
            }
            CredentialSource::Imds { base_url } => self.fetch_imds_credentials(base_url).await?,
        };
        let creds = cached.credentials.clone();
        *guard = Some(cached);
        Ok(creds)
    }

    async fn fetch_container_credentials(
        &self,
        uri: &str,
        auth_token_file: Option<&std::path::Path>,
        auth_token: Option<&str>,
    ) -> Result<CachedAwsCredentials, CryptoError> {
        let mut req = self.metadata_client.get(uri);
        if let Some(path) = auth_token_file {
            let token = Zeroizing::new(
                tokio::fs::read_to_string(path)
                    .await
                    .map_err(|_| {
                        CryptoError::KmsTransient(
                            "failed to read container authorization token file".to_owned(),
                        )
                    })?
                    .trim()
                    .to_owned(),
            );
            req = req.header("Authorization", token.as_str());
        } else if let Some(token) = auth_token {
            req = req.header("Authorization", token);
        }

        let response = req.send().await.map_err(|_| {
            CryptoError::KmsTransient("container credentials request failed".to_owned())
        })?;
        if !response.status().is_success() {
            return Err(classify_http_error(
                "container credentials",
                response.status(),
                None,
            ));
        }
        let payload: MetadataCredentialsResponse = response.json().await.map_err(|_| {
            CryptoError::KmsTransient("invalid container credentials response".to_owned())
        })?;
        metadata_response_to_cached(payload)
    }

    async fn fetch_web_identity_credentials(
        &self,
        sts_endpoint: &str,
        role_arn: &str,
        token_file: &std::path::Path,
        session_name: &str,
    ) -> Result<CachedAwsCredentials, CryptoError> {
        let web_identity_token = Zeroizing::new(
            tokio::fs::read_to_string(token_file)
                .await
                .map_err(|_| {
                    CryptoError::KmsTransient("failed to read web identity token file".to_owned())
                })?
                .trim()
                .to_owned(),
        );
        if web_identity_token.is_empty() {
            return Err(CryptoError::KmsPermanent(
                "web identity token file is empty".to_owned(),
            ));
        }

        let form = [
            ("Action", "AssumeRoleWithWebIdentity"),
            ("Version", "2011-06-15"),
            ("RoleArn", role_arn),
            ("RoleSessionName", session_name),
            ("WebIdentityToken", web_identity_token.as_str()),
        ];
        let response = self
            .kms_client
            .post(sts_endpoint)
            .header("Accept", "application/json")
            .form(&form)
            .send()
            .await
            .map_err(|_| {
                CryptoError::KmsTransient("STS AssumeRoleWithWebIdentity request failed".to_owned())
            })?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            let code = parse_aws_error_type(&body);
            return Err(classify_http_error(
                "STS AssumeRoleWithWebIdentity",
                status,
                code.as_deref(),
            ));
        }
        let body = response.text().await.map_err(|_| {
            CryptoError::KmsTransient("invalid STS AssumeRoleWithWebIdentity response".to_owned())
        })?;
        parse_sts_web_identity_response(&body)
    }

    async fn fetch_imds_credentials(
        &self,
        base_url: &str,
    ) -> Result<CachedAwsCredentials, CryptoError> {
        let base = base_url.trim_end_matches('/');
        let token_resp = self
            .metadata_client
            .put(format!("{base}/latest/api/token"))
            .header("X-aws-ec2-metadata-token-ttl-seconds", IMDS_TOKEN_TTL_SECS)
            .send()
            .await
            .map_err(|_| CryptoError::KmsTransient("IMDSv2 token request failed".to_owned()))?;
        if !token_resp.status().is_success() {
            return Err(classify_http_error(
                "IMDSv2 token",
                token_resp.status(),
                None,
            ));
        }
        let imds_token = Zeroizing::new(
            token_resp
                .text()
                .await
                .map_err(|_| CryptoError::KmsTransient("invalid IMDSv2 token response".to_owned()))?
                .trim()
                .to_owned(),
        );

        let role_resp = self
            .metadata_client
            .get(format!("{base}/latest/meta-data/iam/security-credentials/"))
            .header("X-aws-ec2-metadata-token", imds_token.as_str())
            .send()
            .await
            .map_err(|_| CryptoError::KmsTransient("IMDSv2 role request failed".to_owned()))?;
        if !role_resp.status().is_success() {
            return Err(classify_http_error("IMDSv2 role", role_resp.status(), None));
        }
        let role_body = role_resp
            .text()
            .await
            .map_err(|_| CryptoError::KmsTransient("invalid IMDSv2 role response".to_owned()))?;
        let role_name = role_body
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .ok_or_else(|| {
                CryptoError::KmsPermanent("IMDSv2 returned no IAM role name".to_owned())
            })?;
        if role_name.contains('/') || role_name.contains("..") {
            return Err(CryptoError::KmsPermanent(
                "IMDSv2 returned invalid IAM role name".to_owned(),
            ));
        }

        let creds_resp = self
            .metadata_client
            .get(format!(
                "{base}/latest/meta-data/iam/security-credentials/{role_name}"
            ))
            .header("X-aws-ec2-metadata-token", imds_token.as_str())
            .send()
            .await
            .map_err(|_| {
                CryptoError::KmsTransient("IMDSv2 credentials request failed".to_owned())
            })?;
        if !creds_resp.status().is_success() {
            return Err(classify_http_error(
                "IMDSv2 credentials",
                creds_resp.status(),
                None,
            ));
        }
        let payload: MetadataCredentialsResponse = creds_resp.json().await.map_err(|_| {
            CryptoError::KmsTransient("invalid IMDSv2 credentials response".to_owned())
        })?;
        metadata_response_to_cached(payload)
    }

    async fn kms_post<Req: Serialize, Res: DeserializeOwned>(
        &self,
        target: &str,
        body: &Req,
    ) -> Result<Res, CryptoError> {
        let body_bytes = serde_json::to_vec(body)
            .map_err(|_| CryptoError::KmsPermanent(format!("failed to serialize KMS {target}")))?;
        let mut refreshed_creds = false;
        let mut retried_transient = false;

        loop {
            let creds = self.credentials(refreshed_creds).await?;
            let now = OffsetDateTime::now_utc();
            let amz_date = format_amz_date(now);
            let authorization = sign_kms_request(
                &creds,
                &self.region,
                &self.kms_host,
                target,
                &amz_date,
                &body_bytes,
            );

            let mut request = self
                .kms_client
                .post(&self.kms_endpoint)
                .header("Content-Type", AWS_KMS_CONTENT_TYPE)
                .header("X-Amz-Target", target)
                .header("X-Amz-Date", &amz_date)
                .header("Authorization", authorization.as_str())
                .body(body_bytes.clone());
            if let Some(token) = &creds.session_token {
                request = request.header("X-Amz-Security-Token", token.as_str());
            }

            let response = match request.send().await {
                Ok(resp) => resp,
                Err(_) if !retried_transient => {
                    retried_transient = true;
                    tokio::time::sleep(KMS_TRANSIENT_RETRY_DELAY).await;
                    continue;
                }
                Err(_) => {
                    return Err(CryptoError::KmsTransient(format!(
                        "KMS {target} request failed"
                    )));
                }
            };

            if !response.status().is_success() {
                let status = response.status();
                let resp_body = response.text().await.unwrap_or_default();
                let error_code = parse_aws_error_type(&resp_body);

                if is_expired_token_error(status, error_code.as_deref())
                    && !refreshed_creds
                    && !matches!(self.credential_source, CredentialSource::Static(_))
                {
                    refreshed_creds = true;
                    *self.credentials_cache.lock().await = None;
                    continue;
                }

                let err =
                    classify_http_error(&format!("KMS {target}"), status, error_code.as_deref());
                if matches!(err, CryptoError::KmsTransient(_)) && !retried_transient {
                    retried_transient = true;
                    tokio::time::sleep(KMS_TRANSIENT_RETRY_DELAY).await;
                    continue;
                }
                return Err(err);
            }

            return response
                .json()
                .await
                .map_err(|_| CryptoError::KmsTransient(format!("invalid KMS {target} response")));
        }
    }
}

#[async_trait]
impl KekProvider for AwsKmsKekProvider {
    async fn wrap(&self, plaintext_dek: &[u8], aad: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let parsed: KmsEncryptResponse = self
            .kms_post(
                AWS_KMS_ENCRYPT_TARGET,
                &KmsEncryptRequest {
                    key_id: &self.key_arn,
                    plaintext: STANDARD.encode(plaintext_dek),
                    encryption_context: make_encryption_context(aad),
                },
            )
            .await?;
        STANDARD
            .decode(&parsed.ciphertext_blob)
            .map_err(|_| CryptoError::KmsPermanent("invalid KMS ciphertext base64".to_owned()))
    }

    async fn unwrap(
        &self,
        wrapped_dek: &[u8],
        aad: &[u8],
    ) -> Result<Zeroizing<[u8; 32]>, CryptoError> {
        let parsed: KmsDecryptResponse = self
            .kms_post(
                AWS_KMS_DECRYPT_TARGET,
                &KmsDecryptRequest {
                    key_id: &self.key_arn,
                    ciphertext_blob: STANDARD.encode(wrapped_dek),
                    encryption_context: make_encryption_context(aad),
                },
            )
            .await?;
        let plaintext =
            Zeroizing::new(STANDARD.decode(&parsed.plaintext).map_err(|_| {
                CryptoError::KmsPermanent("invalid KMS plaintext base64".to_owned())
            })?);
        let mut key = Zeroizing::new([0u8; 32]);
        if plaintext.len() != 32 {
            return Err(CryptoError::KmsPermanent(
                "unwrapped DEK was not 32 bytes".to_owned(),
            ));
        }
        key.copy_from_slice(&plaintext);
        Ok(key)
    }

    async fn verify_auth(&self) -> Result<(), CryptoError> {
        let _ = self.credentials(false).await?;
        Ok(())
    }
}

fn make_encryption_context(aad: &[u8]) -> Option<BTreeMap<&'static str, String>> {
    if aad.is_empty() {
        return None;
    }
    let mut ctx = BTreeMap::new();
    ctx.insert(ENCRYPTION_CONTEXT_AAD_KEY, STANDARD.encode(aad));
    Some(ctx)
}

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn resolve_credential_source_from_env(sts_endpoint: &str) -> Result<CredentialSource, CryptoError> {
    let access_key = env_non_empty("AWS_ACCESS_KEY_ID");
    let secret_key = env_non_empty("AWS_SECRET_ACCESS_KEY");
    match (access_key, secret_key) {
        (Some(access_key_id), Some(secret_access_key)) => {
            let session_token = env_non_empty("AWS_SESSION_TOKEN").map(Zeroizing::new);
            return Ok(CredentialSource::Static(AwsCredentials {
                access_key_id,
                secret_access_key: Zeroizing::new(secret_access_key),
                session_token,
            }));
        }
        (Some(_), None) | (None, Some(_)) => {
            return Err(CryptoError::KmsPermanent(
                "AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY must both be set".to_owned(),
            ));
        }
        (None, None) => {}
    }

    if let Some(uri) = env_non_empty("AWS_CONTAINER_CREDENTIALS_FULL_URI") {
        validate_container_credentials_uri(&uri)?;
        let auth_token_file =
            env_non_empty("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE").map(PathBuf::from);
        let auth_token = env_non_empty("AWS_CONTAINER_AUTHORIZATION_TOKEN").map(Zeroizing::new);
        return Ok(CredentialSource::Container {
            uri,
            auth_token_file,
            auth_token,
        });
    }

    let role_arn = env_non_empty("AWS_ROLE_ARN");
    let token_file = env_non_empty("AWS_WEB_IDENTITY_TOKEN_FILE");
    match (role_arn, token_file) {
        (Some(role_arn), Some(token_file)) => {
            let session_name = env_non_empty("AWS_ROLE_SESSION_NAME")
                .unwrap_or_else(|| DEFAULT_WEB_IDENTITY_SESSION_NAME.to_owned());
            return Ok(CredentialSource::WebIdentity {
                role_arn,
                token_file: PathBuf::from(token_file),
                session_name,
                sts_endpoint: sts_endpoint.to_owned(),
            });
        }
        (Some(_), None) | (None, Some(_)) => {
            return Err(CryptoError::KmsPermanent(
                "AWS_ROLE_ARN and AWS_WEB_IDENTITY_TOKEN_FILE must both be set".to_owned(),
            ));
        }
        (None, None) => {}
    }

    Ok(CredentialSource::Imds {
        base_url: AWS_IMDS_BASE_URL.to_owned(),
    })
}

fn validate_container_credentials_uri(uri: &str) -> Result<(), CryptoError> {
    let parsed = Url::parse(uri).map_err(|_| {
        CryptoError::KmsPermanent("invalid AWS_CONTAINER_CREDENTIALS_FULL_URI".to_owned())
    })?;
    if parsed.scheme() == "https" {
        return Ok(());
    }
    if parsed.scheme() != "http" {
        return Err(CryptoError::KmsPermanent(
            "AWS_CONTAINER_CREDENTIALS_FULL_URI must use https or allowed loopback/link-local http"
                .to_owned(),
        ));
    }
    let allowed = match parsed.host() {
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => {
            ip.is_loopback()
                || ip == std::net::Ipv4Addr::new(169, 254, 170, 23)
                || ip == std::net::Ipv4Addr::new(169, 254, 170, 2)
        }
        Some(Host::Ipv6(ip)) => {
            ip.is_loopback() || IpAddr::V6(ip) == "fd00:ec2::23".parse::<IpAddr>().unwrap()
        }
        None => false,
    };
    if !allowed {
        return Err(CryptoError::KmsPermanent(
            "AWS_CONTAINER_CREDENTIALS_FULL_URI http host is not allowed".to_owned(),
        ));
    }
    Ok(())
}

fn extract_host_header(endpoint: &str) -> Result<String, CryptoError> {
    let parsed = Url::parse(endpoint)
        .map_err(|_| CryptoError::KmsPermanent("invalid AWS KMS endpoint URL".to_owned()))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| CryptoError::KmsPermanent("AWS KMS endpoint missing host".to_owned()))?;
    match parsed.port() {
        Some(port) => Ok(format!("{host}:{port}")),
        None => Ok(host.to_owned()),
    }
}

fn metadata_response_to_cached(
    payload: MetadataCredentialsResponse,
) -> Result<CachedAwsCredentials, CryptoError> {
    if payload.access_key_id.is_empty() || payload.secret_access_key.is_empty() {
        return Err(CryptoError::KmsTransient(
            "AWS credentials response missing key material".to_owned(),
        ));
    }
    let expires_at = match payload.expiration.as_deref() {
        Some(exp) => parse_rfc3339_expiry(exp)?,
        None => Instant::now() + Duration::from_secs(5 * 60),
    };
    Ok(CachedAwsCredentials {
        credentials: AwsCredentials {
            access_key_id: payload.access_key_id,
            secret_access_key: Zeroizing::new(payload.secret_access_key),
            session_token: payload.token.filter(|t| !t.is_empty()).map(Zeroizing::new),
        },
        expires_at,
    })
}

fn parse_sts_web_identity_response(body: &str) -> Result<CachedAwsCredentials, CryptoError> {
    let trimmed = body.trim_start();
    if trimmed.starts_with('<') {
        let access_key_id = extract_xml_tag(trimmed, "AccessKeyId").ok_or_else(|| {
            CryptoError::KmsTransient("STS XML response missing AccessKeyId".to_owned())
        })?;
        let secret_access_key = extract_xml_tag(trimmed, "SecretAccessKey").ok_or_else(|| {
            CryptoError::KmsTransient("STS XML response missing SecretAccessKey".to_owned())
        })?;
        let session_token = extract_xml_tag(trimmed, "SessionToken").ok_or_else(|| {
            CryptoError::KmsTransient("STS XML response missing SessionToken".to_owned())
        })?;
        let expiration = extract_xml_tag(trimmed, "Expiration").ok_or_else(|| {
            CryptoError::KmsTransient("STS XML response missing Expiration".to_owned())
        })?;
        let expires_at = parse_rfc3339_expiry(&expiration)?;
        return Ok(CachedAwsCredentials {
            credentials: AwsCredentials {
                access_key_id,
                secret_access_key: Zeroizing::new(secret_access_key),
                session_token: Some(Zeroizing::new(session_token)),
            },
            expires_at,
        });
    }

    let parsed: StsWebIdentityJsonResponse = serde_json::from_str(trimmed).map_err(|_| {
        CryptoError::KmsTransient("invalid STS AssumeRoleWithWebIdentity JSON response".to_owned())
    })?;
    let creds = parsed
        .assume_role_with_web_identity_response
        .assume_role_with_web_identity_result
        .credentials;
    let expires_at = match creds.expiration {
        StsExpiration::EpochSeconds(secs) => expiry_from_unix_secs(secs as i64),
        StsExpiration::Rfc3339(ref s) => parse_rfc3339_expiry(s)?,
    };
    Ok(CachedAwsCredentials {
        credentials: AwsCredentials {
            access_key_id: creds.access_key_id,
            secret_access_key: Zeroizing::new(creds.secret_access_key),
            session_token: Some(Zeroizing::new(creds.session_token)),
        },
        expires_at,
    })
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)?;
    let value = xml[start..start + end].trim();
    if value.is_empty() {
        None
    } else {
        Some(value.to_owned())
    }
}

fn parse_rfc3339_expiry(value: &str) -> Result<Instant, CryptoError> {
    let dt = OffsetDateTime::parse(value.trim(), &Rfc3339).map_err(|_| {
        CryptoError::KmsTransient("invalid AWS credential expiration timestamp".to_owned())
    })?;
    Ok(expiry_from_unix_secs(dt.unix_timestamp()))
}

fn expiry_from_unix_secs(exp_unix: i64) -> Instant {
    let now_unix = OffsetDateTime::now_utc().unix_timestamp();
    let remaining_secs = (exp_unix - now_unix).max(0) as u64;
    let ttl = Duration::from_secs(remaining_secs)
        .min(MAX_CREDENTIAL_TTL)
        .saturating_sub(CREDENTIAL_REFRESH_MARGIN);
    Instant::now().checked_add(ttl).unwrap_or_else(Instant::now)
}

fn parse_aws_error_type(body: &str) -> Option<String> {
    let trimmed = body.trim();
    if trimmed.starts_with('{') {
        if let Ok(parsed) = serde_json::from_str::<AwsJsonError>(trimmed)
            && let Some(raw) = parsed.error_type
        {
            let short = raw.rsplit('#').next().unwrap_or(&raw).trim();
            if is_safe_error_code(short) {
                return Some(short.to_owned());
            }
        }
    } else if trimmed.starts_with('<')
        && let Some(code) = extract_xml_tag(trimmed, "Code")
        && is_safe_error_code(&code)
    {
        return Some(code);
    }
    None
}

fn is_safe_error_code(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= 64
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn is_expired_token_error(status: reqwest::StatusCode, code: Option<&str>) -> bool {
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return true;
    }
    matches!(
        code,
        Some(
            "ExpiredTokenException"
                | "ExpiredToken"
                | "UnrecognizedClientException"
                | "InvalidClientTokenId"
        )
    )
}

fn classify_http_error(
    op: &str,
    status: reqwest::StatusCode,
    aws_error_code: Option<&str>,
) -> CryptoError {
    let msg = match aws_error_code {
        Some(code) => format!("{op} returned HTTP {} ({code})", status.as_u16()),
        None => format!("{op} returned HTTP {}", status.as_u16()),
    };
    let transient_code = matches!(
        aws_error_code,
        Some(
            "ThrottlingException"
                | "Throttling"
                | "KMSInternalException"
                | "DependencyTimeoutException"
                | "ServiceUnavailable"
                | "RequestTimeout"
                | "RequestTimeoutException"
                | "LimitExceededException"
        )
    );
    if status.is_server_error()
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status == reqwest::StatusCode::REQUEST_TIMEOUT
        || transient_code
    {
        CryptoError::KmsTransient(msg)
    } else {
        CryptoError::KmsPermanent(msg)
    }
}

fn format_amz_date(dt: OffsetDateTime) -> String {
    format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        dt.year(),
        dt.month() as u8,
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second(),
    )
}

fn sign_kms_request(
    creds: &AwsCredentials,
    region: &str,
    host: &str,
    amz_target: &str,
    amz_date: &str,
    body: &[u8],
) -> Zeroizing<String> {
    let date_stamp = &amz_date[..8];
    let payload_hash = hex::encode(Sha256::digest(body));

    let (canonical_headers, signed_headers) = match &creds.session_token {
        Some(token) => (
            format!(
                "content-type:{AWS_KMS_CONTENT_TYPE}\nhost:{host}\nx-amz-date:{amz_date}\nx-amz-security-token:{}\nx-amz-target:{amz_target}\n",
                token.as_str()
            ),
            "content-type;host;x-amz-date;x-amz-security-token;x-amz-target",
        ),
        None => (
            format!(
                "content-type:{AWS_KMS_CONTENT_TYPE}\nhost:{host}\nx-amz-date:{amz_date}\nx-amz-target:{amz_target}\n"
            ),
            "content-type;host;x-amz-date;x-amz-target",
        ),
    };

    let canonical_request =
        format!("POST\n/\n\n{canonical_headers}\n{signed_headers}\n{payload_hash}");
    let canonical_request_hash = hex::encode(Sha256::digest(canonical_request.as_bytes()));
    let credential_scope = format!("{date_stamp}/{region}/{AWS_KMS_SERVICE}/aws4_request");
    let string_to_sign =
        format!("AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{canonical_request_hash}");

    let mut initial_key = Zeroizing::new(Vec::with_capacity(4 + creds.secret_access_key.len()));
    initial_key.extend_from_slice(b"AWS4");
    initial_key.extend_from_slice(creds.secret_access_key.as_bytes());

    let k_date = hmac_sha256(&initial_key, date_stamp.as_bytes());
    let k_region = hmac_sha256(&*k_date, region.as_bytes());
    let k_service = hmac_sha256(&*k_region, AWS_KMS_SERVICE.as_bytes());
    let k_signing = hmac_sha256(&*k_service, b"aws4_request");
    let signature = hex::encode(*hmac_sha256(&*k_signing, string_to_sign.as_bytes()));

    Zeroizing::new(format!(
        "AWS4-HMAC-SHA256 Credential={}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}",
        creds.access_key_id
    ))
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Zeroizing<[u8; 32]> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts keys of any length");
    mac.update(data);
    let result = mac.finalize().into_bytes();
    let mut out = Zeroizing::new([0u8; 32]);
    out.copy_from_slice(&result);
    out
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use axum::{
        Json, Router,
        extract::State,
        http::{HeaderMap, StatusCode},
        routing::{get, post, put},
    };
    use serde_json::{Value, json};
    use tokio::net::TcpListener;

    use super::*;
    use crate::SecretCipher;

    const TEST_KEY_ARN: &str =
        "arn:aws:kms:us-east-1:123456789012:key/1234abcd-12ab-34cd-56ef-1234567890ab";

    #[test]
    fn validates_aws_kms_key_arns() {
        for valid in [
            TEST_KEY_ARN,
            "arn:aws:kms:eu-central-1:123456789012:key/mrk-1234abcd12ab34cd56ef1234567890ab",
            "arn:aws-us-gov:kms:us-gov-west-1:012345678901:key/abcd_1234-ef56",
            "arn:aws-cn:kms:cn-north-1:123456789012:key/1234abcd-12ab-34cd-56ef-1234567890ab",
        ] {
            assert_eq!(validate_aws_kms_key_arn(valid).unwrap(), valid);
        }

        for bad in [
            "",
            "arn:aws:kms:us-east-1:123456789012:alias/my-key",
            "arn:aws:kms:us-east-1:12345:key/1234abcd",
            "arn:aws:kms:us-east-1:12345678901a:key/1234abcd",
            "arn:aws-bogus:kms:us-east-1:123456789012:key/1234abcd",
            "arn:aws:s3:us-east-1:123456789012:key/1234abcd",
            "arn:aws:kms:US-EAST-1:123456789012:key/1234abcd",
            "arn:aws:kms:us--east-1:123456789012:key/1234abcd",
            "arn:aws:kms:us-east-1:123456789012:key/",
            "arn:aws:kms:us-east-1:123456789012:key/..",
            "arn:aws:kms:us-east-1:123456789012:key/foo/bar",
            "arn:aws:kms:us-east-1:123456789012:key/foo?bar=1",
        ] {
            assert!(
                validate_aws_kms_key_arn(bad).is_err(),
                "should reject {bad:?}"
            );
        }
    }

    #[test]
    fn builds_partition_endpoints() {
        let std = parse_aws_kms_key_arn(TEST_KEY_ARN).unwrap();
        assert_eq!(std.kms_endpoint(), "https://kms.us-east-1.amazonaws.com");
        assert_eq!(std.sts_endpoint(), "https://sts.us-east-1.amazonaws.com");

        let cn = parse_aws_kms_key_arn(
            "arn:aws-cn:kms:cn-north-1:123456789012:key/1234abcd-12ab-34cd-56ef-1234567890ab",
        )
        .unwrap();
        assert_eq!(cn.kms_endpoint(), "https://kms.cn-north-1.amazonaws.com.cn");
        assert_eq!(cn.sts_endpoint(), "https://sts.cn-north-1.amazonaws.com.cn");
    }

    #[test]
    fn validates_container_credentials_uris() {
        for ok in [
            "http://169.254.170.23/v1/credentials",
            "http://169.254.170.2/v2/credentials/abc",
            "http://[fd00:ec2::23]/v1/credentials",
            "http://127.0.0.1:8080/creds",
            "http://localhost:8080/creds",
            "https://creds.example.com/v1/credentials",
        ] {
            assert!(
                validate_container_credentials_uri(ok).is_ok(),
                "should allow {ok}"
            );
        }

        for bad in [
            "http://169.254.169.254/latest/meta-data",
            "http://evil.example.com/creds",
            "file:///etc/passwd",
        ] {
            assert!(
                validate_container_credentials_uri(bad).is_err(),
                "should reject {bad}"
            );
        }
    }

    #[test]
    fn classifies_transient_vs_permanent_errors() {
        assert!(matches!(
            classify_http_error(
                "KMS Encrypt",
                reqwest::StatusCode::BAD_REQUEST,
                Some("ThrottlingException")
            ),
            CryptoError::KmsTransient(_)
        ));
        assert!(matches!(
            classify_http_error("KMS Encrypt", reqwest::StatusCode::TOO_MANY_REQUESTS, None),
            CryptoError::KmsTransient(_)
        ));
        assert!(matches!(
            classify_http_error(
                "KMS Encrypt",
                reqwest::StatusCode::SERVICE_UNAVAILABLE,
                None
            ),
            CryptoError::KmsTransient(_)
        ));
        assert!(matches!(
            classify_http_error(
                "KMS Encrypt",
                reqwest::StatusCode::BAD_REQUEST,
                Some("AccessDeniedException")
            ),
            CryptoError::KmsPermanent(_)
        ));
        assert!(matches!(
            classify_http_error(
                "KMS Decrypt",
                reqwest::StatusCode::BAD_REQUEST,
                Some("InvalidCiphertextException")
            ),
            CryptoError::KmsPermanent(_)
        ));
    }

    #[test]
    fn signs_kms_request_deterministically_with_sigv4() {
        let creds = AwsCredentials {
            access_key_id: "AKIAIOSFODNN7EXAMPLE".to_owned(),
            secret_access_key: Zeroizing::new(
                "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_owned(),
            ),
            session_token: None,
        };
        let auth = sign_kms_request(
            &creds,
            "us-east-1",
            "kms.us-east-1.amazonaws.com",
            AWS_KMS_ENCRYPT_TARGET,
            "20261230T060000Z",
            br#"{"KeyId":"arn:aws:kms:us-east-1:123456789012:key/test","Plaintext":"AAAA"}"#,
        );
        assert!(auth.starts_with(
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20261230/us-east-1/kms/aws4_request, SignedHeaders=content-type;host;x-amz-date;x-amz-target, Signature="
        ));
        // Signature must be 64 lowercase hex characters.
        let sig = auth.rsplit("Signature=").next().unwrap();
        assert_eq!(sig.len(), 64);
        assert!(sig.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));

        // Including a session token adds x-amz-security-token to SignedHeaders and changes the signature.
        let creds_with_token = AwsCredentials {
            session_token: Some(Zeroizing::new("FwoGZXIvYXdzEXAMPLE".to_owned())),
            ..creds
        };
        let auth_with_token = sign_kms_request(
            &creds_with_token,
            "us-east-1",
            "kms.us-east-1.amazonaws.com",
            AWS_KMS_ENCRYPT_TARGET,
            "20261230T060000Z",
            br#"{"KeyId":"arn:aws:kms:us-east-1:123456789012:key/test","Plaintext":"AAAA"}"#,
        );
        assert!(auth_with_token.contains(
            "SignedHeaders=content-type;host;x-amz-date;x-amz-security-token;x-amz-target"
        ));
        assert_ne!(auth.as_str(), auth_with_token.as_str());
    }

    async fn spawn_mock_server(app: Router) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}")
    }

    #[derive(Clone, Default)]
    struct MockKmsState {
        encrypt_calls: Arc<AtomicUsize>,
        fail_first_encrypt_transient: bool,
        require_session_token: Option<String>,
        reject_first_token_expired: Arc<AtomicUsize>,
    }

    async fn mock_kms_handler(
        State(state): State<MockKmsState>,
        headers: HeaderMap,
        raw_body: String,
    ) -> (StatusCode, Json<Value>) {
        assert_eq!(
            headers.get("content-type").and_then(|v| v.to_str().ok()),
            Some(AWS_KMS_CONTENT_TYPE)
        );
        let body: Value = serde_json::from_str(&raw_body).unwrap();
        let target = headers
            .get("x-amz-target")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let auth = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if !auth.starts_with("AWS4-HMAC-SHA256 ") {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({"__type": "MissingAuthenticationTokenException"})),
            );
        }
        if state.reject_first_token_expired.load(Ordering::SeqCst) > 0
            && state
                .reject_first_token_expired
                .fetch_sub(1, Ordering::SeqCst)
                > 0
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"__type": "ExpiredTokenException"})),
            );
        }
        if let Some(expected_tok) = &state.require_session_token {
            let actual = headers
                .get("x-amz-security-token")
                .and_then(|v| v.to_str().ok());
            if actual != Some(expected_tok.as_str()) {
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({"__type": "UnrecognizedClientException"})),
                );
            }
        }

        let key_id = body["KeyId"].as_str().unwrap_or("");
        if key_id != TEST_KEY_ARN {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"__type": "NotFoundException"})),
            );
        }

        let aad = body["EncryptionContext"][ENCRYPTION_CONTEXT_AAD_KEY]
            .as_str()
            .unwrap_or("");

        match target {
            AWS_KMS_ENCRYPT_TARGET => {
                let call = state.encrypt_calls.fetch_add(1, Ordering::SeqCst);
                if state.fail_first_encrypt_transient && call == 0 {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"__type": "ThrottlingException"})),
                    );
                }
                let pt = STANDARD
                    .decode(body["Plaintext"].as_str().unwrap())
                    .unwrap();
                let mut blob = Vec::new();
                blob.extend_from_slice(aad.as_bytes());
                blob.push(b'|');
                blob.extend(pt.iter().map(|b| b ^ 0xA5));
                (
                    StatusCode::OK,
                    Json(json!({
                        "CiphertextBlob": STANDARD.encode(&blob),
                        "KeyId": TEST_KEY_ARN,
                    })),
                )
            }
            AWS_KMS_DECRYPT_TARGET => {
                let blob = STANDARD
                    .decode(body["CiphertextBlob"].as_str().unwrap())
                    .unwrap();
                let Some(sep) = blob.iter().position(|b| *b == b'|') else {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"__type": "InvalidCiphertextException"})),
                    );
                };
                if &blob[..sep] != aad.as_bytes() {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"__type": "InvalidCiphertextException"})),
                    );
                }
                let pt: Vec<u8> = blob[sep + 1..].iter().map(|b| b ^ 0xA5).collect();
                (
                    StatusCode::OK,
                    Json(json!({
                        "Plaintext": STANDARD.encode(&pt),
                        "KeyId": TEST_KEY_ARN,
                    })),
                )
            }
            _ => (
                StatusCode::BAD_REQUEST,
                Json(json!({"__type": "UnknownOperationException"})),
            ),
        }
    }

    #[tokio::test]
    async fn wrap_unwrap_and_secret_cipher_round_trip_with_transient_retry() {
        let state = MockKmsState {
            fail_first_encrypt_transient: true,
            ..Default::default()
        };
        let app = Router::new()
            .route("/", post(mock_kms_handler))
            .with_state(state.clone());
        let endpoint = spawn_mock_server(app).await;

        let provider = Arc::new(
            AwsKmsKekProvider::with_config(
                parse_aws_kms_key_arn(TEST_KEY_ARN).unwrap(),
                Some(endpoint),
                CredentialSource::Static(AwsCredentials {
                    access_key_id: "AKIA_TEST".to_owned(),
                    secret_access_key: Zeroizing::new("secret_test".to_owned()),
                    session_token: None,
                }),
                false,
            )
            .unwrap(),
        );

        provider.verify_auth().await.unwrap();

        let dek = [0x42u8; 32];
        let wrapped = provider.wrap(&dek, b"centaur-dek:v2").await.unwrap();
        // First encrypt call returned ThrottlingException and was retried.
        assert_eq!(state.encrypt_calls.load(Ordering::SeqCst), 2);

        let unwrapped = provider.unwrap(&wrapped, b"centaur-dek:v2").await.unwrap();
        assert_eq!(&*unwrapped, &dek);

        // Wrong AAD must fail with KmsPermanent (InvalidCiphertextException).
        let wrong_aad = provider.unwrap(&wrapped, b"wrong-aad").await;
        assert!(matches!(wrong_aad, Err(CryptoError::KmsPermanent(_))));

        // Full SecretCipher v2.kms.* round-trip.
        let cipher = SecretCipher::new(Some(provider), None, true).unwrap();
        let ct = cipher.encrypt("super-secret-value").await.unwrap();
        assert!(ct.starts_with("v2.kms."));
        assert_eq!(cipher.decrypt(&ct).await.unwrap(), "super-secret-value");
    }

    #[tokio::test]
    async fn container_credentials_and_expired_token_refresh() {
        let cred_fetches = Arc::new(AtomicUsize::new(0));
        let cred_fetches_clone = cred_fetches.clone();
        let kms_state = MockKmsState {
            require_session_token: Some("pod-token-2".to_owned()),
            reject_first_token_expired: Arc::new(AtomicUsize::new(1)),
            ..Default::default()
        };

        let app = Router::new()
            .route("/", post(mock_kms_handler))
            .with_state(kms_state)
            .route(
                "/v1/credentials",
                get(move |headers: HeaderMap| {
                    let fetches = cred_fetches_clone.clone();
                    async move {
                        assert_eq!(
                            headers.get("authorization").and_then(|v| v.to_str().ok()),
                            Some("pod-auth-secret")
                        );
                        let n = fetches.fetch_add(1, Ordering::SeqCst) + 1;
                        Json(json!({
                            "AccessKeyId": format!("ASIA_POD_{n}"),
                            "SecretAccessKey": "pod-secret",
                            "Token": format!("pod-token-{n}"),
                            "Expiration": "2099-01-01T00:00:00Z"
                        }))
                    }
                }),
            );
        let endpoint = spawn_mock_server(app).await;

        let token_file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(token_file.path(), "pod-auth-secret\n").unwrap();

        let provider = AwsKmsKekProvider::with_config(
            parse_aws_kms_key_arn(TEST_KEY_ARN).unwrap(),
            Some(endpoint.clone()),
            CredentialSource::Container {
                uri: format!("{endpoint}/v1/credentials"),
                auth_token_file: Some(token_file.path().to_path_buf()),
                auth_token: None,
            },
            false,
        )
        .unwrap();

        let dek = [0x11u8; 32];
        let wrapped = provider.wrap(&dek, b"centaur-dek:v2").await.unwrap();
        let unwrapped = provider.unwrap(&wrapped, b"centaur-dek:v2").await.unwrap();
        assert_eq!(&*unwrapped, &dek);
        // Initial fetch + refresh after ExpiredTokenException.
        assert_eq!(cred_fetches.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn web_identity_irsa_credentials_json_and_xml() {
        let app = Router::new()
            .route(
                "/sts-json",
                post(|body: String| async move {
                    assert!(body.contains("Action=AssumeRoleWithWebIdentity"));
                    assert!(body.contains("WebIdentityToken=jwt-token-123"));
                    Json(json!({
                        "AssumeRoleWithWebIdentityResponse": {
                            "AssumeRoleWithWebIdentityResult": {
                                "Credentials": {
                                    "AccessKeyId": "ASIA_IRSA",
                                    "SecretAccessKey": "irsa-secret",
                                    "SessionToken": "irsa-session-token",
                                    "Expiration": 4070908800_i64
                                }
                            }
                        }
                    }))
                }),
            )
            .route(
                "/sts-xml",
                post(|| async {
                    "<AssumeRoleWithWebIdentityResponse><AssumeRoleWithWebIdentityResult><Credentials>                     <AccessKeyId>ASIA_XML</AccessKeyId>                     <SecretAccessKey>xml-secret</SecretAccessKey>                     <SessionToken>xml-token</SessionToken>                     <Expiration>2099-01-01T00:00:00Z</Expiration>                     </Credentials></AssumeRoleWithWebIdentityResult></AssumeRoleWithWebIdentityResponse>"
                }),
            );
        let endpoint = spawn_mock_server(app).await;

        let jwt_file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(jwt_file.path(), "jwt-token-123\n").unwrap();

        for path in ["/sts-json", "/sts-xml"] {
            let provider = AwsKmsKekProvider::with_config(
                parse_aws_kms_key_arn(TEST_KEY_ARN).unwrap(),
                Some(endpoint.clone()),
                CredentialSource::WebIdentity {
                    role_arn: "arn:aws:iam::123456789012:role/centaur-kms".to_owned(),
                    token_file: jwt_file.path().to_path_buf(),
                    session_name: "centaur-test".to_owned(),
                    sts_endpoint: format!("{endpoint}{path}"),
                },
                false,
            )
            .unwrap();
            provider.verify_auth().await.unwrap();
        }
    }

    #[tokio::test]
    async fn imdsv2_credentials_flow() {
        let app = Router::new()
            .route(
                "/latest/api/token",
                put(|headers: HeaderMap| async move {
                    assert!(headers.contains_key("x-aws-ec2-metadata-token-ttl-seconds"));
                    "imds-session-token"
                }),
            )
            .route(
                "/latest/meta-data/iam/security-credentials/",
                get(|headers: HeaderMap| async move {
                    assert_eq!(
                        headers
                            .get("x-aws-ec2-metadata-token")
                            .and_then(|v| v.to_str().ok()),
                        Some("imds-session-token")
                    );
                    "centaur-node-role\n"
                }),
            )
            .route(
                "/latest/meta-data/iam/security-credentials/centaur-node-role",
                get(|headers: HeaderMap| async move {
                    assert_eq!(
                        headers
                            .get("x-aws-ec2-metadata-token")
                            .and_then(|v| v.to_str().ok()),
                        Some("imds-session-token")
                    );
                    Json(json!({
                        "AccessKeyId": "ASIA_IMDS",
                        "SecretAccessKey": "imds-secret",
                        "Token": "imds-tok",
                        "Expiration": "2099-01-01T00:00:00Z"
                    }))
                }),
            );
        let endpoint = spawn_mock_server(app).await;

        let provider = AwsKmsKekProvider::with_config(
            parse_aws_kms_key_arn(TEST_KEY_ARN).unwrap(),
            Some(endpoint.clone()),
            CredentialSource::Imds { base_url: endpoint },
            false,
        )
        .unwrap();
        provider.verify_auth().await.unwrap();
    }
}
