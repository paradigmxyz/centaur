//! ES384 (ECDSA P-384) tokens signed by api-rs (with legacy EdDSA / Ed25519
//! accepted during key rotation):
//!
//! - **Turn tokens** (`aud = "centaur-codemode"`): what a turn may do with Code
//!   Mode, minted after resolving the session's principal and tool policy.
//! - **Brain request tokens** (`aud = "centaur-brain"`): short-lived,
//!   thread-scoped bearer tokens authenticating api-rs calls to
//!   `centaur-brain`'s `/v1/threads/*` routes.
//!
//! Only api-rs holds the private key. Everything else holds only the public
//! key (or a concatenated multi-PEM bundle during rotation), so they can
//! verify tokens but never mint them.

use std::time::{SystemTime, UNIX_EPOCH};

use aws_lc_rs::{
    encoding::AsDer,
    signature::{
        ECDSA_P384_SHA384_FIXED, ECDSA_P384_SHA384_FIXED_SIGNING, ED25519, EcdsaKeyPair,
        Ed25519KeyPair, KeyPair, ParsedPublicKey,
    },
};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use thiserror::Error;

pub const ISSUER: &str = "centaur-api";
pub const AUDIENCE: &str = "centaur-codemode";
/// Audience for short-lived bearer tokens api-rs sends to `centaur-brain`'s
/// thread routes. Distinct from [`AUDIENCE`] so neither kind of token can be
/// accepted as the other.
pub const BRAIN_AUDIENCE: &str = "centaur-brain";
/// The audience of the hands token: a distinct credential so the Code Mode
/// turn token cannot authorize hand leases, even though both are forwarded to
/// the brain.
pub const HANDS_AUDIENCE: &str = "centaur-hands";
/// How long a turn token is valid: the longest a turn is expected to run.
/// A steer re-mints it, so a turn that keeps being steered never runs out.
pub const TTL_SECS: i64 = 60 * 60;
/// How long a brain request token is valid. api-rs mints one per HTTP request.
pub const BRAIN_TTL_SECS: i64 = 60;
/// Clock skew tolerated between api-rs and the verifiers.
const LEEWAY_SECS: u64 = 30;

/// The deployment's tool filter for a principal, in the same shape the Code
/// Mode runtime's policy takes. Entries match connector names exactly.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolPolicy {
    /// `None` means every connector not blocklisted.
    #[serde(default)]
    pub allowlist: Option<Vec<String>>,
    #[serde(default)]
    pub blocklist: Option<Vec<String>>,
}

impl ToolPolicy {
    /// An allowlist only, from the CLI's `--tools` or the request's `tools`.
    pub fn from_allowlist(names: Vec<String>) -> Self {
        Self {
            allowlist: Some(names),
            blocklist: None,
        }
    }

    /// Not blocklisted, and allowlisted when there is an allowlist.
    pub fn allows(&self, name: &str) -> bool {
        let listed = |entries: &Option<Vec<String>>| {
            entries
                .as_deref()
                .is_some_and(|entries| entries.iter().any(|entry| entry == name))
        };
        !listed(&self.blocklist) && (self.allowlist.is_none() || listed(&self.allowlist))
    }
}

/// What api-rs grants one turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnGrant {
    /// The session's principal (`prn_...`), whose credentials connectors use.
    pub principal: String,
    /// Optional fallback principal (`prn_...`) whose credentials, roles, and
    /// capabilities fill in anything the primary principal does not grant
    /// (primary wins on conflict). Used on named Slack bot DMs so the user's
    /// `user` principal comes first and the bot's principal layers below.
    pub fallback_principal: Option<String>,
    /// The requesting user's principal on a shared-channel turn, whose
    /// always-available OAuth credentials are layered on top.
    pub requester: Option<String>,
    pub thread_key: String,
    pub execution_id: String,
    pub tools: ToolPolicy,
    /// Optional point-in-time cutoff (RFC 3339 UTC timestamp). When set,
    /// connectors only return data available before this timestamp and
    /// connectors without cutoff support are hidden.
    pub as_of: Option<String>,
}

