use std::{
    fmt,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::sync::Mutex;
use zeroize::Zeroizing;

use crate::{CryptoError, KekProvider};

const KMS_API_BASE_URL: &str = "https://cloudkms.googleapis.com";
const METADATA_TOKEN_URL: &str =
    "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token";
const TOKEN_REFRESH_MARGIN: Duration = Duration::from_secs(60);
const KMS_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const KMS_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const KMS_TRANSIENT_RETRY_DELAY: Duration = Duration::from_millis(200);

/// Validates a GCP Cloud KMS CryptoKey resource path:
/// `projects/<p>/locations/<l>/keyRings/<r>/cryptoKeys/<k>`.
pub fn validate_gcp_kms_key_name(name: &str) -> Result<String, CryptoError> {
    let trimmed = name.trim();
    let parts: Vec<&str> = trimmed.split('/').collect();
    if parts.len() != 8
        || parts[0] != "projects"
        || parts[2] != "locations"
        || parts[4] != "keyRings"
        || parts[6] != "cryptoKeys"
        || [parts[1], parts[3], parts[5], parts[7]].iter().any(|seg| {
            seg.is_empty()
                || *seg == "."
                || *seg == ".."
                || !seg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        })
    {
        return Err(CryptoError::KmsPermanent(
            "invalid GCP KMS key resource name; expected projects/<p>/locations/<l>/keyRings/<r>/cryptoKeys/<k>".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

struct CachedBearerToken {
    token: Zeroizing<String>,
    expires_at: Instant,
}

/// Google Cloud KMS / Cloud HSM KEK provider authenticating via GKE Workload
/// Identity (metadata server).
pub struct GcpKmsKekProvider {
    kms_client: reqwest::Client,
    metadata_client: reqwest::Client,
    key_resource_name: String,
    token_cache: Mutex<Option<CachedBearerToken>>,
}

impl fmt::Debug for GcpKmsKekProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GcpKmsKekProvider")
            .field("key_resource_name", &self.key_resource_name)
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
struct MetadataTokenResponse {
    access_token: String,
    expires_in: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct KmsEncryptRequest {
    plaintext: String,
    additional_authenticated_data: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct KmsEncryptResponse {
    ciphertext: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct KmsDecryptRequest {
    ciphertext: String,
    additional_authenticated_data: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct KmsDecryptResponse {
    plaintext: String,
}

impl GcpKmsKekProvider {
    pub fn new(key_resource_name: impl AsRef<str>) -> Result<Self, CryptoError> {
        let key_resource_name = validate_gcp_kms_key_name(key_resource_name.as_ref())?;
        let kms_client = reqwest::Client::builder()
            .https_only(true)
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
            key_resource_name,
            token_cache: Mutex::new(None),
        })
    }

    async fn bearer_token(&self, force_refresh: bool) -> Result<Zeroizing<String>, CryptoError> {
        let mut guard = self.token_cache.lock().await;
        if !force_refresh
            && let Some(cached) = guard.as_ref()
            && cached.expires_at > Instant::now()
        {
            return Ok(cached.token.clone());
        }
        let response = self
            .metadata_client
            .get(METADATA_TOKEN_URL)
            .header("Metadata-Flavor", "Google")
            .send()
            .await
            .map_err(|_| CryptoError::KmsTransient("metadata token request failed".to_owned()))?;
        if !response.status().is_success() {
            return Err(classify_http_error("metadata token", response.status()));
        }
        let payload: MetadataTokenResponse = response
            .json()
            .await
            .map_err(|_| CryptoError::KmsTransient("invalid metadata token response".to_owned()))?;
        let ttl = Duration::from_secs(payload.expires_in.min(24 * 60 * 60))
            .saturating_sub(TOKEN_REFRESH_MARGIN);
        let expires_at = Instant::now().checked_add(ttl).unwrap_or_else(Instant::now);
        let token = Zeroizing::new(payload.access_token);
        *guard = Some(CachedBearerToken {
            token: token.clone(),
            expires_at,
        });
        Ok(token)
    }

    async fn kms_post<Req: Serialize, Res: DeserializeOwned>(
        &self,
        op: &str,
        body: &Req,
    ) -> Result<Res, CryptoError> {
        let url = format!("{KMS_API_BASE_URL}/v1/{}:{op}", self.key_resource_name);
        let mut refreshed_token = false;
        let mut retried_transient = false;

        loop {
            let token = self.bearer_token(refreshed_token).await?;
            let response = match self
                .kms_client
                .post(&url)
                .bearer_auth(&*token)
                .json(body)
                .send()
                .await
            {
                Ok(resp) => resp,
                Err(_) if !retried_transient => {
                    retried_transient = true;
                    tokio::time::sleep(KMS_TRANSIENT_RETRY_DELAY).await;
                    continue;
                }
                Err(_) => {
                    return Err(CryptoError::KmsTransient(format!(
                        "KMS {op} request failed"
                    )));
                }
            };

            if response.status() == reqwest::StatusCode::UNAUTHORIZED && !refreshed_token {
                refreshed_token = true;
                *self.token_cache.lock().await = None;
                continue;
            }
            if !response.status().is_success() {
                let err = classify_http_error(&format!("KMS {op}"), response.status());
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
                .map_err(|_| CryptoError::KmsTransient(format!("invalid KMS {op} response")));
        }
    }
}

fn classify_http_error(op: &str, status: reqwest::StatusCode) -> CryptoError {
    let msg = format!("{op} returned HTTP {}", status.as_u16());
    if status.is_server_error()
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status == reqwest::StatusCode::REQUEST_TIMEOUT
    {
        CryptoError::KmsTransient(msg)
    } else {
        CryptoError::KmsPermanent(msg)
    }
}

#[async_trait]
impl KekProvider for GcpKmsKekProvider {
    async fn wrap(&self, plaintext_dek: &[u8], aad: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let parsed: KmsEncryptResponse = self
            .kms_post(
                "encrypt",
                &KmsEncryptRequest {
                    plaintext: STANDARD.encode(plaintext_dek),
                    additional_authenticated_data: STANDARD.encode(aad),
                },
            )
            .await?;
        STANDARD
            .decode(&parsed.ciphertext)
            .map_err(|_| CryptoError::KmsPermanent("invalid KMS ciphertext base64".to_owned()))
    }

    async fn unwrap(
        &self,
        wrapped_dek: &[u8],
        aad: &[u8],
    ) -> Result<Zeroizing<[u8; 32]>, CryptoError> {
        let parsed: KmsDecryptResponse = self
            .kms_post(
                "decrypt",
                &KmsDecryptRequest {
                    ciphertext: STANDARD.encode(wrapped_dek),
                    additional_authenticated_data: STANDARD.encode(aad),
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
        let _ = self.bearer_token(false).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_gcp_kms_key_resource_names() {
        let valid = "projects/my-proj/locations/us-central1/keyRings/ring_1/cryptoKeys/db-key.1";
        assert_eq!(validate_gcp_kms_key_name(valid).unwrap(), valid);

        for bad in [
            "",
            "/projects/p/locations/l/keyRings/r/cryptoKeys/k",
            "projects/p/locations/l/keyRings/r/cryptoKeys/..",
            "projects/p/locations/l/keyRings/./cryptoKeys/k",
            "projects/p/locations/l/keyRings/r/cryptoKeys/k/cryptoKeyVersions/1",
            "projects/p/locations/l/keyRings/r/cryptoKeys/k?foo=bar",
        ] {
            assert!(
                validate_gcp_kms_key_name(bad).is_err(),
                "should reject {bad:?}"
            );
        }
    }

    #[test]
    fn classifies_transient_vs_permanent_http_errors() {
        assert!(matches!(
            classify_http_error("KMS encrypt", reqwest::StatusCode::TOO_MANY_REQUESTS),
            CryptoError::KmsTransient(_)
        ));
        assert!(matches!(
            classify_http_error("KMS encrypt", reqwest::StatusCode::SERVICE_UNAVAILABLE),
            CryptoError::KmsTransient(_)
        ));
        assert!(matches!(
            classify_http_error("KMS encrypt", reqwest::StatusCode::FORBIDDEN),
            CryptoError::KmsPermanent(_)
        ));
        assert!(matches!(
            classify_http_error("KMS decrypt", reqwest::StatusCode::BAD_REQUEST),
            CryptoError::KmsPermanent(_)
        ));
    }
}
