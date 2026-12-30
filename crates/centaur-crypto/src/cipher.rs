use std::{
    collections::HashMap,
    fmt,
    sync::Arc,
    time::{Duration, Instant},
};

use active_record_encryption::ActiveRecordEncryption;
use aes_gcm::{
    Aes256Gcm, KeyInit, Nonce,
    aead::{Aead, Generate, Payload, consts::U12},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use zeroize::{Zeroize, Zeroizing};

use crate::{AwsKmsKekProvider, CryptoError, GcpKmsKekProvider, KekProvider, V2_PREFIX};

const DEK_WRAP_AAD: &[u8] = b"centaur-dek:v2";
const WRITE_DEK_SOFT_TTL: Duration = Duration::from_secs(60 * 60);
const WRITE_DEK_HARD_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const WRITE_DEK_RETRY_BACKOFF: Duration = Duration::from_secs(30);
const READ_CACHE_TTL: Duration = Duration::from_secs(60 * 60);
const READ_CACHE_MAX_ENTRIES: usize = 512;
const MAX_WRAPPED_DEK_BYTES: usize = 1024;
const KEK_TAG_KMS: &str = "kms";

/// Pinned write key held in memory across an external side effect (e.g., an
/// OAuth token refresh) so local encryption cannot fail on a KMS outage.
pub struct PinnedDek {
    inner: PinnedDekInner,
}

enum PinnedDekInner {
    V2 {
        key: Zeroizing<[u8; 32]>,
        wrapped_b64: String,
        wrapped_digest: [u8; 32],
    },
    Legacy(Arc<ActiveRecordEncryption>),
}

impl fmt::Debug for PinnedDek {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.inner {
            PinnedDekInner::V2 { .. } => f.write_str("PinnedDek::V2([redacted])"),
            PinnedDekInner::Legacy(_) => f.write_str("PinnedDek::Legacy([redacted])"),
        }
    }
}

impl PinnedDek {
    pub fn encrypt(&self, plaintext: &str) -> Result<String, CryptoError> {
        match &self.inner {
            PinnedDekInner::V2 {
                key,
                wrapped_b64,
                wrapped_digest,
            } => encrypt_v2(KEK_TAG_KMS, key, wrapped_b64, wrapped_digest, plaintext),
            PinnedDekInner::Legacy(legacy) => Ok(legacy.encrypt(plaintext)?),
        }
    }
}

struct WriteDek {
    key: Zeroizing<[u8; 32]>,
    wrapped_b64: String,
    wrapped_digest: [u8; 32],
    soft_expires_at: Instant,
    hard_expires_at: Instant,
    next_refresh_attempt: Option<Instant>,
}

impl WriteDek {
    fn to_pinned(&self) -> PinnedDek {
        PinnedDek {
            inner: PinnedDekInner::V2 {
                key: self.key.clone(),
                wrapped_b64: self.wrapped_b64.clone(),
                wrapped_digest: self.wrapped_digest,
            },
        }
    }
}

struct ReadCacheEntry {
    key: Box<Zeroizing<[u8; 32]>>,
    inserted_at: Instant,
}

type ReadCache = HashMap<[u8; 32], ReadCacheEntry>;

/// Stateless self-contained envelope cipher supporting `v2.kms.*` and legacy
/// Active Record (`{...}`) ciphertexts with zero database state.
pub struct SecretCipher {
    kms_kek: Option<Arc<dyn KekProvider>>,
    legacy: Option<Arc<ActiveRecordEncryption>>,
    write_v2: bool,
    write_dek: Mutex<Option<WriteDek>>,
    read_cache: Mutex<ReadCache>,
}

impl fmt::Debug for SecretCipher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretCipher")
            .field("write_v2", &self.write_v2)
            .field("has_kms_kek", &self.kms_kek.is_some())
            .field("has_legacy_fallback", &self.legacy.is_some())
            .finish_non_exhaustive()
    }
}

impl SecretCipher {
    pub fn legacy_only(primary_key: &str, salt: &str) -> Self {
        Self::new(
            None,
            Some(ActiveRecordEncryption::new(primary_key, salt)),
            false,
        )
        .expect("legacy_only configuration is always valid")
    }