/// The claims of a turn token.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnClaims {
    pub iss: String,
    pub aud: String,
    /// The principal.
    pub sub: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_principal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requester: Option<String>,
    pub thread_key: String,
    pub execution_id: String,
    #[serde(default)]
    pub tools: ToolPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_of: Option<String>,
    pub iat: i64,
    pub exp: i64,
}

impl TurnClaims {
    #[must_use]
    pub fn principal(&self) -> &str {
        &self.sub
    }
}

/// The claims of a brain request token: proves api-rs is calling
/// `centaur-brain` for one thread.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrainRequestClaims {
    pub iss: String,
    pub aud: String,
    pub thread_key: String,
    pub iat: i64,
    pub exp: i64,
}

#[derive(Debug, Error)]
pub enum TokenError {
    #[error("invalid token key: {0}")]
    Key(String),
    #[error("token signing failed: {0}")]
    Sign(String),
    #[error("invalid token: {0}")]
    Invalid(String),
}

#[derive(Clone)]
struct VerifyingKey {
    algorithm: Algorithm,
    key: DecodingKey,
}

/// Asymmetric JWT signing key supporting ECDSA P-384 (`ES384`) and, during
/// key rotation, legacy Ed25519 (`EdDSA`).
#[derive(Clone)]
pub struct SigningKey {
    algorithm: Algorithm,
    key: EncodingKey,
    public: VerifyingKey,
}

impl std::fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SigningKey")
            .field("algorithm", &self.algorithm)
            .finish_non_exhaustive()
    }
}

impl SigningKey {
    /// Parse a PKCS#8 PEM ECDSA P-384 or legacy Ed25519 private key.
    /// Other curves (including P-256) are rejected.
    pub fn from_pem(pem: &[u8]) -> Result<Self, TokenError> {
        if let Ok(key) = EncodingKey::from_ec_pem(pem) {
            let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P384_SHA384_FIXED_SIGNING, key.as_bytes())
                .map_err(|error| {
                TokenError::Key(format!("expected P-384 ECDSA key: {error}"))
            })?;
            return Ok(Self {
                algorithm: Algorithm::ES384,
                key,
                public: VerifyingKey {
                    algorithm: Algorithm::ES384,
                    key: DecodingKey::from_ec_der(pair.public_key().as_ref()),
                },
            });
        }
        let key =
            EncodingKey::from_ed_pem(pem).map_err(|error| TokenError::Key(error.to_string()))?;
        let pair = Ed25519KeyPair::from_pkcs8(key.as_bytes())
            .map_err(|error| TokenError::Key(error.to_string()))?;
        let public_der = pair
            .public_key()
            .as_der()
            .map_err(|error| TokenError::Key(error.to_string()))?;
        Ok(Self {
            algorithm: Algorithm::EdDSA,
            key,
            public: VerifyingKey {
                algorithm: Algorithm::EdDSA,
                key: DecodingKey::from_ed_der(public_der.as_ref()),
            },
        })
    }

    /// The JWT `alg` this key signs with (`ES384` or `EdDSA`).
    #[must_use]
    pub fn algorithm(&self) -> Algorithm {
        self.algorithm
    }

    /// Encode and sign `claims` with `header`, pinning `header.alg` to this
    /// key's algorithm.
    pub fn encode<T: Serialize>(
        &self,
        header: &mut Header,
        claims: &T,
    ) -> Result<String, TokenError> {
        header.alg = self.algorithm;
        jsonwebtoken::encode(header, claims, &self.key)
            .map_err(|error| TokenError::Sign(error.to_string()))
    }
}

/// Mints turn tokens. Only api-rs constructs one.
#[derive(Clone)]
pub struct TurnTokenSigner {
    signing: SigningKey,
}

impl std::fmt::Debug for TurnTokenSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TurnTokenSigner(..)")
    }
}

impl TurnTokenSigner {
    /// From a PKCS#8 PEM ECDSA P-384 (or legacy Ed25519) private key.
    pub fn from_pem(pem: &[u8]) -> Result<Self, TokenError> {
        Ok(Self {
            signing: SigningKey::from_pem(pem)?,
        })
    }

