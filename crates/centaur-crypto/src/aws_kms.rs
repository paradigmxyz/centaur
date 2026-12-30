use std::{fmt, time::Duration};

use async_trait::async_trait;
use aws_config::{
    BehaviorVersion, Region, ecs::EcsCredentialsProvider,
    environment::credentials::EnvironmentVariableCredentialsProvider,
    meta::credentials::CredentialsProviderChain, provider_config::ProviderConfig,
    timeout::TimeoutConfig, web_identity_token::WebIdentityTokenCredentialsProvider,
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

/// Validates an AWS KMS key ARN:
/// `arn:<partition>:kms:<region>:<account-id>:key/<key-id>`.
pub fn validate_aws_kms_key_arn(arn: &str) -> Result<String, CryptoError> {
    parse_aws_kms_key_arn(arn).map(|(arn, _)| arn)
}

fn parse_aws_kms_key_arn(arn: &str) -> Result<(String, String), CryptoError> {
    let trimmed = arn.trim();
    let parts: Vec<&str> = trimmed.split(':').collect();
    let invalid = || {
        CryptoError::KmsPermanent(
            "invalid AWS KMS key ARN; expected arn:<partition>:kms:<region>:<account-id>:key/<key-id>"
                .to_owned(),
        )
    };
    if parts.len() != 6
        || parts[0] != "arn"
        || !matches!(parts[1], "aws" | "aws-cn" | "aws-us-gov")
        || parts[2] != "kms"
        || !is_valid_aws_region(parts[3])
        || parts[4].len() != 12
        || !parts[4].bytes().all(|b| b.is_ascii_digit())
    {
        return Err(invalid());
    }
    let Some(key_id) = parts[5].strip_prefix("key/") else {
        return Err(invalid());
    };
    if key_id.is_empty()
        || matches!(key_id, "." | "..")
        || !key_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(invalid());
    }
    Ok((trimmed.to_owned(), parts[3].to_owned()))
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

struct AwsKmsRuntime {
    client: Client,
    credentials_provider: SharedCredentialsProvider,
}

/// AWS KMS KEK provider backed by `aws-sdk-kms`.
///
/// Resolves credentials from environment variables, IRSA
/// (`AWS_ROLE_ARN` + `AWS_WEB_IDENTITY_TOKEN_FILE`), or EKS Pod Identity /
/// ECS container credentials (`AWS_CONTAINER_CREDENTIALS_FULL_URI`). EC2 IMDS
/// is excluded so pods cannot silently fall back to node instance-profile roles.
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
        let (key_arn, region) = parse_aws_kms_key_arn(key_arn.as_ref())?;
        Ok(Self {
            key_arn,
            region,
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

fn classify_sdk_error<E: ProvideErrorMetadata, R>(op: &str, err: &SdkError<E, R>) -> CryptoError {
    match err {
        SdkError::TimeoutError(_) | SdkError::DispatchFailure(_) | SdkError::ResponseError(_) => {
            CryptoError::KmsTransient(format!("{op} request failed"))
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
        _ => CryptoError::KmsPermanent(format!("{op} request construction failed")),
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
    use serde_json::{Value, json};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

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
            "arn:aws-bogus:kms:us-east-1:123456789012:key/1234abcd",
            "arn:aws:s3:us-east-1:123456789012:key/1234abcd",
            "arn:aws:kms:us--east-1:123456789012:key/1234abcd",
            "arn:aws:kms:1us-east-1:123456789012:key/1234abcd",
            "arn:aws:kms:us-east-:123456789012:key/1234abcd",
            "arn:aws:kms:us-east-1:123456789012:key/",
            "arn:aws:kms:us-east-1:123456789012:key/..",
            "arn:aws:kms:us-east-1:123456789012:key/foo/bar",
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
        assert!(!is_transient_kms_code(Some("AccessDeniedException")));
        assert!(!is_transient_kms_code(Some("InvalidCiphertextException")));
    }

    async fn spawn_mock_kms(encrypt_calls: Arc<AtomicUsize>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let calls = encrypt_calls.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16 * 1024];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let Some((head, body_str)) = req.split_once("\r\n\r\n") else {
                        return;
                    };
                    let target = head
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("x-amz-target").then(|| v.trim())
                        })
                        .unwrap_or("");
                    let body: Value = serde_json::from_str(body_str).unwrap_or_default();
                    let aad = body["EncryptionContext"][ENCRYPTION_CONTEXT_AAD_KEY]
                        .as_str()
                        .unwrap_or("");

                    let (status, resp) = match target {
                        "TrentService.Encrypt" => {
                            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                                ("400 Bad Request", json!({"__type": "ThrottlingException"}))
                            } else {
                                let pt = STANDARD
                                    .decode(body["Plaintext"].as_str().unwrap())
                                    .unwrap();
                                let mut blob = format!("{aad}|").into_bytes();
                                blob.extend(pt.iter().map(|b| b ^ 0xA5));
                                (
                                    "200 OK",
                                    json!({"CiphertextBlob": STANDARD.encode(blob), "KeyId": TEST_KEY_ARN}),
                                )
                            }
                        }
                        "TrentService.Decrypt" => {
                            let blob = STANDARD
                                .decode(body["CiphertextBlob"].as_str().unwrap())
                                .unwrap();
                            match blob.iter().position(|&b| b == b'|') {
                                Some(sep) if &blob[..sep] == aad.as_bytes() => {
                                    let pt: Vec<u8> =
                                        blob[sep + 1..].iter().map(|b| b ^ 0xA5).collect();
                                    (
                                        "200 OK",
                                        json!({"Plaintext": STANDARD.encode(pt), "KeyId": TEST_KEY_ARN}),
                                    )
                                }
                                _ => (
                                    "400 Bad Request",
                                    json!({"__type": "InvalidCiphertextException"}),
                                ),
                            }
                        }
                        _ => (
                            "400 Bad Request",
                            json!({"__type": "UnknownOperationException"}),
                        ),
                    };
                    let json_body = resp.to_string();
                    let raw = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: application/x-amz-json-1.1\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{json_body}",
                        json_body.len()
                    );
                    let _ = sock.write_all(raw.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn wrap_unwrap_and_secret_cipher_round_trip_with_sdk_retry() {
        let encrypt_calls = Arc::new(AtomicUsize::new(0));
        let endpoint = spawn_mock_kms(encrypt_calls.clone()).await;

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
        let provider = Arc::new(provider);

        provider.verify_auth().await.unwrap();

        let dek = [0x42u8; 32];
        let wrapped = provider.wrap(&dek, b"centaur-dek:v2").await.unwrap();
        assert_eq!(encrypt_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            &*provider.unwrap(&wrapped, b"centaur-dek:v2").await.unwrap(),
            &dek
        );
        assert!(matches!(
            provider.unwrap(&wrapped, b"wrong-aad").await,
            Err(CryptoError::KmsPermanent(_))
        ));

        let cipher = SecretCipher::new(Some(provider), None, true).unwrap();
        let ct = cipher.encrypt("super-secret-value").await.unwrap();
        assert!(ct.starts_with("v2.kms."));
        assert_eq!(cipher.decrypt(&ct).await.unwrap(), "super-secret-value");
    }
}
