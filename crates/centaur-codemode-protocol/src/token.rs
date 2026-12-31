//! ML-DSA-44/65/87 (FIPS 204) and ES384 (ECDSA P-384) tokens signed by api-rs
//! (with legacy EdDSA / Ed25519 accepted during key rotation):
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

use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use aws_lc_rs::{
    digest::{SHA256, digest},
    encoding::AsDer,
    signature::{
        ECDSA_P384_SHA384_FIXED, ECDSA_P384_SHA384_FIXED_SIGNING, ED25519, EcdsaKeyPair,
        Ed25519KeyPair, KeyPair, ML_DSA_44, ML_DSA_44_SIGNING, ML_DSA_65, ML_DSA_65_SIGNING,
        ML_DSA_87, ML_DSA_87_SIGNING, ParsedPublicKey, PqdsaKeyPair,
    },
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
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

/// Supported JWS signing algorithms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SigningAlgorithm {
    MlDsa44,
    MlDsa65,
    MlDsa87,
    Es384,
    EdDsa,
}

impl SigningAlgorithm {
    /// The JOSE `alg` header value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MlDsa44 => "ML-DSA-44",
            Self::MlDsa65 => "ML-DSA-65",
            Self::MlDsa87 => "ML-DSA-87",
            Self::Es384 => "ES384",
            Self::EdDsa => "EdDSA",
        }
    }

    fn from_alg_name(name: &str) -> Option<Self> {
        match name {
            "ML-DSA-44" => Some(Self::MlDsa44),
            "ML-DSA-65" => Some(Self::MlDsa65),
            "ML-DSA-87" => Some(Self::MlDsa87),
            "ES384" => Some(Self::Es384),
            "EdDSA" => Some(Self::EdDsa),
            _ => None,
        }
    }

    fn jwt_algorithm(self) -> Option<Algorithm> {
        match self {
            Self::Es384 => Some(Algorithm::ES384),
            Self::EdDsa => Some(Algorithm::EdDSA),
            Self::MlDsa44 | Self::MlDsa65 | Self::MlDsa87 => None,
        }
    }
}

#[derive(Clone)]
enum VerifyingKeyInner {
    Pq(Arc<ParsedPublicKey>),
    Jwt(DecodingKey),
}

#[derive(Clone)]
struct VerifyingKey {
    algorithm: SigningAlgorithm,
    inner: VerifyingKeyInner,
}

#[derive(Clone)]
enum SigningKeyInner {
    Pq(PqdsaKeyPair),
    Jwt(EncodingKey),
}

/// Asymmetric JWT signing key supporting ML-DSA-44/65/87 (FIPS 204), ECDSA
/// P-384 (`ES384`), and legacy Ed25519 (`EdDSA`) during key rotation.
#[derive(Clone)]
pub struct SigningKey {
    algorithm: SigningAlgorithm,
    kid: String,
    inner: SigningKeyInner,
    public: VerifyingKey,
}

impl std::fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SigningKey")
            .field("algorithm", &self.algorithm)
            .field("kid", &self.kid)
            .finish_non_exhaustive()
    }
}

fn spki_kid(spki_der: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(digest(&SHA256, spki_der).as_ref())
}