    pub fn new(
        kms_kek: Option<Arc<dyn KekProvider>>,
        legacy: Option<ActiveRecordEncryption>,
        write_v2: bool,
    ) -> Result<Self, CryptoError> {
        if kms_kek.is_none() && legacy.is_none() {
            return Err(CryptoError::NotConfigured);
        }
        if write_v2 && kms_kek.is_none() {
            return Err(CryptoError::KekUnavailable);
        }
        if !write_v2 && legacy.is_none() {
            return Err(CryptoError::LegacyKeyUnavailable);
        }
        Ok(Self {
            kms_kek,
            legacy: legacy.map(Arc::new),
            write_v2,
            write_dek: Mutex::new(None),
            read_cache: Mutex::new(HashMap::new()),
        })
    }

    /// Builds a cipher from standard environment variables:
    /// - `CENTAUR_KMS_KEY_NAME` (optional): enables GCP Cloud KMS / Cloud HSM
    ///   (`projects/...`) or AWS KMS (`arn:aws*:kms:...`) decryption of
    ///   `v2.kms.*` envelopes (and encryption when `CENTAUR_ENVELOPE_WRITE_V2=true`).
    /// - `CENTAUR_ENVELOPE_WRITE_V2` (optional, default `false`): strict boolean
    ///   (`true`/`1`/`false`/`0`) activating `v2.kms.*` writes.
    /// - `primary_key_env` & `salt_env`: legacy Active Record key material.
    pub fn from_env(primary_key_env: &str, salt_env: &str) -> Result<Self, CryptoError> {
        let primary_key = std::env::var(primary_key_env)
            .ok()
            .filter(|v| !v.is_empty());
        let salt = std::env::var(salt_env).ok().filter(|v| !v.is_empty());
        Self::from_env_with_legacy(primary_key.as_deref(), salt.as_deref())
    }

    /// Like [`Self::from_env`], accepting already-parsed legacy Active Record
    /// key material (used by services that expose those values as CLI flags)
    /// while still honoring `CENTAUR_KMS_KEY_NAME` and `CENTAUR_ENVELOPE_WRITE_V2`.
    pub fn from_env_with_legacy(
        legacy_primary_key: Option<&str>,
        legacy_salt: Option<&str>,
    ) -> Result<Self, CryptoError> {
        let kms_key = std::env::var("CENTAUR_KMS_KEY_NAME")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());
        let write_v2 = parse_bool_env("CENTAUR_ENVELOPE_WRITE_V2")?;

