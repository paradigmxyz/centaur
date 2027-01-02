//! Self-contained envelope encryption for Centaur Console secrets.
//!
//! v2 ciphertexts carry their own KMS-wrapped DEK with zero database state:
//! `v2.<kek_tag>.<base64url_nopad(wrapped_dek)>.<base64url_nopad(12B_nonce || ct || 16B_tag)>`
//!
//! Legacy Active Record JSON envelopes (`{...}`) remain transparently readable.

pub mod aws_kms;
pub mod cipher;
pub mod gcp_kms;

pub use active_record_encryption::ActiveRecordEncryption;
pub use aws_kms::{AwsKmsKekProvider, validate_aws_kms_key_arn};
pub use cipher::{PinnedDek, SecretCipher};
pub use gcp_kms::{GcpKmsKekProvider, validate_gcp_kms_key_name};
pub use zeroize::Zeroizing;

use std::fmt;

use async_trait::async_trait;
use thiserror::Error;

pub const V2_PREFIX: &str = "v2.";

/// Returns `true` when `encoded` carries a `v2.` envelope prefix.
pub fn is_v2_ciphertext(encoded: &str) -> bool {
    encoded.trim_start().starts_with(V2_PREFIX)
}

/// Returns `true` when `encoded` looks like a legacy Active Record JSON envelope (`{...}`).
pub fn is_legacy_ciphertext(encoded: &str) -> bool {
    encoded.trim_start().starts_with('{')
}

#[async_trait]
pub trait KekProvider: Send + Sync + fmt::Debug {
    async fn wrap(&self, plaintext_dek: &[u8], aad: &[u8]) -> Result<Vec<u8>, CryptoError>;
    async fn unwrap(
        &self,
        wrapped_dek: &[u8],
        aad: &[u8],
    ) -> Result<Zeroizing<[u8; 32]>, CryptoError>;
    /// Verifies that the provider can obtain credentials / reach its auth
    /// endpoint (safe for both encrypt+decrypt and decrypt-only identities).
    async fn verify_auth(&self) -> Result<(), CryptoError> {
        Ok(())
    }
}

#[derive(Debug, Error)]
pub enum CryptoError {
    #[error("encryption is not configured")]
    NotConfigured,
    #[error("KEK provider is not configured to decrypt v2 ciphertext")]
    KekUnavailable,
    #[error("legacy Active Record encryption key is not configured to decrypt legacy ciphertext")]
    LegacyKeyUnavailable,
    #[error("invalid envelope: {0}")]
    InvalidEnvelope(String),
    #[error("crypto operation failed: {0}")]
    Crypto(String),
    #[error("legacy encryption error: {0}")]
    Legacy(#[from] active_record_encryption::Error),
    #[error("transient KMS error: {0}")]
    KmsTransient(String),
    #[error("permanent KMS error: {0}")]
    KmsPermanent(String),
}