    /// A verifier that accepts only tokens this signer minted for `audience`.
    #[must_use]
    pub fn verifier_for(&self, audience: &str) -> TurnTokenVerifier {
        TurnTokenVerifier {
            keys: vec![self.signing.public.clone()],
            audience: audience.to_owned(),
        }
    }

    /// Mint a Code Mode turn token for `grant`, valid from `now` (unix
    /// seconds) for [`TTL_SECS`].
    pub fn sign(&self, grant: &TurnGrant, now: i64) -> Result<(String, TurnClaims), TokenError> {
        self.sign_for(grant, now, AUDIENCE)
    }

    /// Mint a token for `grant` with an explicit audience. The claims and TTL
    /// are the same as a turn token; only the audience differs.
    pub fn sign_for(
        &self,
        grant: &TurnGrant,
        now: i64,
        audience: &str,
    ) -> Result<(String, TurnClaims), TokenError> {
        let claims = TurnClaims {
            iss: ISSUER.to_owned(),
            aud: audience.to_owned(),
            sub: grant.principal.clone(),
            fallback_principal: grant.fallback_principal.clone(),
            requester: grant.requester.clone(),
            thread_key: grant.thread_key.clone(),
            execution_id: grant.execution_id.clone(),
            tools: grant.tools.clone(),
            as_of: grant.as_of.clone(),
            iat: now,
            exp: now + TTL_SECS,
        };
        let mut header = Header::new(self.signing.algorithm());
        let token = self.signing.encode(&mut header, &claims)?;
        Ok((token, claims))
    }

    /// Mint a short-lived bearer token authenticating one api-rs request to
    /// `centaur-brain` for `thread_key`, valid from `now` (unix seconds) for
    /// [`BRAIN_TTL_SECS`].
    pub fn sign_brain_request(
        &self,
        thread_key: &str,
        now: i64,
    ) -> Result<(String, BrainRequestClaims), TokenError> {
        let claims = BrainRequestClaims {
            iss: ISSUER.to_owned(),
            aud: BRAIN_AUDIENCE.to_owned(),
            thread_key: thread_key.to_owned(),
            iat: now,
            exp: now + BRAIN_TTL_SECS,
        };
        let mut header = Header::new(self.signing.algorithm());
        let token = self.signing.encode(&mut header, &claims)?;
        Ok((token, claims))
    }
}

/// Verifies turn tokens: the brain, the executor and proxy-sync.
#[derive(Clone)]
pub struct TurnTokenVerifier {
    keys: Vec<VerifyingKey>,
    audience: String,
}

impl std::fmt::Debug for TurnTokenVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TurnTokenVerifier(..)")
    }
}

impl TurnTokenVerifier {
    /// From one or more concatenated SPKI PEM ECDSA P-384 (or legacy Ed25519)
    /// public keys, accepting Code Mode turn tokens.
    pub fn from_pem(pem: &[u8]) -> Result<Self, TokenError> {
        Self::from_pem_for(pem, AUDIENCE)
    }

    /// From one or more concatenated SPKI PEM ECDSA P-384 (or legacy Ed25519)
    /// public keys, accepting only tokens minted for `audience`.
    pub fn from_pem_for(pem: &[u8], audience: &str) -> Result<Self, TokenError> {
        let blocks = split_public_key_pems(pem)?;
        let mut keys = Vec::with_capacity(blocks.len());
        for (block, der) in blocks {
            keys.push(parse_verifying_key(block.as_bytes(), &der)?);
        }
        Ok(Self {
            keys,
            audience: audience.to_owned(),
        })
    }

    /// Append one or more concatenated SPKI PEM public keys to this verifier
    /// (for example, adding a pre-rotation public key bundle to a
    /// signer-derived verifier).
    pub fn with_public_pem(mut self, pem: &[u8]) -> Result<Self, TokenError> {
        let blocks = split_public_key_pems(pem)?;
        for (block, der) in blocks {
            self.keys.push(parse_verifying_key(block.as_bytes(), &der)?);
        }
        Ok(self)
    }