impl SigningKey {
    /// Parse a single PKCS#8 PEM ML-DSA-44/65/87, ECDSA P-384, or legacy Ed25519
    /// private key. Other curves (including P-256) and key types are rejected.
    /// Error messages never echo PEM contents.
    pub fn from_pem(pem_bytes: &[u8]) -> Result<Self, TokenError> {
        let text = std::str::from_utf8(pem_bytes)
            .map_err(|_| TokenError::Key("malformed PRIVATE KEY PEM".to_owned()))?;
        let blocks = pem::parse_many(text)
            .map_err(|_| TokenError::Key("malformed PRIVATE KEY PEM".to_owned()))?;
        if blocks.len() != 1 || text.matches("-----BEGIN ").count() != 1 {
            return Err(TokenError::Key(
                "expected exactly one PKCS#8 PRIVATE KEY PEM block".to_owned(),
            ));
        }
        let Some((_, tail)) = text.rsplit_once("-----END PRIVATE KEY-----") else {
            return Err(TokenError::Key(
                "expected PKCS#8 PRIVATE KEY PEM".to_owned(),
            ));
        };
        if !tail.trim().is_empty() {
            return Err(TokenError::Key(
                "trailing data after PRIVATE KEY PEM".to_owned(),
            ));
        }
        let parsed = &blocks[0];
        if parsed.tag() != "PRIVATE KEY" {
            return Err(TokenError::Key(
                "expected PKCS#8 PRIVATE KEY PEM".to_owned(),
            ));
        }
        let der = parsed.contents();

        for (alg, signing_alg, verify_alg) in [
            (SigningAlgorithm::MlDsa65, &ML_DSA_65_SIGNING, &ML_DSA_65),
            (SigningAlgorithm::MlDsa87, &ML_DSA_87_SIGNING, &ML_DSA_87),
            (SigningAlgorithm::MlDsa44, &ML_DSA_44_SIGNING, &ML_DSA_44),
        ] {
            if let Ok(pair) = PqdsaKeyPair::from_pkcs8(signing_alg, der) {
                let spki = pair.public_key().as_der().map_err(|_| {
                    TokenError::Key("failed to derive ML-DSA public key".to_owned())
                })?;
                let parsed_pub = ParsedPublicKey::new(verify_alg, spki.as_ref())
                    .map_err(|_| TokenError::Key("failed to parse ML-DSA public key".to_owned()))?;
                let kid = spki_kid(spki.as_ref());
                return Ok(Self {
                    algorithm: alg,
                    kid,
                    inner: SigningKeyInner::Pq(pair),
                    public: VerifyingKey {
                        algorithm: alg,
                        inner: VerifyingKeyInner::Pq(Arc::new(parsed_pub)),
                    },
                });
            }
        }

        if let Ok(key) = EncodingKey::from_ec_pem(pem_bytes) {
            let pair =
                EcdsaKeyPair::from_pkcs8(&ECDSA_P384_SHA384_FIXED_SIGNING, key.as_bytes())
                    .map_err(|_| TokenError::Key("expected P-384 ECDSA private key".to_owned()))?;
            let spki = pair
                .public_key()
                .as_der()
                .map_err(|_| TokenError::Key("failed to derive P-384 public key".to_owned()))?;
            let kid = spki_kid(spki.as_ref());
            return Ok(Self {
                algorithm: SigningAlgorithm::Es384,
                kid,
                inner: SigningKeyInner::Jwt(key),
                public: VerifyingKey {
                    algorithm: SigningAlgorithm::Es384,
                    inner: VerifyingKeyInner::Jwt(DecodingKey::from_ec_der(spki.as_ref())),
                },
            });
        }

        let key = EncodingKey::from_ed_pem(pem_bytes).map_err(|_| {
            TokenError::Key(
                "expected ML-DSA-44/65/87, P-384 ECDSA, or Ed25519 private key".to_owned(),
            )
        })?;
        let pair = Ed25519KeyPair::from_pkcs8(key.as_bytes())
            .map_err(|_| TokenError::Key("invalid Ed25519 private key".to_owned()))?;
        let public_der = pair
            .public_key()
            .as_der()
            .map_err(|_| TokenError::Key("failed to derive Ed25519 public key".to_owned()))?;
        let kid = spki_kid(public_der.as_ref());
        Ok(Self {
            algorithm: SigningAlgorithm::EdDsa,
            kid,
            inner: SigningKeyInner::Jwt(key),
            public: VerifyingKey {
                algorithm: SigningAlgorithm::EdDsa,
                inner: VerifyingKeyInner::Jwt(DecodingKey::from_ed_der(public_der.as_ref())),
            },
        })
    }

