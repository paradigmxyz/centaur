use std::{fmt, time::Duration};

use async_trait::async_trait;
use aws_config::{
    BehaviorVersion, Region, ecs::EcsCredentialsProvider,
    environment::credentials::EnvironmentVariableCredentialsProvider,
    meta::credentials::CredentialsProviderChain, profile::ProfileFileCredentialsProvider,
    provider_config::ProviderConfig, timeout::TimeoutConfig,
    web_identity_token::WebIdentityTokenCredentialsProvider,
};
use aws_sdk_kms::{
    Client,
    config::{ProvideCredentials, SharedCredentialsProvider},
    error::{ProvideErrorMetadata, SdkError},
    primitives::Blob,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use tokio::sync::OnceCell;
use zeroize::Zeroizing;

use crate::{CryptoError, KekProvider};

const ENCRYPTION_CONTEXT_AAD_KEY: &str = "centaur_aad";
const KMS_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const KMS_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedAwsKmsKeyArn {
    arn: String,
    region: String,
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
    if !matches!(parts[1], "aws" | "aws-cn" | "aws-us-gov") {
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

struct AwsKmsRuntime {
    client: Client,
    credentials_provider: SharedCredentialsProvider,
}

/// AWS KMS KEK provider backed by the official AWS SDK (`aws-sdk-kms`).
///
/// Resolves credentials from environment variables, AWS profiles, IRSA
/// (`AWS_ROLE_ARN` + `AWS_WEB_IDENTITY_TOKEN_FILE`), or EKS Pod Identity /
/// ECS container credentials (`AWS_CONTAINER_CREDENTIALS_FULL_URI`). EC2 IMDS
/// is intentionally excluded so pods cannot silently fall back to node IAM
/// instance-profile credentials.
pub struct AwsKmsKekProvider {
    key_arn: String,
    region: String,
    runtime: OnceCell<AwsKmsRuntime>,
}

impl fmt::Debug for AwsKmsKekProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AwsKmsKekProvider")
            .field("key_arn", &self.key_arn)
            .field("region", &self.region)
            .finish_non_exhaustive()
    }
}

impl AwsKmsKekProvider {
    pub fn new(key_arn: impl AsRef<str>) -> Result<Self, CryptoError> {
        let parsed = parse_aws_kms_key_arn(key_arn.as_ref())?;
        Ok(Self {
            key_arn: parsed.arn,
            region: parsed.region,
            runtime: OnceCell::new(),
        })
    }

    async fn runtime(&self) -> Result<&AwsKmsRuntime, CryptoError> {
        self.runtime
            .get_or_try_init(|| async {
                let region = Region::new(self.region.clone());
                let provider_config = ProviderConfig::default().with_region(Some(region.clone()));
                let chain = CredentialsProviderChain::first_try(
                    "Environment",
                    EnvironmentVariableCredentialsProvider::new(),
                )
                .or_else(
                    "Profile",
                    ProfileFileCredentialsProvider::builder()
                        .configure(&provider_config)
                        .build(),
                )
                .or_else(
                    "WebIdentityToken",
                    WebIdentityTokenCredentialsProvider::builder()
                        .configure(&provider_config)
                        .build(),
                )
                .or_else(
                    "EcsContainer",
                    EcsCredentialsProvider::builder()
                        .configure(&provider_config)
                        .build(),
                );

                let timeout_config = TimeoutConfig::builder()
                    .connect_timeout(KMS_CONNECT_TIMEOUT)
                    .operation_attempt_timeout(KMS_REQUEST_TIMEOUT)
                    .build();

                let sdk_config = aws_config::defaults(BehaviorVersion::latest())
                    .region(region)
                    .credentials_provider(chain)
                    .timeout_config(timeout_config)
                    .load()
                    .await;

                let credentials_provider = sdk_config.credentials_provider().ok_or_else(|| {
                    CryptoError::KmsPermanent(
                        "AWS KMS credentials provider is not configured".to_owned(),
                    )
                })?;

                Ok(AwsKmsRuntime {
                    client: Client::new(&sdk_config),
                    credentials_provider,
                })
            })
            .await
    }
}

#[async_trait]
impl KekProvider for AwsKmsKekProvider {
    async fn wrap(&self, plaintext_dek: &[u8], aad: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let rt = self.runtime().await?;
        let mut req = rt
            .client
            .encrypt()
            .key_id(&self.key_arn)
            .plaintext(Blob::new(plaintext_dek));
        if !aad.is_empty() {
            req = req.encryption_context(ENCRYPTION_CONTEXT_AAD_KEY, STANDARD.encode(aad));
        }
        let resp = req
            .send()
            .await
            .map_err(|err| classify_sdk_error("KMS Encrypt", &err))?;
        let blob = resp.ciphertext_blob().ok_or_else(|| {
            CryptoError::KmsPermanent("KMS Encrypt response missing CiphertextBlob".to_owned())
        })?;
        Ok(blob.as_ref().to_vec())
    }

    async fn unwrap(
        &self,
        wrapped_dek: &[u8],
        aad: &[u8],
    ) -> Result<Zeroizing<[u8; 32]>, CryptoError> {
        let rt = self.runtime().await?;
        let mut req = rt
            .client
            .decrypt()
            .key_id(&self.key_arn)
            .ciphertext_blob(Blob::new(wrapped_dek));
        if !aad.is_empty() {
            req = req.encryption_context(ENCRYPTION_CONTEXT_AAD_KEY, STANDARD.encode(aad));
        }
        let resp = req
            .send()
            .await
            .map_err(|err| classify_sdk_error("KMS Decrypt", &err))?;
        let plaintext = Zeroizing::new(
            resp.plaintext
                .ok_or_else(|| {
                    CryptoError::KmsPermanent("KMS Decrypt response missing Plaintext".to_owned())
                })?
                .into_inner(),
        );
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
        let rt = self.runtime().await?;
        rt.credentials_provider
            .provide_credentials()
            .await
            .map_err(|err| {
                CryptoError::KmsPermanent(format!("AWS KMS credentials unavailable: {err}"))
            })?;
        Ok(())
    }
}

fn classify_sdk_error<E, R>(op: &str, err: &SdkError<E, R>) -> CryptoError
where
    E: ProvideErrorMetadata,
{
    match err {
        SdkError::TimeoutError(_) | SdkError::DispatchFailure(_) => {
            CryptoError::KmsTransient(format!("{op} request failed"))
        }
        SdkError::ResponseError(resp_err) => {
            let status = resp_err.raw();
            let _ = status;
            CryptoError::KmsTransient(format!("{op} response error"))
        }
        SdkError::ServiceError(service_err) => {
            let code = service_err.err().code();
            let msg = match code {
                Some(code) => format!("{op} failed ({code})"),
                None => format!("{op} service error"),
            };
            if is_transient_kms_code(code) {
                CryptoError::KmsTransient(msg)
            } else {
                CryptoError::KmsPermanent(msg)
            }
        }
        SdkError::ConstructionFailure(_) | _ => {
            CryptoError::KmsPermanent(format!("{op} request construction failed"))
        }
    }
}

fn is_transient_kms_code(code: Option<&str>) -> bool {
    matches!(
        code,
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
    )
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use aws_sdk_kms::config::{Credentials, retry::RetryConfig};
    use axum::{
        Json, Router,
        extract::State,
        http::{HeaderMap, StatusCode},
        routing::post,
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
            "arn:aws:kms:1us-east-1:123456789012:key/1234abcd",
            "arn:aws:kms:us-east-:123456789012:key/1234abcd",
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
    fn classifies_transient_vs_permanent_codes() {
        assert!(is_transient_kms_code(Some("ThrottlingException")));
        assert!(is_transient_kms_code(Some("KMSInternalException")));
        assert!(is_transient_kms_code(Some("DependencyTimeoutException")));
        assert!(!is_transient_kms_code(Some("AccessDeniedException")));
        assert!(!is_transient_kms_code(Some("InvalidCiphertextException")));
        assert!(!is_transient_kms_code(None));
    }

    #[derive(Clone, Default)]
    struct MockKmsState {
        encrypt_calls: Arc<AtomicUsize>,
        fail_first_encrypt_transient: bool,
    }

    async fn mock_kms_handler(
        State(state): State<MockKmsState>,
        headers: HeaderMap,
        raw_body: String,
    ) -> (StatusCode, Json<Value>) {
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
        if body["KeyId"].as_str() != Some(TEST_KEY_ARN) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"__type": "NotFoundException"})),
            );
        }
        let aad = body["EncryptionContext"][ENCRYPTION_CONTEXT_AAD_KEY]
            .as_str()
            .unwrap_or("");

        match target {
            "TrentService.Encrypt" => {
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
            "TrentService.Decrypt" => {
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

    async fn provider_with_mock(endpoint: String) -> Arc<AwsKmsKekProvider> {
        let creds = SharedCredentialsProvider::new(Credentials::for_tests());
        let kms_config = aws_sdk_kms::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new("us-east-1"))
            .endpoint_url(endpoint)
            .credentials_provider(creds.clone())
            .retry_config(RetryConfig::standard().with_max_attempts(3))
            .build();
        let provider = AwsKmsKekProvider::new(TEST_KEY_ARN).unwrap();
        let _ = provider.runtime.set(AwsKmsRuntime {
            client: Client::from_conf(kms_config),
            credentials_provider: creds,
        });
        Arc::new(provider)
    }

    #[tokio::test]
    async fn wrap_unwrap_and_secret_cipher_round_trip_with_sdk_retry() {
        let state = MockKmsState {
            fail_first_encrypt_transient: true,
            ..Default::default()
        };
        let app = Router::new()
            .route("/", post(mock_kms_handler))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let provider = provider_with_mock(format!("http://{addr}")).await;
        provider.verify_auth().await.unwrap();

        let dek = [0x42u8; 32];
        let wrapped = provider.wrap(&dek, b"centaur-dek:v2").await.unwrap();
        // First encrypt call returned ThrottlingException and the SDK retried it.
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
}