        let kms_kek: Option<Arc<dyn KekProvider>> = match kms_key {
            Some(key_name) => Some(kms_provider_from_key_name(&key_name)?),
            None => None,
        };
        let legacy = match (
            legacy_primary_key.filter(|v| !v.is_empty()),
            legacy_salt.filter(|v| !v.is_empty()),
        ) {
            (Some(pk), Some(s)) => Some(ActiveRecordEncryption::new(pk, s)),
            _ => None,
        };
        Self::new(kms_kek, legacy, write_v2)
    }

    /// Verifies that the configured KMS provider can obtain credentials at
    /// startup (no-op when KMS is not configured).
    pub async fn verify_kms_auth(&self) -> Result<(), CryptoError> {
        if let Some(kek) = &self.kms_kek {
            kek.verify_auth().await?;
        }
        Ok(())
    }

    /// Whether newly encrypted values are written in the KMS v2 envelope format.
    pub fn writes_v2(&self) -> bool {
        self.write_v2
    }

    /// Whether legacy Active Record encryption keys are configured for decryption.
    pub fn has_legacy_key(&self) -> bool {
        self.legacy.is_some()
    }

    /// Pins the current 1-hour process-local write DEK (or legacy cipher).
    /// On transient KMS failure after soft expiry, reuses the existing DEK up
    /// to its 24-hour hard TTL with a 30s retry backoff.
    pub async fn pin_write_dek(&self) -> Result<PinnedDek, CryptoError> {
        if !self.write_v2 {
            let legacy = self
                .legacy
                .as_ref()
                .ok_or(CryptoError::LegacyKeyUnavailable)?;
            return Ok(PinnedDek {
                inner: PinnedDekInner::Legacy(Arc::clone(legacy)),
            });
        }
        let kek = self.kms_kek.as_ref().ok_or(CryptoError::KekUnavailable)?;
        let mut guard = self.write_dek.lock().await;
        let now = Instant::now();
        if let Some(current) = guard.as_ref()
            && (current.soft_expires_at > now
                || (current.hard_expires_at > now
                    && current
                        .next_refresh_attempt
                        .is_some_and(|retry_at| retry_at > now)))
        {
            return Ok(current.to_pinned());
        }

        let mut plaintext_dek = Zeroizing::new([0u8; 32]);
        getrandom::fill(plaintext_dek.as_mut())
            .map_err(|error| CryptoError::Crypto(format!("CSPRNG failed: {error}")))?;

        let mint_result: Result<Vec<u8>, CryptoError> = async {
            let wrapped = kek.wrap(plaintext_dek.as_slice(), DEK_WRAP_AAD).await?;
            if wrapped.is_empty() || wrapped.len() > MAX_WRAPPED_DEK_BYTES {
                return Err(CryptoError::KmsPermanent(
                    "invalid wrapped DEK length".to_owned(),
                ));
            }
            let verified = kek.unwrap(&wrapped, DEK_WRAP_AAD).await?;
            if verified.as_slice() != plaintext_dek.as_slice() {
                return Err(CryptoError::KmsPermanent(
                    "wrapped DEK round-trip verification failed".to_owned(),
                ));
            }
            Ok(wrapped)
        }
        .await;

        let wrapped = match mint_result {
            Ok(wrapped) => wrapped,
            Err(error @ CryptoError::KmsTransient(_)) => {
                if let Some(stale) = guard.as_mut()
                    && stale.hard_expires_at > now
                {
                    stale.next_refresh_attempt = Some(Instant::now() + WRITE_DEK_RETRY_BACKOFF);
                    return Ok(stale.to_pinned());
                }
                return Err(error);
            }
            Err(error) => return Err(error),
        };

        let wrapped_digest = wrapped_dek_digest(KEK_TAG_KMS, &wrapped);
        let wrapped_b64 = URL_SAFE_NO_PAD.encode(&wrapped);

        insert_read_cache(&self.read_cache, wrapped_digest, plaintext_dek.clone()).await;

        let minted_at = Instant::now();
        let entry = WriteDek {
            key: plaintext_dek,
            wrapped_b64,
            wrapped_digest,
            soft_expires_at: minted_at + WRITE_DEK_SOFT_TTL,
            hard_expires_at: minted_at + WRITE_DEK_HARD_TTL,
            next_refresh_attempt: None,
        };
        let pinned = entry.to_pinned();
        *guard = Some(entry);
        Ok(pinned)
    }

    pub async fn encrypt(&self, plaintext: &str) -> Result<String, CryptoError> {
        self.pin_write_dek().await?.encrypt(plaintext)
    }

    pub async fn decrypt(&self, encoded: &str) -> Result<String, CryptoError> {
        let trimmed = encoded.trim();
        if let Some(rest) = trimmed.strip_prefix(V2_PREFIX) {
            let mut parts = rest.splitn(3, '.');
            let (Some(kek_tag), Some(wrapped_b64), Some(payload_b64)) =
                (parts.next(), parts.next(), parts.next())
            else {
                return Err(CryptoError::InvalidEnvelope(
                    "malformed v2 envelope".to_owned(),
                ));
            };
            if kek_tag != KEK_TAG_KMS {
                return Err(CryptoError::InvalidEnvelope(format!(
                    "unknown v2 KEK tag {kek_tag:?}"
                )));
            }
            let kek = self.kms_kek.as_ref().ok_or(CryptoError::KekUnavailable)?;
            if wrapped_b64.is_empty() || payload_b64.is_empty() {
                return Err(CryptoError::InvalidEnvelope(
                    "empty v2 envelope part".to_owned(),
                ));
            }
            let wrapped_dek = URL_SAFE_NO_PAD
                .decode(wrapped_b64)
                .map_err(|_| CryptoError::InvalidEnvelope("invalid v2 wrapped DEK".to_owned()))?;
            if wrapped_dek.is_empty() || wrapped_dek.len() > MAX_WRAPPED_DEK_BYTES {
                return Err(CryptoError::InvalidEnvelope(
                    "v2 wrapped DEK out of bounds".to_owned(),
                ));
            }
            let wrapped_digest = wrapped_dek_digest(kek_tag, &wrapped_dek);

            let cached_key = {
                let mut cache = self.read_cache.lock().await;
                match cache.get(&wrapped_digest) {
                    Some(entry) if entry.inserted_at.elapsed() < READ_CACHE_TTL => {
                        Some((*entry.key).clone())
                    }
                    Some(_) => {
                        cache.remove(&wrapped_digest);
                        None
                    }
                    None => None,
                }
            };
            let key = match cached_key {
                Some(k) => k,
                None => {
                    let unwrapped = kek.unwrap(&wrapped_dek, DEK_WRAP_AAD).await?;
                    insert_read_cache(&self.read_cache, wrapped_digest, unwrapped.clone()).await;
                    unwrapped
                }
            };
            return decrypt_v2(&key, &wrapped_digest, payload_b64);
        }

        if trimmed.starts_with('{') {
            let legacy = self
                .legacy
                .as_ref()
                .ok_or(CryptoError::LegacyKeyUnavailable)?;
            return Ok(legacy.decrypt(encoded)?);
        }

        Err(CryptoError::InvalidEnvelope(
            "unrecognized ciphertext format".to_owned(),
        ))
    }
}

