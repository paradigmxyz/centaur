//! EdDSA (Ed25519) tokens signed by api-rs:
//!
//! - **Turn tokens** (`aud = "centaur-codemode"`): what a turn may do with Code
//!   Mode, minted after resolving the session's principal and tool policy.
//! - **Brain request tokens** (`aud = "centaur-brain"`): short-lived,
//!   thread-scoped bearer tokens authenticating api-rs calls to
//!   `centaur-brain`'s `/v1/threads/*` routes.
//!
//! Only api-rs holds the private key. Everything else holds only the public
//! key, so they can verify tokens but never mint them.

use std::time::{SystemTime, UNIX_EPOCH};

use aws_lc_rs::{
    encoding::AsDer,
    signature::{Ed25519KeyPair, KeyPair},
};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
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
    /// `slack_dm` principal comes first and the bot's principal layers below.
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

/// Mints turn tokens. Only api-rs constructs one.
#[derive(Clone)]
pub struct TurnTokenSigner {
    key: EncodingKey,
    /// The public half, so api-rs can verify the tokens it mints without a
    /// second copy of the key pair.
    public: DecodingKey,
}

impl std::fmt::Debug for TurnTokenSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TurnTokenSigner(..)")
    }
}

impl TurnTokenSigner {
    /// From a PKCS#8 PEM Ed25519 private key.
    pub fn from_pem(pem: &[u8]) -> Result<Self, TokenError> {
        let key =
            EncodingKey::from_ed_pem(pem).map_err(|error| TokenError::Key(error.to_string()))?;
        let pair = Ed25519KeyPair::from_pkcs8(key.as_bytes())
            .map_err(|error| TokenError::Key(error.to_string()))?;
        let public_der = pair
            .public_key()
            .as_der()
            .map_err(|error| TokenError::Key(error.to_string()))?;
        Ok(Self {
            key,
            public: DecodingKey::from_ed_der(public_der.as_ref()),
        })
    }

    /// A verifier that accepts only tokens this signer minted for `audience`.
    #[must_use]
    pub fn verifier_for(&self, audience: &str) -> TurnTokenVerifier {
        TurnTokenVerifier {
            key: self.public.clone(),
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
        let token = jsonwebtoken::encode(&Header::new(Algorithm::EdDSA), &claims, &self.key)
            .map_err(|error| TokenError::Sign(error.to_string()))?;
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
        let token = jsonwebtoken::encode(&Header::new(Algorithm::EdDSA), &claims, &self.key)
            .map_err(|error| TokenError::Sign(error.to_string()))?;
        Ok((token, claims))
    }
}

/// Verifies turn tokens: the brain, the executor and proxy-sync.
#[derive(Clone)]
pub struct TurnTokenVerifier {
    key: DecodingKey,
    audience: String,
}

impl std::fmt::Debug for TurnTokenVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TurnTokenVerifier(..)")
    }
}

impl TurnTokenVerifier {
    /// From an SPKI PEM Ed25519 public key, accepting Code Mode turn tokens.
    pub fn from_pem(pem: &[u8]) -> Result<Self, TokenError> {
        Self::from_pem_for(pem, AUDIENCE)
    }

    /// From an SPKI PEM Ed25519 public key, accepting only tokens minted for
    /// `audience`.
    pub fn from_pem_for(pem: &[u8], audience: &str) -> Result<Self, TokenError> {
        DecodingKey::from_ed_pem(pem)
            .map(|key| Self {
                key,
                audience: audience.to_owned(),
            })
            .map_err(|error| TokenError::Key(error.to_string()))
    }

    /// Verify the signature, issuer, audience and expiry, and return the claims.
    pub fn verify(&self, token: &str) -> Result<TurnClaims, TokenError> {
        let mut validation = Validation::new(Algorithm::EdDSA);
        validation.set_issuer(&[ISSUER]);
        validation.set_audience(&[self.audience.as_str()]);
        validation.set_required_spec_claims(&["iss", "aud", "exp", "sub"]);
        validation.leeway = LEEWAY_SECS;
        let data = jsonwebtoken::decode::<TurnClaims>(token, &self.key, &validation)
            .map_err(|error| TokenError::Invalid(error.to_string()))?;
        if data.claims.sub.trim().is_empty() {
            return Err(TokenError::Invalid(
                "the token names no principal".to_owned(),
            ));
        }
        Ok(data.claims)
    }

    /// Verify a brain request token's signature, issuer, audience, issued-at
    /// bound, and expiry, and check that it was minted for `thread_key`.
    pub fn verify_brain_request(
        &self,
        token: &str,
        thread_key: &str,
    ) -> Result<BrainRequestClaims, TokenError> {
        let mut validation = Validation::new(Algorithm::EdDSA);
        validation.set_issuer(&[ISSUER]);
        validation.set_audience(&[BRAIN_AUDIENCE]);
        validation.set_required_spec_claims(&["iss", "aud", "exp"]);
        validation.leeway = LEEWAY_SECS;
        let data = jsonwebtoken::decode::<BrainRequestClaims>(token, &self.key, &validation)
            .map_err(|error| TokenError::Invalid(error.to_string()))?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| TokenError::Invalid(format!("system clock before epoch: {error}")))?
            .as_secs() as i64;
        if data.claims.iat > now + LEEWAY_SECS as i64 {
            return Err(TokenError::Invalid(
                "the token was issued in the future".to_owned(),
            ));
        }
        if data.claims.thread_key != thread_key {
            return Err(TokenError::Invalid(
                "the token was minted for another thread".to_owned(),
            ));
        }
        Ok(data.claims)
    }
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
        signature::{Ed25519KeyPair, KeyPair},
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

    /// A fresh (private PEM, public PEM) Ed25519 pair.
    #[must_use]
    pub fn pair() -> (String, String) {
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&aws_lc_rs::rand::SystemRandom::new())
            .expect("generate key");
        let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("parse key");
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
}