    fn decode_claims<T: DeserializeOwned>(
        &self,
        token: &str,
        audience: &str,
        required_claims: &[&str],
    ) -> Result<T, TokenError> {
        let header = jsonwebtoken::decode_header(token)
            .map_err(|error| TokenError::Invalid(error.to_string()))?;
        let mut last_error = None;
        let mut matched_algorithm = false;
        for key in &self.keys {
            if key.algorithm != header.alg {
                continue;
            }
            matched_algorithm = true;
            let mut validation = Validation::new(key.algorithm);
            validation.set_issuer(&[ISSUER]);
            validation.set_audience(&[audience]);
            validation.set_required_spec_claims(required_claims);
            validation.leeway = LEEWAY_SECS;
            match jsonwebtoken::decode::<T>(token, &key.key, &validation) {
                Ok(data) => return Ok(data.claims),
                Err(error) => last_error = Some(error),
            }
        }
        if !matched_algorithm {
            return Err(TokenError::Invalid(format!(
                "token algorithm {:?} does not match any configured key",
                header.alg
            )));
        }
        Err(TokenError::Invalid(
            last_error
                .map(|error| error.to_string())
                .unwrap_or_else(|| "signature verification failed".to_owned()),
        ))
    }

    /// Verify the signature, issuer, audience and expiry, and return the claims.
    pub fn verify(&self, token: &str) -> Result<TurnClaims, TokenError> {
        let claims: TurnClaims =
            self.decode_claims(token, &self.audience, &["iss", "aud", "exp", "sub"])?;
        if claims.sub.trim().is_empty() {
            return Err(TokenError::Invalid(
                "the token names no principal".to_owned(),
            ));
        }
        Ok(claims)
    }

    /// Verify a brain request token's signature, issuer, audience, issued-at
    /// bound, and expiry, and check that it was minted for `thread_key`.
    pub fn verify_brain_request(
        &self,
        token: &str,
        thread_key: &str,
    ) -> Result<BrainRequestClaims, TokenError> {
        let claims: BrainRequestClaims =
            self.decode_claims(token, BRAIN_AUDIENCE, &["iss", "aud", "exp"])?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| TokenError::Invalid(format!("system clock before epoch: {error}")))?
            .as_secs() as i64;
        if claims.iat > now + LEEWAY_SECS as i64 {
            return Err(TokenError::Invalid(
                "the token was issued in the future".to_owned(),
            ));
        }
        if claims.thread_key != thread_key {
            return Err(TokenError::Invalid(
                "the token was minted for another thread".to_owned(),
            ));
        }
        Ok(claims)
    }
}

fn parse_verifying_key(pem_block: &[u8], spki_der: &[u8]) -> Result<VerifyingKey, TokenError> {
    if let Ok(key) = DecodingKey::from_ec_pem(pem_block) {
        ParsedPublicKey::new(&ECDSA_P384_SHA384_FIXED, spki_der).map_err(|error| {
            TokenError::Key(format!("expected P-384 ECDSA public key: {error}"))
        })?;
        return Ok(VerifyingKey {
            algorithm: Algorithm::ES384,
            key,
        });
    }
    let key =
        DecodingKey::from_ed_pem(pem_block).map_err(|error| TokenError::Key(error.to_string()))?;
    ParsedPublicKey::new(&ED25519, spki_der)
        .map_err(|error| TokenError::Key(format!("invalid Ed25519 public key: {error}")))?;
    Ok(VerifyingKey {
        algorithm: Algorithm::EdDSA,
        key,
    })
}