fn kms_provider_from_key_name(key_name: &str) -> Result<Arc<dyn KekProvider>, CryptoError> {
    if key_name.starts_with("arn:") {
        Ok(Arc::new(AwsKmsKekProvider::new(key_name)?))
    } else if key_name.starts_with("projects/") {
        Ok(Arc::new(GcpKmsKekProvider::new(key_name)?))
    } else {
        Err(CryptoError::KmsPermanent(
            "invalid CENTAUR_KMS_KEY_NAME; expected a GCP KMS key path (projects/...) or an AWS KMS key ARN (arn:<partition>:kms:<region>:<account-id>:key/<key-id>)".to_owned(),
        ))
    }
}

fn parse_bool_env(name: &str) -> Result<bool, CryptoError> {
    match std::env::var(name).ok().map(|v| v.trim().to_owned()) {
        None => Ok(false),
        Some(v) if v.is_empty() => Ok(false),
        Some(v) => match v.to_ascii_lowercase().as_str() {
            "1" | "true" => Ok(true),
            "0" | "false" => Ok(false),
            other => Err(CryptoError::KmsPermanent(format!(
                "invalid boolean for {name}: {other:?}"
            ))),
        },
    }
}

fn wrapped_dek_digest(kek_tag: &str, wrapped_dek: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(kek_tag.as_bytes());
    hasher.update(b":");
    hasher.update(wrapped_dek);
    hasher.finalize().into()
}

async fn insert_read_cache(
    cache_lock: &Mutex<ReadCache>,
    digest: [u8; 32],
    key: Zeroizing<[u8; 32]>,
) {
    let mut cache = cache_lock.lock().await;
    if cache.len() >= READ_CACHE_MAX_ENTRIES
        && !cache.contains_key(&digest)
        && let Some(oldest_key) = cache
            .iter()
            .min_by_key(|(_, entry)| entry.inserted_at)
            .map(|(k, _)| *k)
    {
        cache.remove(&oldest_key);
    }
    cache.insert(
        digest,
        ReadCacheEntry {
            key: Box::new(key),
            inserted_at: Instant::now(),
        },
    );
}

