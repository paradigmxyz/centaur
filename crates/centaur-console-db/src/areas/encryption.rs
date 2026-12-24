//! Console's database column encryption.
//!
//! Built once from `CENTAUR_KMS_KEY_NAME`, `CENTAUR_ENVELOPE_WRITE_V2`, and
//! `CENTAUR_CONSOLE_AR_ENCRYPTION_*` environment variables.

use std::sync::{Arc, OnceLock};

use centaur_crypto::SecretCipher;

use crate::{Error, Result};

static CIPHER: OnceLock<std::result::Result<Arc<SecretCipher>, String>> = OnceLock::new();

pub fn global_cipher() -> Result<Arc<SecretCipher>> {
    CIPHER
        .get_or_init(|| {
            SecretCipher::from_env(
                "CENTAUR_CONSOLE_AR_ENCRYPTION_PRIMARY_KEY",
                "CENTAUR_CONSOLE_AR_ENCRYPTION_KEY_DERIVATION_SALT",
            )
            .map(Arc::new)
            .map_err(|error| error.to_string())
        })
        .as_ref()
        .map(Arc::clone)
        .map_err(|message| Error::InvalidData(message.clone()))
}

pub async fn encrypt(plaintext: &str) -> Result<String> {
    Ok(global_cipher()?.encrypt(plaintext).await?)
}

pub async fn decrypt(ciphertext: &str) -> Result<String> {
    Ok(global_cipher()?.decrypt(ciphertext).await?)
}