    /// The JOSE `alg` this key signs with.
    #[must_use]
    pub fn algorithm(&self) -> SigningAlgorithm {
        self.algorithm
    }

    /// Base64url-encoded SHA-256 thumbprint of this key's SPKI DER.
    #[must_use]
    pub fn kid(&self) -> &str {
        &self.kid
    }

    /// Encode and sign `claims` with `typ: Some("JWT")`.
    pub fn encode<T: Serialize>(&self, claims: &T) -> Result<String, TokenError> {
        self.encode_with_typ(Some("JWT"), claims)
    }

    /// Encode and sign `claims` with an optional JOSE `typ` header.
    pub fn encode_with_typ<T: Serialize>(
        &self,
        typ: Option<&str>,
        claims: &T,
    ) -> Result<String, TokenError> {
        match &self.inner {
            SigningKeyInner::Pq(pair) => {
                #[derive(Serialize)]
                struct PqHeader<'a> {
                    #[serde(skip_serializing_if = "Option::is_none")]
                    typ: Option<&'a str>,
                    alg: &'static str,
                    kid: &'a str,
                }
                let header_json = serde_json::to_vec(&PqHeader {
                    typ,
                    alg: self.algorithm.as_str(),
                    kid: &self.kid,
                })
                .map_err(|error| TokenError::Sign(error.to_string()))?;
                let payload_json = serde_json::to_vec(claims)
                    .map_err(|error| TokenError::Sign(error.to_string()))?;
                let signing_input = format!(
                    "{}.{}",
                    URL_SAFE_NO_PAD.encode(header_json),
                    URL_SAFE_NO_PAD.encode(payload_json),
                );
                let mut signature = vec![0u8; pair.algorithm().signature_len()];
                let sig_len = pair
                    .sign(signing_input.as_bytes(), &mut signature)
                    .map_err(|error| TokenError::Sign(error.to_string()))?;
                signature.truncate(sig_len);
                Ok(format!(
                    "{signing_input}.{}",
                    URL_SAFE_NO_PAD.encode(&signature)
                ))
            }
            SigningKeyInner::Jwt(key) => {
                let alg = self
                    .algorithm
                    .jwt_algorithm()
                    .ok_or_else(|| TokenError::Sign("unexpected JWT algorithm".to_owned()))?;
                let mut header = Header::new(alg);
                header.typ = typ.map(str::to_owned);
                header.kid = Some(self.kid.clone());
                jsonwebtoken::encode(&header, claims, key)
                    .map_err(|error| TokenError::Sign(error.to_string()))
            }
        }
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
        let token = self.signing.encode(&claims)?;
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
        let token = self.signing.encode(&claims)?;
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
        let keys = parse_public_key_pems(pem)?;
        Ok(Self {
            keys,
            audience: audience.to_owned(),
        })
    }

    /// Append one or more concatenated SPKI PEM public keys to this verifier
    /// (for example, adding a pre-rotation public key bundle to a
    /// signer-derived verifier).
    pub fn with_public_pem(mut self, pem: &[u8]) -> Result<Self, TokenError> {
        self.keys.extend(parse_public_key_pems(pem)?);
        Ok(self)
    }

    fn decode_claims<T: DeserializeOwned>(
        &self,
        token: &str,
        audience: &str,
        required_claims: &[&str],
    ) -> Result<T, TokenError> {
        if token.bytes().filter(|&b| b == b'.').count() != 2 {
            return Err(TokenError::Invalid("malformed JWT".to_owned()));
        }
        let (signing_input, sig_b64) = token
            .rsplit_once('.')
            .ok_or_else(|| TokenError::Invalid("malformed JWT".to_owned()))?;
        let (header_b64, payload_b64) = signing_input
            .split_once('.')
            .ok_or_else(|| TokenError::Invalid("malformed JWT".to_owned()))?;

        #[derive(Deserialize)]
        struct RawHeader {
            alg: String,
            #[serde(default)]
            crit: Option<serde_json::Value>,
        }
        let header_bytes = URL_SAFE_NO_PAD
            .decode(header_b64)
            .map_err(|_| TokenError::Invalid("invalid JWT header encoding".to_owned()))?;
        let raw_header: RawHeader = serde_json::from_slice(&header_bytes)
            .map_err(|error| TokenError::Invalid(error.to_string()))?;
        if raw_header.crit.is_some() {
            return Err(TokenError::Invalid(
                "unsupported crit header parameter".to_owned(),
            ));
        }
        let alg = SigningAlgorithm::from_alg_name(&raw_header.alg).ok_or_else(|| {
            TokenError::Invalid(format!("unsupported token algorithm {:?}", raw_header.alg))
        })?;

        if let Some(jwt_alg) = alg.jwt_algorithm() {
            let mut last_error = None;
            let mut matched_algorithm = false;
            for key in &self.keys {
                if key.algorithm != alg {
                    continue;
                }
                let VerifyingKeyInner::Jwt(decoding_key) = &key.inner else {
                    continue;
                };
                matched_algorithm = true;
                let mut validation = Validation::new(jwt_alg);
                validation.set_issuer(&[ISSUER]);
                validation.set_audience(&[audience]);
                validation.set_required_spec_claims(required_claims);
                validation.leeway = LEEWAY_SECS;
                match jsonwebtoken::decode::<T>(token, decoding_key, &validation) {
                    Ok(data) => return Ok(data.claims),
                    Err(error) => {
                        if *error.kind() != jsonwebtoken::errors::ErrorKind::InvalidSignature {
                            return Err(TokenError::Invalid(error.to_string()));
                        }
                        last_error = Some(error);
                    }
                }
            }
            if !matched_algorithm {
                return Err(TokenError::Invalid(format!(
                    "token algorithm {:?} does not match any configured key",
                    alg.as_str()
                )));
            }
            return Err(TokenError::Invalid(
                last_error
                    .map(|error| error.to_string())
                    .unwrap_or_else(|| "signature verification failed".to_owned()),
            ));
        }

        // ML-DSA (FIPS 204) verification via aws-lc-rs.
        let sig_bytes = URL_SAFE_NO_PAD
            .decode(sig_b64)
            .map_err(|_| TokenError::Invalid("invalid JWT signature encoding".to_owned()))?;
        let mut matched_algorithm = false;
        let mut verified = false;
        for key in &self.keys {
            if key.algorithm != alg {
                continue;
            }
            let VerifyingKeyInner::Pq(parsed_key) = &key.inner else {
                continue;
            };
            matched_algorithm = true;
            if parsed_key
                .verify_sig(signing_input.as_bytes(), &sig_bytes)
                .is_ok()
            {
                verified = true;
                break;
            }
        }
        if !matched_algorithm {
            return Err(TokenError::Invalid(format!(
                "token algorithm {:?} does not match any configured key",
                alg.as_str()
            )));
        }
        if !verified {
            return Err(TokenError::Invalid("InvalidSignature".to_owned()));
        }

        let payload_bytes = URL_SAFE_NO_PAD
            .decode(payload_b64)
            .map_err(|_| TokenError::Invalid("invalid JWT payload encoding".to_owned()))?;
        let raw_claims: serde_json::Value = serde_json::from_slice(&payload_bytes)
            .map_err(|error| TokenError::Invalid(error.to_string()))?;
        validate_pq_standard_claims(&raw_claims, audience, required_claims)?;
        serde_json::from_value(raw_claims).map_err(|error| TokenError::Invalid(error.to_string()))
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

fn parse_public_key_pems(input: &[u8]) -> Result<Vec<VerifyingKey>, TokenError> {
    let text = std::str::from_utf8(input)
        .map_err(|_| TokenError::Key("malformed PUBLIC KEY PEM".to_owned()))?;
    if text.starts_with('﻿') || text.contains('﻿') {
        return Err(TokenError::Key(
            "unexpected UTF-8 BOM in PUBLIC KEY PEM".to_owned(),
        ));
    }
    let blocks = pem::parse_many(text)
        .map_err(|_| TokenError::Key("malformed PUBLIC KEY PEM".to_owned()))?;
    if blocks.is_empty() {
        return Err(TokenError::Key("no PUBLIC KEY PEM blocks found".to_owned()));
    }
    if text.matches("-----BEGIN ").count() != blocks.len() {
        return Err(TokenError::Key(
            "malformed or truncated block in PUBLIC KEY PEM".to_owned(),
        ));
    }
    let Some((_, tail)) = text.rsplit_once("-----END PUBLIC KEY-----") else {
        return Err(TokenError::Key("malformed PUBLIC KEY PEM block".to_owned()));
    };
    if !tail.trim().is_empty() {
        return Err(TokenError::Key(
            "trailing data after PUBLIC KEY PEM".to_owned(),
        ));
    }
    let mut keys = Vec::with_capacity(blocks.len());
    for (index, block) in blocks.into_iter().enumerate() {
        if block.tag() != "PUBLIC KEY" {
            return Err(TokenError::Key(format!(
                "PEM block {index} is not a PUBLIC KEY block"
            )));
        }
        keys.push(
            parse_verifying_key(block.contents())
                .map_err(|error| TokenError::Key(format!("PEM block {index}: {error}")))?,
        );
    }
    Ok(keys)
}

fn validate_pq_standard_claims(
    claims: &serde_json::Value,
    expected_audience: &str,
    required_claims: &[&str],
) -> Result<(), TokenError> {
    let obj = claims
        .as_object()
        .ok_or_else(|| TokenError::Invalid("claims must be a JSON object".to_owned()))?;
    for required in required_claims {
        if !obj.contains_key(*required) {
            return Err(TokenError::Invalid(format!(
                "MissingRequiredClaim({required})"
            )));
        }
    }
    if obj.get("iss").and_then(serde_json::Value::as_str) != Some(ISSUER) {
        return Err(TokenError::Invalid("InvalidIssuer".to_owned()));
    }
    let aud_ok = match obj.get("aud") {
        Some(serde_json::Value::String(s)) => s == expected_audience,
        Some(serde_json::Value::Array(arr)) => {
            arr.iter().any(|v| v.as_str() == Some(expected_audience))
        }
        _ => false,
    };
    if !aud_ok {
        return Err(TokenError::Invalid("InvalidAudience".to_owned()));
    }
    let exp = obj
        .get("exp")
        .and_then(serde_json::Value::as_i64)
        .ok_or_else(|| TokenError::Invalid("InvalidExp".to_owned()))?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| TokenError::Invalid(format!("system clock before epoch: {error}")))?
        .as_secs() as i64;
    if exp.saturating_add(LEEWAY_SECS as i64) < now {
        return Err(TokenError::Invalid("ExpiredSignature".to_owned()));
    }
    Ok(())
}