fn encrypt_v2(
    kek_tag: &str,
    key: &[u8; 32],
    wrapped_b64: &str,
    wrapped_digest: &[u8; 32],
    plaintext: &str,
) -> Result<String, CryptoError> {
    let nonce = Nonce::<U12>::try_generate()
        .map_err(|_| CryptoError::Crypto("random IV generation failed".to_owned()))?;
    let ciphertext = Aes256Gcm::new_from_slice(key)
        .map_err(|_| CryptoError::Crypto("invalid DEK".to_owned()))?
        .encrypt(
            &nonce,
            Payload {
                msg: plaintext.as_bytes(),
                aad: wrapped_digest.as_slice(),
            },
        )
        .map_err(|_| CryptoError::Crypto("v2 encryption failed".to_owned()))?;

    let mut wire = Vec::with_capacity(12 + ciphertext.len());
    wire.extend_from_slice(&nonce);
    wire.extend_from_slice(&ciphertext);
    Ok(format!(
        "{V2_PREFIX}{kek_tag}.{wrapped_b64}.{}",
        URL_SAFE_NO_PAD.encode(&wire)
    ))
}

fn decrypt_v2(
    key: &[u8; 32],
    wrapped_digest: &[u8; 32],
    payload_b64: &str,
) -> Result<String, CryptoError> {
    let raw = URL_SAFE_NO_PAD
        .decode(payload_b64)
        .map_err(|_| CryptoError::InvalidEnvelope("invalid v2 payload base64url".to_owned()))?;
    if raw.len() < 12 + 16 {
        return Err(CryptoError::InvalidEnvelope(
            "v2 payload too short".to_owned(),
        ));
    }
    let nonce = <&Nonce<U12>>::try_from(&raw[..12])
        .map_err(|_| CryptoError::InvalidEnvelope("invalid v2 nonce".to_owned()))?;
    let plaintext = Aes256Gcm::new_from_slice(key)
        .map_err(|_| CryptoError::Crypto("invalid DEK".to_owned()))?
        .decrypt(
            nonce,
            Payload {
                msg: &raw[12..],
                aad: wrapped_digest.as_slice(),
            },
        )
        .map_err(|_| CryptoError::Crypto("v2 authentication failed".to_owned()))?;
    String::from_utf8(plaintext).map_err(|err| {
        let mut bytes = err.into_bytes();
        bytes.zeroize();
        CryptoError::Crypto("v2 plaintext was not UTF-8".to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;

    #[derive(Debug)]
    struct TestKek([u8; 32]);

    #[async_trait]
    impl KekProvider for TestKek {
        async fn wrap(&self, plaintext_dek: &[u8], aad: &[u8]) -> Result<Vec<u8>, CryptoError> {
            let nonce = Nonce::<U12>::try_generate().unwrap();
            let ct = Aes256Gcm::new_from_slice(&self.0)
                .unwrap()
                .encrypt(
                    &nonce,
                    Payload {
                        msg: plaintext_dek,
                        aad,
                    },
                )
                .unwrap();
            let mut out = Vec::with_capacity(12 + ct.len());
            out.extend_from_slice(&nonce);
            out.extend_from_slice(&ct);
            Ok(out)
        }

        async fn unwrap(
            &self,
            wrapped_dek: &[u8],
            aad: &[u8],
        ) -> Result<Zeroizing<[u8; 32]>, CryptoError> {
            let nonce = <&Nonce<U12>>::try_from(&wrapped_dek[..12]).unwrap();
            let pt = Aes256Gcm::new_from_slice(&self.0)
                .unwrap()
                .decrypt(
                    nonce,
                    Payload {
                        msg: &wrapped_dek[12..],
                        aad,
                    },
                )
                .map_err(|_| CryptoError::KmsPermanent("unwrap failed".to_owned()))?;
            let mut dek = Zeroizing::new([0u8; 32]);
            dek.copy_from_slice(&pt);
            Ok(dek)
        }
    }

    #[tokio::test]
    async fn v2_kms_round_trip_and_legacy_dual_read() {
        let kek = Arc::new(TestKek([9u8; 32]));
        let legacy_ct = ActiveRecordEncryption::new("primary", "salt")
            .encrypt("old-secret")
            .unwrap();

        let writer = SecretCipher::new(
            Some(kek.clone()),
            Some(ActiveRecordEncryption::new("primary", "salt")),
            true,
        )
        .unwrap();
        let ct1 = writer.encrypt("new-secret-1").await.unwrap();
        let ct2 = writer.encrypt("new-secret-2").await.unwrap();
        assert!(ct1.starts_with("v2.kms."));
        // Same 1-hour wrapped DEK prefix, different nonces/ciphertexts.
        assert_eq!(ct1.split('.').nth(2), ct2.split('.').nth(2));
        assert_ne!(ct1, ct2);

        assert!(writer.writes_v2());
        assert!(writer.has_legacy_key());
        assert!(crate::is_v2_ciphertext(&ct1));
        assert!(!crate::is_legacy_ciphertext(&ct1));
        assert!(crate::is_legacy_ciphertext(&legacy_ct));
        assert!(!crate::is_v2_ciphertext(&legacy_ct));

        // Cold reader decrypts both v2.kms and legacy rows.
        let reader = SecretCipher::new(
            Some(kek),
            Some(ActiveRecordEncryption::new("primary", "salt")),
            false,
        )
        .unwrap();
        assert!(!reader.writes_v2());
        assert!(reader.has_legacy_key());
        assert_eq!(reader.decrypt(&ct1).await.unwrap(), "new-secret-1");
        assert_eq!(reader.decrypt(&ct2).await.unwrap(), "new-secret-2");
        assert_eq!(reader.decrypt(&legacy_ct).await.unwrap(), "old-secret");
        assert!(!format!("{reader:?}").contains("primary"));
    }

    #[tokio::test]
    async fn rejects_tampered_unknown_tag_and_oversized_envelopes() {
        let cipher = SecretCipher::new(Some(Arc::new(TestKek([3u8; 32]))), None, true).unwrap();

        let valid = cipher.encrypt("secret").await.unwrap();
        let mut tampered = valid.clone();
        tampered.push('A');
        assert!(cipher.decrypt(&tampered).await.is_err());

        let bad_tag = valid.replacen("v2.kms.", "v2.bogus.", 1);
        assert!(cipher.decrypt(&bad_tag).await.is_err());

        let huge = format!(
            "v2.kms.{}.AAAA",
            URL_SAFE_NO_PAD.encode(vec![0u8; MAX_WRAPPED_DEK_BYTES + 1])
        );
        assert!(cipher.decrypt(&huge).await.is_err());

        assert!(cipher.decrypt("v2.kms.").await.is_err());
        assert!(cipher.decrypt("not-an-envelope").await.is_err());
    }

    #[derive(Debug)]
    struct FlakyKek {
        inner: TestKek,
        mode: std::sync::Mutex<FlakyMode>,
        wrap_calls: std::sync::atomic::AtomicUsize,
    }

    #[derive(Clone, Copy, Debug)]
    enum FlakyMode {
        Ok,
        TransientWrapFail,
        PermanentWrapFail,
        CorruptWrap,
    }

    #[async_trait]
    impl KekProvider for FlakyKek {
        async fn wrap(&self, plaintext_dek: &[u8], aad: &[u8]) -> Result<Vec<u8>, CryptoError> {
            self.wrap_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mode = *self.mode.lock().unwrap();
            match mode {
                FlakyMode::Ok => self.inner.wrap(plaintext_dek, aad).await,
                FlakyMode::TransientWrapFail => {
                    Err(CryptoError::KmsTransient("simulated 503".to_owned()))
                }
                FlakyMode::PermanentWrapFail => {
                    Err(CryptoError::KmsPermanent("simulated 403".to_owned()))
                }
                FlakyMode::CorruptWrap => Ok(vec![0u8; 4]),
            }
        }

        async fn unwrap(
            &self,
            wrapped_dek: &[u8],
            aad: &[u8],
        ) -> Result<Zeroizing<[u8; 32]>, CryptoError> {
            if wrapped_dek.len() < 12 + 16 {
                return Err(CryptoError::KmsPermanent("corrupt wrap".to_owned()));
            }
            self.inner.unwrap(wrapped_dek, aad).await
        }
    }

    #[tokio::test]
    async fn stale_dek_grace_applies_only_to_transient_errors_with_backoff() {
        let kek = Arc::new(FlakyKek {
            inner: TestKek([5u8; 32]),
            mode: std::sync::Mutex::new(FlakyMode::Ok),
            wrap_calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let cipher = SecretCipher::new(Some(kek.clone()), None, true).unwrap();

        let first = cipher.encrypt("hello").await.unwrap();
        assert_eq!(kek.wrap_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Force soft expiry and simulate a transient KMS 503.
        {
            let mut guard = cipher.write_dek.lock().await;
            guard.as_mut().unwrap().soft_expires_at = Instant::now() - Duration::from_secs(1);
        }
        *kek.mode.lock().unwrap() = FlakyMode::TransientWrapFail;

        // First call attempts refresh (wrap_calls -> 2), falls back to stale DEK.
        let stale1 = cipher.encrypt("during-outage-1").await.unwrap();
        assert_eq!(kek.wrap_calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        // Immediate second call respects 30s backoff (wrap_calls stays 2).
        let stale2 = cipher.encrypt("during-outage-2").await.unwrap();
        assert_eq!(kek.wrap_calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(first.split('.').nth(2), stale1.split('.').nth(2));
        assert_eq!(stale1.split('.').nth(2), stale2.split('.').nth(2));
        assert_eq!(cipher.decrypt(&stale1).await.unwrap(), "during-outage-1");

        // Clear backoff and simulate permanent 403: must NOT serve stale DEK.
        {
            let mut guard = cipher.write_dek.lock().await;
            guard.as_mut().unwrap().next_refresh_attempt = None;
        }
        *kek.mode.lock().unwrap() = FlakyMode::PermanentWrapFail;
        assert!(matches!(
            cipher.encrypt("should-fail").await,
            Err(CryptoError::KmsPermanent(_))
        ));
    }

    #[tokio::test]
    async fn corrupt_wrap_is_rejected_by_round_trip_verification() {
        let kek = Arc::new(FlakyKek {
            inner: TestKek([8u8; 32]),
            mode: std::sync::Mutex::new(FlakyMode::CorruptWrap),
            wrap_calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let cipher = SecretCipher::new(Some(kek), None, true).unwrap();
        assert!(matches!(
            cipher.encrypt("secret").await,
            Err(CryptoError::KmsPermanent(_))
        ));
    }

    #[tokio::test]
    async fn swapping_wrapped_dek_prefix_fails_aad_verification() {
        let kek = Arc::new(TestKek([11u8; 32]));
        let c1 = SecretCipher::new(Some(kek.clone()), None, true).unwrap();
        let c2 = SecretCipher::new(Some(kek.clone()), None, true).unwrap();

        let env1 = c1.encrypt("one").await.unwrap();
        let env2 = c2.encrypt("two").await.unwrap();
        let p1: Vec<&str> = env1.splitn(4, '.').collect();
        let p2: Vec<&str> = env2.splitn(4, '.').collect();
        let swapped = format!("v2.kms.{}.{}", p1[2], p2[3]);
        assert!(c1.decrypt(&swapped).await.is_err());
    }

    #[test]
    fn selects_kms_provider_from_key_name() {
        let gcp = kms_provider_from_key_name(
            "projects/my-proj/locations/us-central1/keyRings/ring/cryptoKeys/db-key",
        )
        .unwrap();
        assert!(format!("{gcp:?}").contains("GcpKmsKekProvider"));

        let aws = kms_provider_from_key_name(
            "arn:aws:kms:us-east-1:123456789012:key/1234abcd-12ab-34cd-56ef-1234567890ab",
        )
        .unwrap();
        assert!(format!("{aws:?}").contains("AwsKmsKekProvider"));

        assert!(matches!(
            kms_provider_from_key_name("invalid-key-name"),
            Err(CryptoError::KmsPermanent(_))
        ));
    }
}