fn split_public_key_pems(input: &[u8]) -> Result<Vec<(String, Vec<u8>)>, TokenError> {
    const BEGIN: &str = "-----BEGIN PUBLIC KEY-----";
    const END: &str = "-----END PUBLIC KEY-----";

    let text = std::str::from_utf8(input)
        .map_err(|_| TokenError::Key("public key PEM is not valid UTF-8".to_owned()))?;
    let mut rest = text.trim();
    if rest.is_empty() {
        return Err(TokenError::Key("empty public key PEM".to_owned()));
    }
    let mut out = Vec::new();
    while !rest.is_empty() {
        let Some(after_begin) = rest.strip_prefix(BEGIN) else {
            return Err(TokenError::Key(
                "expected SPKI PUBLIC KEY PEM block".to_owned(),
            ));
        };
        let Some((body, after_end)) = after_begin.split_once(END) else {
            return Err(TokenError::Key(
                "unterminated PUBLIC KEY PEM block".to_owned(),
            ));
        };
        let der = decode_pem_base64(body)?;
        let block = format!("{BEGIN}{body}{END}\n");
        out.push((block, der));
        rest = after_end.trim_start();
    }
    Ok(out)
}

fn decode_pem_base64(body: &str) -> Result<Vec<u8>, TokenError> {
    let mut buf = [0u8; 4];
    let mut buf_len = 0usize;
    let mut out = Vec::with_capacity(body.len() * 3 / 4);
    let mut saw_pad = false;
    for byte in body.bytes() {
        if byte.is_ascii_whitespace() {
            continue;
        }
        let val = match byte {
            b'A'..=b'Z' if !saw_pad => byte - b'A',
            b'a'..=b'z' if !saw_pad => byte - b'a' + 26,
            b'0'..=b'9' if !saw_pad => byte - b'0' + 52,
            b'+' if !saw_pad => 62,
            b'/' if !saw_pad => 63,
            b'=' => {
                saw_pad = true;
                64
            }
            _ => {
                return Err(TokenError::Key(
                    "invalid base64 in public key PEM".to_owned(),
                ));
            }
        };
        buf[buf_len] = val;
        buf_len += 1;
        if buf_len == 4 {
            if buf[0] == 64 || buf[1] == 64 {
                return Err(TokenError::Key(
                    "invalid base64 padding in public key PEM".to_owned(),
                ));
            }
            out.push((buf[0] << 2) | (buf[1] >> 4));
            if buf[2] != 64 {
                out.push((buf[1] << 4) | (buf[2] >> 2));
                if buf[3] != 64 {
                    out.push((buf[2] << 6) | buf[3]);
                }
            } else if buf[3] != 64 {
                return Err(TokenError::Key(
                    "invalid base64 padding in public key PEM".to_owned(),
                ));
            }
            buf_len = 0;
        }
    }
    if buf_len != 0 || out.is_empty() {
        return Err(TokenError::Key(
            "invalid base64 length in public key PEM".to_owned(),
        ));
    }
    Ok(out)
}

/// The bearer token in an `Authorization` header value.
#[must_use]
pub fn bearer(value: &str) -> Option<&str> {
    value
        .strip_prefix("Bearer ")
        .map(str::trim)
        .filter(|token| !token.is_empty())
}

/// Key pairs for tests.
#[cfg(any(test, feature = "testing"))]
pub mod testing {
    use aws_lc_rs::{
        encoding::AsDer,
        signature::{ECDSA_P384_SHA384_FIXED_SIGNING, EcdsaKeyPair, Ed25519KeyPair, KeyPair},
    };

    fn pem(label: &str, der: &[u8]) -> String {
        use std::fmt::Write as _;
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut encoded = String::new();
        for chunk in der.chunks(3) {
            let n = chunk
                .iter()
                .enumerate()
                .fold(0u32, |n, (i, byte)| n | (u32::from(*byte) << (16 - 8 * i)));
            for i in 0..4 {
                if i <= chunk.len() {
                    encoded.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
                } else {
                    encoded.push('=');
                }
            }
        }
        let mut out = format!("-----BEGIN {label}-----\n");
        for line in encoded.as_bytes().chunks(64) {
            let _ = writeln!(out, "{}", std::str::from_utf8(line).expect("ascii"));
        }
        let _ = writeln!(out, "-----END {label}-----");
        out
    }