fn parse_verifying_key(spki_der: &[u8]) -> Result<VerifyingKey, TokenError> {
    for (alg, verify_alg) in [
        (SigningAlgorithm::MlDsa65, &ML_DSA_65),
        (SigningAlgorithm::MlDsa87, &ML_DSA_87),
        (SigningAlgorithm::MlDsa44, &ML_DSA_44),
    ] {
        if let Ok(parsed) = ParsedPublicKey::new(verify_alg, spki_der)
            && parsed.as_der().is_ok_and(|der| der.as_ref() == spki_der)
        {
            return Ok(VerifyingKey {
                algorithm: alg,
                inner: VerifyingKeyInner::Pq(Arc::new(parsed)),
            });
        }
    }
    if let Ok(parsed) = ParsedPublicKey::new(&ECDSA_P384_SHA384_FIXED, spki_der)
        && parsed.as_der().is_ok_and(|der| der.as_ref() == spki_der)
    {
        return Ok(VerifyingKey {
            algorithm: SigningAlgorithm::Es384,
            inner: VerifyingKeyInner::Jwt(DecodingKey::from_ec_der(spki_der)),
        });
    }
    if let Ok(parsed) = ParsedPublicKey::new(&ED25519, spki_der)
        && parsed.as_der().is_ok_and(|der| der.as_ref() == spki_der)
    {
        return Ok(VerifyingKey {
            algorithm: SigningAlgorithm::EdDsa,
            inner: VerifyingKeyInner::Jwt(DecodingKey::from_ed_der(spki_der)),
        });
    }
    Err(TokenError::Key(
        "expected canonical ML-DSA-44/65/87, P-384 ECDSA, or Ed25519 SPKI public key".to_owned(),
    ))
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

    /// A fresh (private PEM, public PEM) ML-DSA-65 (FIPS 204) pair.
    #[must_use]
    pub fn mldsa65_pair() -> (String, String) {
        mldsa_pair(&aws_lc_rs::signature::ML_DSA_65_SIGNING)
    }

    /// A fresh (private PEM, public PEM) ML-DSA pair for any FIPS 204 parameter set.
    #[must_use]
    pub fn mldsa_pair(
        alg: &'static aws_lc_rs::signature::PqdsaSigningAlgorithm,
    ) -> (String, String) {
        let pair = aws_lc_rs::signature::PqdsaKeyPair::generate(alg).expect("generate ML-DSA key");
        let pkcs8 = pair.private_key().as_der().expect("ML-DSA pkcs8");
        let spki = pair.public_key().as_der().expect("ML-DSA spki");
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

        // Leading/inter-block comments are accepted; BOM, truncated blocks,
        // trailing garbage, and raw non-SPKI blobs are rejected to match iron-proxy.
        let annotated = format!("# rotated key bundle\n{ed_pub}\n# new key\n{p384_pub}");
        let annotated_verifier =
            TurnTokenVerifier::from_pem(annotated.as_bytes()).expect("annotated bundle");
        assert_eq!(annotated_verifier.verify(&p384_token).unwrap(), p384_claims);
        assert_eq!(annotated_verifier.verify(&ed_token).unwrap(), ed_claims);

        let with_bom = format!("\u{feff}{p384_pub}");
        assert!(TurnTokenVerifier::from_pem(with_bom.as_bytes()).is_err());

        let truncated = format!("{ed_pub}\n-----BEGIN PUBLIC KEY-----\nAAAA");
        assert!(TurnTokenVerifier::from_pem(truncated.as_bytes()).is_err());

        let trailing = format!("{p384_pub}\ntrailing garbage");
        assert!(TurnTokenVerifier::from_pem(trailing.as_bytes()).is_err());

        let raw_32 = format!(
            "-----BEGIN PUBLIC KEY-----\n{}\n-----END PUBLIC KEY-----\n",
            base64::engine::general_purpose::STANDARD.encode([0u8; 32])
        );
        assert!(TurnTokenVerifier::from_pem(raw_32.as_bytes()).is_err());

        // Malformed private key with a stray blank line must not leak key material in errors.
        let key_lines: Vec<&str> = ed_priv.lines().collect();
        let blank_line_priv = format!(
            "{}\n{}\n\n{}\n",
            key_lines[0],
            key_lines[1],
            key_lines[2..].join("\n")
        );
        let err = TurnTokenSigner::from_pem(blank_line_priv.as_bytes())
            .expect_err("blank-line private key must fail")
            .to_string();
        assert!(
            !err.contains(key_lines[1]),
            "error leaked private key base64: {err}"
        );

        // Multi-key verification preserves ExpiredSignature even when a non-matching
        // key of the same algorithm follows the signing key in the bundle.
        let (_, other_p384_pub) = testing::pair();
        let ordered_bundle = format!("{p384_pub}\n{other_p384_pub}");
        let ordered_verifier =
            TurnTokenVerifier::from_pem(ordered_bundle.as_bytes()).expect("ordered bundle");
        let (expired_p384, _) = p384_signer
            .sign(&grant(), now() - TTL_SECS - 120)
            .expect("sign expired");
        let err = ordered_verifier
            .verify(&expired_p384)
            .expect_err("expired token must fail");
        assert!(
            err.to_string().contains("ExpiredSignature"),
            "expected ExpiredSignature, got: {err}"
        );
    }

    #[test]
    fn signs_and_verifies_mldsa_44_65_87_and_mixed_pq_rotation_bundle() {
        for (alg, expected_name) in [
            (&ML_DSA_44_SIGNING, "ML-DSA-44"),
            (&ML_DSA_65_SIGNING, "ML-DSA-65"),
            (&ML_DSA_87_SIGNING, "ML-DSA-87"),
        ] {
            let (priv_pem, pub_pem) = testing::mldsa_pair(alg);
            let signer = TurnTokenSigner::from_pem(priv_pem.as_bytes()).expect("pq signer");
            let verifier = TurnTokenVerifier::from_pem(pub_pem.as_bytes()).expect("pq verifier");

            let (token, claims) = signer.sign(&grant(), now()).expect("sign pq");
            let header_json: serde_json::Value = serde_json::from_slice(
                &URL_SAFE_NO_PAD
                    .decode(token.split('.').next().unwrap())
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(header_json["alg"], expected_name);
            assert_eq!(verifier.verify(&token).expect("verify pq"), claims);
            assert_eq!(
                signer
                    .verifier_for(AUDIENCE)
                    .verify(&token)
                    .expect("self verify"),
                claims
            );

            // Tampering and expiry fail closed.
            let mut parts: Vec<String> = token.split('.').map(str::to_owned).collect();
            parts[1] = parts[1].chars().rev().collect();
            assert!(verifier.verify(&parts.join(".")).is_err());

            let (expired, _) = signer
                .sign(&grant(), now() - TTL_SECS - 120)
                .expect("sign expired pq");
            let err = verifier.verify(&expired).expect_err("expired pq");
            assert!(err.to_string().contains("ExpiredSignature"), "{err}");

            // Brain request token round-trip & audience isolation.
            let (brain_tok, brain_claims) = signer
                .sign_brain_request("slack:T1:C1:1.2", now())
                .expect("sign pq brain");
            assert_eq!(
                verifier
                    .verify_brain_request(&brain_tok, "slack:T1:C1:1.2")
                    .expect("verify pq brain"),
                brain_claims
            );
            assert!(verifier.verify(&brain_tok).is_err());
            assert!(
                verifier
                    .verify_brain_request(&token, "slack:T1:C1:1.2")
                    .is_err()
            );
        }

        // Mixed 3-algorithm rotation bundle: Ed25519 + ES384 + ML-DSA-65.
        let (ed_priv, ed_pub) = testing::ed25519_pair();
        let (p384_priv, p384_pub) = testing::pair();
        let (pq_priv, pq_pub) = testing::mldsa65_pair();
        let bundle = format!("{ed_pub}\n{p384_pub}\n{pq_pub}");
        let verifier = TurnTokenVerifier::from_pem(bundle.as_bytes()).expect("mixed bundle");

        for priv_pem in [ed_priv, p384_priv, pq_priv] {
            let signer = TurnTokenSigner::from_pem(priv_pem.as_bytes()).expect("signer");
            let (tok, claims) = signer.sign(&grant(), now()).expect("sign");
            assert_eq!(verifier.verify(&tok).expect("verify"), claims);
        }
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
