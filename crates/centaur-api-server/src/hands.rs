//! Turn-token-authenticated lease API for nanocode brain hands.

use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, header},
};
use centaur_codemode_protocol::token::{TurnClaims, TurnTokenSigner, TurnTokenVerifier, bearer};
use centaur_hands::{HandLease, HandPool, LeaseExpiry, LeaseRequest};

use crate::{ApiError, AppState};

/// The hand pool, the verifier for hands-audience tokens that authorize leases,
/// and the signer used to mint principal-only `egress_only` tokens for the
/// leased hand's loopback proxy.
#[derive(Clone)]
pub struct HandsRuntime {
    pool: Arc<HandPool>,
    verifier: TurnTokenVerifier,
    signer: TurnTokenSigner,
}

impl HandsRuntime {
    /// Build with a hands-audience verifier (derived from api-rs's signing key
    /// and optionally extended with `CENTAUR_CODEMODE_TOKEN_PUBLIC_KEY`) and the
    /// signer that mints principal-only egress tokens for checked-out hands.
    #[must_use]
    pub fn new(pool: Arc<HandPool>, verifier: TurnTokenVerifier, signer: TurnTokenSigner) -> Self {
        Self {
            pool,
            verifier,
            signer,
        }
    }

    pub fn spawn_background(&self) {
        self.pool.clone().spawn_background();
    }

    fn claims(&self, headers: &HeaderMap) -> Result<TurnClaims, ApiError> {
        let value = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| ApiError::Unauthorized("a turn token is required".to_owned()))?;
        let token = bearer(value)
            .ok_or_else(|| ApiError::Unauthorized("a bearer turn token is required".to_owned()))?;
        self.verifier
            .verify(token)
            .map_err(|_| ApiError::Unauthorized("invalid turn token".to_owned()))
    }

    /// Mint a principal-only, egress-only token for the hand's loopback proxy.
    /// Deliberately excludes `requester` and `fallback_principal` so a
    /// shared-channel hand never carries one user's credentials across turns.
    fn mint_egress_token(&self, principal: &str, claims: &TurnClaims) -> Result<String, ApiError> {
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| ApiError::Internal(format!("system clock before epoch: {error}")))?
            .as_secs() as i64;
        let (token, _) = self
            .signer
            .sign_egress_only(
                principal,
                &claims.thread_key,
                &claims.execution_id,
                now_unix,
            )
            .map_err(|error| {
                ApiError::Internal(format!("failed to mint hand egress token: {error}"))
            })?;
        Ok(token)
    }

    async fn checkout(&self, headers: &HeaderMap) -> Result<HandLease, ApiError> {
        let claims = self.claims(headers)?;
        let mut lease = self
            .pool
            .lease(LeaseRequest {
                thread_key: &claims.thread_key,
                principal: claims.principal(),
            })
            .await?;
        lease.egress_token = Some(self.mint_egress_token(&lease.principal, &claims)?);
        Ok(lease)
    }

    async fn touch(&self, headers: &HeaderMap, lease_id: &str) -> Result<LeaseExpiry, ApiError> {
        let claims = self.claims(headers)?;
        let mut expiry = self
            .pool
            .touch(lease_id, &claims.thread_key, claims.principal())
            .await?;
        expiry.egress_token = Some(self.mint_egress_token(claims.principal(), &claims)?);
        Ok(expiry)
    }
}