    /// A fresh (private PEM, public PEM) ECDSA P-384 pair.
    #[must_use]
    pub fn pair() -> (String, String) {
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(
            &ECDSA_P384_SHA384_FIXED_SIGNING,
            &aws_lc_rs::rand::SystemRandom::new(),
        )
        .expect("generate P-384 key");
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P384_SHA384_FIXED_SIGNING, pkcs8.as_ref())
            .expect("parse P-384 key");
        let spki = pair.public_key().as_der().expect("public key der");
        (
            pem("PRIVATE KEY", pkcs8.as_ref()),
            pem("PUBLIC KEY", spki.as_ref()),
        )
    }

    /// A fresh (private PEM, public PEM) legacy Ed25519 pair, for rotation tests.
    #[must_use]
    pub fn ed25519_pair() -> (String, String) {
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&aws_lc_rs::rand::SystemRandom::new())
            .expect("generate Ed25519 key");
        let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("parse Ed25519 key");
        let spki = pair.public_key().as_der().expect("public key der");
        (
            pem("PRIVATE KEY", pkcs8.as_ref()),
            pem("PUBLIC KEY", spki.as_ref()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant() -> TurnGrant {
        TurnGrant {
            principal: "prn_channel".to_owned(),
            fallback_principal: None,
            requester: Some("prn_user".to_owned()),
            thread_key: "slack:T1:C1:1.2".to_owned(),
            execution_id: "exe_1".to_owned(),
            tools: ToolPolicy {
                allowlist: Some(vec!["slack".to_owned()]),
                blocklist: None,
            },
            as_of: None,
        }
    }

    fn now() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs() as i64
    }

    #[test]
    fn signs_and_verifies_round_trip() {
        let (private, public) = testing::pair();
        let signer = TurnTokenSigner::from_pem(private.as_bytes()).expect("signer");
        let verifier = TurnTokenVerifier::from_pem(public.as_bytes()).expect("verifier");
        let (token, claims) = signer.sign(&grant(), now()).expect("sign");
        assert_eq!(verifier.verify(&token).expect("verify"), claims);
        assert_eq!(claims.principal(), "prn_channel");
        assert_eq!(claims.fallback_principal, None);
        assert_eq!(claims.exp - claims.iat, TTL_SECS);

        let mut with_fallback = grant();
        with_fallback.fallback_principal = Some("prn_bot".to_owned());
        with_fallback.as_of = Some("2026-06-01T00:00:00Z".to_owned());
        let (token, claims) = signer.sign(&with_fallback, now()).expect("sign");
        let verified = verifier.verify(&token).expect("verify");
        assert_eq!(verified, claims);
        assert_eq!(verified.fallback_principal.as_deref(), Some("prn_bot"));
        assert_eq!(verified.as_of.as_deref(), Some("2026-06-01T00:00:00Z"));
    }

    #[test]
    fn rejects_another_key_an_expired_token_and_tampering() {
        let (private, _) = testing::pair();
        let (_, other_public) = testing::pair();
        let signer = TurnTokenSigner::from_pem(private.as_bytes()).expect("signer");
        let other = TurnTokenVerifier::from_pem(other_public.as_bytes()).expect("verifier");
        let (token, _) = signer.sign(&grant(), now()).expect("sign");
        assert!(other.verify(&token).is_err(), "a token from another key");

        let (private, public) = testing::pair();
        let signer = TurnTokenSigner::from_pem(private.as_bytes()).expect("signer");
        let verifier = TurnTokenVerifier::from_pem(public.as_bytes()).expect("verifier");
        let (expired, _) = signer.sign(&grant(), now() - TTL_SECS - 120).expect("sign");
        assert!(verifier.verify(&expired).is_err(), "an expired token");

        let (token, _) = signer.sign(&grant(), now()).expect("sign");
        let mut parts: Vec<String> = token.split('.').map(str::to_owned).collect();
        parts[1] = parts[1].chars().rev().collect();
        assert!(
            verifier.verify(&parts.join(".")).is_err(),
            "a tampered token"
        );
    }

    /// Code Mode and hands tokens share a key but not an audience: each
    /// verifier, derived or loaded from the public key, accepts only its own.
    #[test]
    fn hands_and_code_mode_tokens_need_their_own_verifier() {
        let (private, public) = testing::pair();
        let signer = TurnTokenSigner::from_pem(private.as_bytes()).expect("signer");
        let (codemode, codemode_claims) = signer.sign(&grant(), now()).expect("sign");
        let (hands, hands_claims) = signer
            .sign_for(&grant(), now(), HANDS_AUDIENCE)
            .expect("sign hands token");
        assert_eq!(hands_claims.aud, HANDS_AUDIENCE);
        assert_eq!(hands_claims.exp - hands_claims.iat, TTL_SECS);
        let codemode_verifiers = [
            signer.verifier_for(AUDIENCE),
            TurnTokenVerifier::from_pem(public.as_bytes()).expect("verifier"),
        ];
        let hands_verifiers = [
            signer.verifier_for(HANDS_AUDIENCE),
            TurnTokenVerifier::from_pem_for(public.as_bytes(), HANDS_AUDIENCE).expect("verifier"),
        ];
        for verifier in &codemode_verifiers {
            assert_eq!(verifier.verify(&codemode).expect("verify"), codemode_claims);
            assert!(verifier.verify(&hands).is_err());
        }
        for verifier in &hands_verifiers {
            assert_eq!(verifier.verify(&hands).expect("verify"), hands_claims);
            assert!(verifier.verify(&codemode).is_err());
        }
    }

    #[test]
    fn parses_bearer_headers() {
        assert_eq!(bearer("Bearer abc"), Some("abc"));
        assert_eq!(bearer("Bearer "), None);
        assert_eq!(bearer("Basic abc"), None);
    }

    #[test]
    fn brain_request_tokens_round_trip_and_do_not_cross_audiences() {
        let (private, public) = testing::pair();
        let signer = TurnTokenSigner::from_pem(private.as_bytes()).expect("signer");
        let verifier = TurnTokenVerifier::from_pem(public.as_bytes()).expect("verifier");

        let thread = "slack:T1:C1:1.2";
        let (brain_token, claims) = signer.sign_brain_request(thread, now()).expect("sign");
        assert_eq!(
            verifier
                .verify_brain_request(&brain_token, thread)
                .expect("verify"),
            claims
        );
        assert_eq!(claims.exp - claims.iat, BRAIN_TTL_SECS);

        // Wrong thread is rejected.
        assert!(
            verifier
                .verify_brain_request(&brain_token, "slack:T1:C1:other")
                .is_err()
        );
        // Expired token is rejected.
        let (expired, _) = signer
            .sign_brain_request(thread, now() - BRAIN_TTL_SECS - 120)
            .expect("sign");
        assert!(verifier.verify_brain_request(&expired, thread).is_err());
        // Future-dated iat beyond leeway is rejected.
        let (future, _) = signer
            .sign_brain_request(thread, now() + LEEWAY_SECS as i64 + 60)
            .expect("sign");
        assert!(verifier.verify_brain_request(&future, thread).is_err());

        // Cross-audience isolation: a brain request token is never a Code Mode
        // turn token, and a Code Mode turn token is never a brain request token.
        assert!(verifier.verify(&brain_token).is_err());
        let (turn_token, _) = signer.sign(&grant(), now()).expect("sign");
        assert!(verifier.verify_brain_request(&turn_token, thread).is_err());
    }

    #[test]
    fn signs_es384_by_default_and_supports_legacy_ed25519_and_multi_key_rotation() {
        let (p384_priv, p384_pub) = testing::pair();
        let (ed_priv, ed_pub) = testing::ed25519_pair();
        let (other_priv, _) = testing::pair();

        let p384_signer = TurnTokenSigner::from_pem(p384_priv.as_bytes()).expect("p384 signer");
        let ed_signer = TurnTokenSigner::from_pem(ed_priv.as_bytes()).expect("ed25519 signer");
        let other_signer = TurnTokenSigner::from_pem(other_priv.as_bytes()).expect("other signer");

        let (p384_token, p384_claims) = p384_signer.sign(&grant(), now()).expect("sign p384");
        let (ed_token, ed_claims) = ed_signer.sign(&grant(), now()).expect("sign ed25519");
        let (other_token, _) = other_signer.sign(&grant(), now()).expect("sign other");

        assert_eq!(
            jsonwebtoken::decode_header(&p384_token).unwrap().alg,
            Algorithm::ES384
        );
        assert_eq!(
            jsonwebtoken::decode_header(&ed_token).unwrap().alg,
            Algorithm::EdDSA
        );

        // Single-key verifiers only accept their own algorithm and key.
        let p384_verifier = TurnTokenVerifier::from_pem(p384_pub.as_bytes()).expect("p384 pub");
        let ed_verifier = TurnTokenVerifier::from_pem(ed_pub.as_bytes()).expect("ed25519 pub");
        assert_eq!(p384_verifier.verify(&p384_token).unwrap(), p384_claims);
        assert!(p384_verifier.verify(&ed_token).is_err());
        assert_eq!(ed_verifier.verify(&ed_token).unwrap(), ed_claims);
        assert!(ed_verifier.verify(&p384_token).is_err());

        // Concatenated multi-PEM bundle accepts both during rotation, rejects others.
        let bundle = format!("{ed_pub}\n{p384_pub}");
        let bundle_verifier =
            TurnTokenVerifier::from_pem(bundle.as_bytes()).expect("multi-PEM verifier");
        assert_eq!(bundle_verifier.verify(&p384_token).unwrap(), p384_claims);
        assert_eq!(bundle_verifier.verify(&ed_token).unwrap(), ed_claims);
        assert!(bundle_verifier.verify(&other_token).is_err());

        // Signer-derived hands verifier extended with the public bundle accepts
        // pre-rotation Ed25519 hands tokens while still enforcing HANDS_AUDIENCE.
        let (ed_hands, ed_hands_claims) = ed_signer
            .sign_for(&grant(), now(), HANDS_AUDIENCE)
            .expect("sign ed hands");
        let (p384_hands, p384_hands_claims) = p384_signer
            .sign_for(&grant(), now(), HANDS_AUDIENCE)
            .expect("sign p384 hands");
        let hands_verifier = p384_signer
            .verifier_for(HANDS_AUDIENCE)
            .with_public_pem(bundle.as_bytes())
            .expect("hands bundle verifier");
        assert_eq!(hands_verifier.verify(&ed_hands).unwrap(), ed_hands_claims);
        assert_eq!(
            hands_verifier.verify(&p384_hands).unwrap(),
            p384_hands_claims
        );
        assert!(hands_verifier.verify(&ed_token).is_err());
        assert!(hands_verifier.verify(&p384_token).is_err());
    }

    #[test]
    fn rejects_p256_private_and_public_keys() {
        use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(
            &ECDSA_P256_SHA256_FIXED_SIGNING,
            &aws_lc_rs::rand::SystemRandom::new(),
        )
        .expect("generate p256");
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref())
            .expect("parse p256");
        let spki = pair.public_key().as_der().expect("spki");

        fn encode_pem(label: &str, der: &[u8]) -> String {
            const ALPHABET: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut b64 = String::new();
            for chunk in der.chunks(3) {
                let n = chunk
                    .iter()
                    .enumerate()
                    .fold(0u32, |n, (i, b)| n | (u32::from(*b) << (16 - 8 * i)));
                for i in 0..4 {
                    if i <= chunk.len() {
                        b64.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
                    } else {
                        b64.push('=');
                    }
                }
            }
            format!("-----BEGIN {label}-----\n{b64}\n-----END {label}-----\n")
        }

        let p256_priv = encode_pem("PRIVATE KEY", pkcs8.as_ref());
        let p256_pub = encode_pem("PUBLIC KEY", spki.as_ref());
        assert!(TurnTokenSigner::from_pem(p256_priv.as_bytes()).is_err());
        assert!(TurnTokenVerifier::from_pem(p256_pub.as_bytes()).is_err());
    }
}
