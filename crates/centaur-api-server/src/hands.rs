//! Turn-token-authenticated lease API for nanocode brain hands.

use std::sync::Arc;

use axum::{
    Json,
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, header},
};
use centaur_codemode_protocol::token::{
    HANDS_AUDIENCE, TurnClaims, TurnTokenSigner, TurnTokenVerifier, bearer,
};
use centaur_hands::{HandLease, HandPool, HandSize, LeaseExpiry, LeaseRequest};
use serde::Deserialize;

use crate::{ApiError, AppState};

/// The hand pool plus the verifier for the hands tokens that authorize leases.
/// api-rs derives the verifier from its own signing key and binds it to the
/// `centaur-hands` audience, so a Code Mode turn token cannot lease a hand.
#[derive(Clone)]
pub struct HandsRuntime {
    pool: Arc<HandPool>,
    verifier: TurnTokenVerifier,
}

impl HandsRuntime {
    /// Build from api-rs's turn-token signer. The lease routes accept only
    /// tokens with the hands audience, never the Code Mode turn token.
    #[must_use]
    pub fn new(pool: Arc<HandPool>, signer: &TurnTokenSigner) -> Self {
        Self {
            pool,
            verifier: signer.verifier_for(HANDS_AUDIENCE),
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
}

/// A lease request body is a size at most; anything larger is refused.
const MAX_LEASE_BODY_BYTES: usize = 4096;

#[derive(Debug, Default, Deserialize)]
pub(crate) struct CreateHandLeaseRequest {
    #[serde(default)]
    size: Option<HandSize>,
}

pub(crate) async fn create_hand_lease(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<HandLease>, ApiError> {
    // Readiness and the token first: the body is read and parsed only for an
    // authenticated caller, and then with a small bound.
    let hands = hands(&state)?;
    let claims = hands.claims(&headers)?;
    let request = lease_request(body).await?;
    let lease = hands
        .pool
        .lease(LeaseRequest {
            thread_key: &claims.thread_key,
            principal: claims.principal(),
            size: request.size,
        })
        .await?;
    Ok(Json(lease))
}

async fn lease_request(body: Body) -> Result<CreateHandLeaseRequest, ApiError> {
    let bytes = axum::body::to_bytes(body, MAX_LEASE_BODY_BYTES)
        .await
        .map_err(|_| ApiError::BadRequest("the lease request body is too large".to_owned()))?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(CreateHandLeaseRequest::default());
    }
    serde_json::from_slice(&bytes)
        .map_err(|error| ApiError::BadRequest(format!("invalid lease request: {error}")))
}

/// Count a lease as used: push its expiry out. An expired or unknown lease is
/// 404 and stays gone.
pub(crate) async fn touch_hand_lease(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(lease_id): Path<String>,
) -> Result<Json<LeaseExpiry>, ApiError> {
    let hands = hands(&state)?;
    let claims = hands.claims(&headers)?;
    let expiry = hands
        .pool
        .touch(&lease_id, &claims.thread_key, claims.principal())
        .await?;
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
    use super::*;

    #[tokio::test]
    async fn the_lease_request_body_is_optional_small_and_strict() {
        assert_eq!(
            lease_request(Body::empty()).await.unwrap().size,
            None,
            "no body is the default size"
        );
        assert_eq!(lease_request(Body::from("  \n")).await.unwrap().size, None);
        assert_eq!(
            lease_request(Body::from(r#"{"size":"large"}"#))
                .await
                .unwrap()
                .size,
            Some(HandSize::Large)
        );
        assert!(matches!(
            lease_request(Body::from("{not json")).await,
            Err(ApiError::BadRequest(_))
        ));
        let oversized = format!(r#"{{"size":"default","pad":"{}"}}"#, "x".repeat(8192));
        assert!(matches!(
            lease_request(Body::from(oversized)).await,
            Err(ApiError::BadRequest(_))
        ));
    }
}