/// Check out the token's thread's hand. Identity comes only from the token;
/// the request has no body.
pub(crate) async fn create_hand_lease(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<HandLease>, ApiError> {
    let hands = hands(&state)?;
    let lease = hands.checkout(&headers).await?;
    Ok(Json(lease))
}

/// Count a lease as used: push its expiry out. An expired or unknown lease is
/// 404 and stays gone.
pub(crate) async fn touch_hand_lease(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(lease_id): Path<String>,
) -> Result<Json<LeaseExpiry>, ApiError> {
    let hands = hands(&state)?;
    let expiry = hands.touch(&headers, &lease_id).await?;
    Ok(Json(expiry))
}

/// The routes exist only when hands are enabled, so a missing runtime means
/// api-rs is still starting: a retryable 503, never a 404 that a caller could
/// read as "this lease is gone".
fn hands(state: &AppState) -> Result<HandsRuntime, ApiError> {
    state
        .hands()
        .ok_or_else(|| ApiError::ServiceUnavailable("api-rs is still starting".to_owned()))
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, sync::Mutex, time::Duration};

    use async_trait::async_trait;
    use axum::http::HeaderValue;
    use centaur_codemode_protocol::token::{
        AUDIENCE, HANDS_AUDIENCE, ToolPolicy, TurnGrant, TurnTokenSigner, TurnTokenVerifier,
        testing,
    };
    use centaur_hands::{
        HandBox, HandInfra, HandObservation, HandPool, HandPoolConfig, HandStore, HandsResult,
        LeaseClaim,
    };
    use time::OffsetDateTime;

    use super::*;

    struct SingleReadyStore(Mutex<Vec<HandBox>>);

    impl SingleReadyStore {
        fn with_ready(id: &str) -> Self {
            let now = OffsetDateTime::now_utc();
            Self(Mutex::new(vec![HandBox {
                id: id.to_owned(),
                state: "ready".to_owned(),
                pod_ip: Some("10.0.0.42".to_owned()),
                iron_proxy_id: None,
                lease_id: None,
                thread_key: None,
                principal: None,
                lease_expires_at: None,
                created_at: now,
                updated_at: now,
            }]))
        }
    }

    #[async_trait]
    impl HandStore for SingleReadyStore {
        async fn list_all(&self) -> HandsResult<Vec<HandBox>> {
            Ok(self.0.lock().unwrap().clone())
        }

        async fn find_thread_live(&self, thread_key: &str) -> HandsResult<Option<HandBox>> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .iter()
                .find(|row| {
                    row.thread_key.as_deref() == Some(thread_key)
                        && matches!(row.state.as_str(), "binding" | "leased")
                })
                .cloned())
        }

        async fn insert_creating(&self, _id: &str) -> HandsResult<HandBox> {
            unreachable!()
        }

        async fn mark_warming(&self, _id: &str) -> HandsResult<Option<HandBox>> {
            unreachable!()
        }

        async fn mark_ready(&self, _id: &str, _pod_ip: &str) -> HandsResult<Option<HandBox>> {
            unreachable!()
        }

        async fn claim_ready(&self, claim: &LeaseClaim) -> HandsResult<Option<HandBox>> {
            let mut rows = self.0.lock().unwrap();
            let Some(row) = rows
                .iter_mut()
                .find(|row| row.state == "ready" && row.iron_proxy_id.is_none())
            else {
                return Ok(None);
            };
            row.state = "binding".to_owned();
            row.lease_id = Some(claim.lease_id.clone());
            row.thread_key = Some(claim.thread_key.clone());
            row.principal = Some(claim.principal.clone());
            row.updated_at = OffsetDateTime::now_utc();
            Ok(Some(row.clone()))
        }

        async fn mark_leased(
            &self,
            id: &str,
            lease_id: &str,
            lease_duration: Duration,
        ) -> HandsResult<Option<HandBox>> {
            let mut rows = self.0.lock().unwrap();
            let Some(row) = rows.iter_mut().find(|row| {
                row.id == id && row.state == "binding" && row.lease_id.as_deref() == Some(lease_id)
            }) else {
                return Ok(None);
            };
            row.state = "leased".to_owned();
            row.lease_expires_at = Some(OffsetDateTime::now_utc() + lease_duration);
            Ok(Some(row.clone()))
        }

        async fn extend_lease(
            &self,
            lease_id: &str,
            thread_key: &str,
            principal: &str,
            lease_duration: Duration,
        ) -> HandsResult<Option<HandBox>> {
            let mut rows = self.0.lock().unwrap();
            let Some(row) = rows.iter_mut().find(|row| {
                row.state == "leased"
                    && row.lease_id.as_deref() == Some(lease_id)
                    && row.belongs_to(thread_key, principal)
            }) else {
                return Ok(None);
            };
            row.lease_expires_at = Some(OffsetDateTime::now_utc() + lease_duration);
            Ok(Some(row.clone()))
        }

        async fn expire_lease(&self, _id: &str, _lease_id: &str) -> HandsResult<Option<HandBox>> {
            Ok(None)
        }

        async fn retire(
            &self,
            _id: &str,
            _expected_state: &str,
            _lease_id: Option<&str>,
        ) -> HandsResult<Option<HandBox>> {
            Ok(None)
        }

        async fn retire_legacy_sidecar_hands(&self) -> HandsResult<Vec<HandBox>> {
            Ok(Vec::new())
        }

        async fn delete_deleting(&self, _id: &str) -> HandsResult<bool> {
            Ok(false)
        }
    }

    struct ReadyInfra;

    #[async_trait]
    impl HandInfra for ReadyInfra {
        async fn create_hand(&self, _id: &str) -> HandsResult<()> {
            Ok(())
        }

        async fn observe_hand(&self, _id: &str) -> HandObservation {
            HandObservation::Ready {
                pod_ip: "10.0.0.42".to_owned(),
            }
        }

        async fn mark_pod_leased(&self, _id: &str) -> HandsResult<()> {
            Ok(())
        }

        async fn read_token(&self, id: &str) -> HandsResult<String> {
            Ok(format!("hand-token-{id}"))
        }

        async fn delete_hand(&self, _id: &str) -> HandsResult<()> {
            Ok(())
        }

        async fn sweep_orphans(
            &self,
            _live: &BTreeSet<String>,
            _grace: Duration,
        ) -> HandsResult<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn hands_checkout_and_touch_mint_principal_only_egress_tokens() {
        let (private_pem, public_pem) = testing::pair();
        let signer = TurnTokenSigner::from_pem(private_pem.as_bytes()).unwrap();
        let hands_verifier = signer.verifier_for(HANDS_AUDIENCE);
        let codemode_verifier = TurnTokenVerifier::from_pem(public_pem.as_bytes()).unwrap();

        let pool = Arc::new(HandPool::new(
            Arc::new(SingleReadyStore::with_ready("hnd_checkout")),
            Arc::new(ReadyInfra),
            HandPoolConfig::new(1, Duration::from_secs(3600), 4),
        ));
        let runtime = HandsRuntime::new(pool, hands_verifier, signer.clone());

        // Mint a hands-audience token that carries both requester and fallback_principal
        // (as a shared-channel or named-bot turn might).
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let (hands_jwt, _) = signer
            .sign_for(
                &TurnGrant {
                    principal: "prn_channel".to_owned(),
                    fallback_principal: Some("prn_bot".to_owned()),
                    requester: Some("prn_user".to_owned()),
                    thread_key: "slack:T1:C1:1.2".to_owned(),
                    execution_id: "exe_1".to_owned(),
                    tools: ToolPolicy::from_allowlist(vec!["slack".to_owned()]),
                    as_of: Some("2026-06-01T00:00:00Z".to_owned()),
                },
                now,
                HANDS_AUDIENCE,
            )
            .unwrap();

        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {hands_jwt}")).unwrap(),
        );

        let lease = runtime.checkout(&headers).await.expect("checkout");
        assert_eq!(lease.principal, "prn_channel");
        let egress_jwt = lease
            .egress_token
            .as_deref()
            .expect("checkout must mint egress_token");

        let claims = codemode_verifier
            .verify(egress_jwt)
            .expect("verify egress_token");
        assert!(claims.egress_only);
        assert_eq!(claims.aud, AUDIENCE);
        assert_eq!(claims.sub, "prn_channel");
        assert_eq!(claims.requester, None);
        assert_eq!(claims.fallback_principal, None);
        assert_eq!(claims.as_of, None);
        assert_eq!(claims.tools, ToolPolicy::from_allowlist(Vec::new()));
        assert_eq!(claims.thread_key, "slack:T1:C1:1.2");

        // Touching the lease also returns a fresh principal-only egress_token.
        let expiry = runtime
            .touch(&headers, &lease.lease_id)
            .await
            .expect("touch");
        let refreshed_jwt = expiry
            .egress_token
            .as_deref()
            .expect("touch must mint refreshed egress_token");
        let refreshed_claims = codemode_verifier
            .verify(refreshed_jwt)
            .expect("verify refreshed egress_token");
        assert!(refreshed_claims.egress_only);
        assert_eq!(refreshed_claims.sub, "prn_channel");
        assert_eq!(refreshed_claims.requester, None);
        assert_eq!(refreshed_claims.fallback_principal, None);
    }
}
