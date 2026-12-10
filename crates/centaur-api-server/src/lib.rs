mod api_clients;
mod api_jwt;
mod auth;
pub mod client;
mod console;
mod console_session;
mod error;
mod hands;
mod mcp;
mod routes;
mod scheduled_tasks;
mod slack_external_teams;
mod slack_proxy;
mod tool_discovery;
pub mod types;
mod watches;

pub use auth::{ApiAuthConfig, ApiAuthConfigError};
pub use centaur_session_runtime::{SandboxRuntime, SessionRuntime};
pub use console::validate_boolean_settings;
pub use console_session::{ConsoleSessionConfig, ConsoleSessionConfigError};
pub use error::ApiError;
pub use hands::HandsRuntime;
pub use mcp::mcp_enabled;
pub use routes::{
    AppState, build_router_with_app_state, build_router_with_runtime,
    build_router_with_session_and_workflow_runtime, build_router_with_session_runtime,
};
pub use scheduled_tasks::spawn_scheduled_task_scheduler;
pub use slack_external_teams::partition_slack_external_team_ids;
pub use slack_proxy::spawn_slack_channel_catalog_refresh;
pub use tool_discovery::{
    DiscoveredToolProxyFragment, ToolDiscoveryConfig, ToolDiscoveryError,
    discover_persona_registry, discover_tool_proxy_fragment,
};
pub use watches::spawn_watch_dispatcher;

#[doc(hidden)]
pub fn warm_slack_public_channel_cache() {
    slack_proxy::warm_slack_public_channel_cache();
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };

    use async_trait::async_trait;
    use axum::{
        body::{Body, to_bytes},
        http::{Method, Request, StatusCode, header},
    };
    use centaur_sandbox_core::{
        ObservedSandbox, SandboxBackend, SandboxError, SandboxHandle, SandboxId, SandboxIo,
        SandboxResult, SandboxSpec, SandboxStatus,
    };
    use centaur_session_runtime::{SandboxRuntime, SessionPrincipalRegistrar};
    use centaur_session_sqlx::PgSessionStore;
    use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
    use serde_json::{Value, json};
    use sqlx::PgPool;
    use tower::ServiceExt;

    use super::{
        ApiAuthConfig, AppState, build_router_with_app_state,
        build_router_with_runtime as build_router_with_iron_control,
    };

    fn test_auth() -> ApiAuthConfig {
        ApiAuthConfig::testing("test-secret").with_test_admin(ADMIN_KEY)
    }

    fn test_auth_with_slack() -> ApiAuthConfig {
        ApiAuthConfig::testing_with_slack_ingress("test-slackbot-key", "test-secret")
            .with_test_admin(ADMIN_KEY)
    }

    /// The static admin key (`CENTAUR_APIRS_ADMIN_API_KEY`) the test configs carry.
    const ADMIN_KEY: &str = "test-admin-key";

    fn admin_token() -> String {
        ADMIN_KEY.to_owned()
    }

    fn principal_token(subject: &str) -> String {
        encode(
            &Header::new(Algorithm::HS256),
            &json!({
                "iss": "centaur-console",
                "sub": subject,
                "aud": "centaur-api",
                "iat": 1_700_000_000i64,
                "exp": 4_102_444_800i64,
                "capabilities": {
                    "sessions_read": false,
                    "workflows_read": false,
                    "workflows_write": false
                },
                "slack": {
                    "upload_channels": [],
                    "download_channels": [],
                    "history_channels": []
                }
            }),
            &EncodingKey::from_secret(b"test-secret").unwrap(),
        )
        .unwrap()
    }

    #[derive(Clone, Copy)]
    struct TestSessionPrincipalRegistrar;

    #[async_trait]
    impl SessionPrincipalRegistrar for TestSessionPrincipalRegistrar {
        async fn register_session(
            &self,
            _thread_key: &str,
            _metadata: Option<&Value>,
            _create_if_missing: bool,
        ) -> Result<centaur_iron_control::Principal, centaur_iron_control::IronControlError>
        {
            Ok(test_principal("prn_test"))
        }

        async fn register_requester(
            &self,
            _thread_key: &str,
            _metadata: Option<&Value>,
            _create_if_missing: bool,
        ) -> Result<Option<centaur_iron_control::Principal>, centaur_iron_control::IronControlError>
        {
            Ok(None)
        }

        async fn get_principal(
            &self,
            principal: &str,
        ) -> Result<centaur_iron_control::Principal, centaur_iron_control::IronControlError>
        {
            Ok(test_principal(principal))
        }
    }

    fn test_principal(id: &str) -> centaur_iron_control::Principal {
        centaur_iron_control::Principal {
            id: id.to_owned(),
            foreign_id: Some("test".to_owned()),
            name: "Test".to_owned(),
            labels: Default::default(),
            sandbox_observability_enabled: true,
        }
    }

    fn build_router_with_runtime(
        store: PgSessionStore,
        sandbox_runtime: SandboxRuntime,
    ) -> axum::Router {
        build_router_with_iron_control(
            store,
            sandbox_runtime,
            TestSessionPrincipalRegistrar,
            test_auth(),
        )
    }

    #[tokio::test]
    async fn metrics_endpoint_renders_http_request_metrics() {
        let pool =
            PgPool::connect_lazy("postgres://postgres:postgres@localhost/centaur_test").unwrap();
        let app = build_router_with_runtime(
            PgSessionStore::new(pool),
            SandboxRuntime::backend(Arc::new(TestBackend::default()), SandboxSpec::new("test")),
        );

        let app = app
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(app.status(), StatusCode::OK);

        let pool =
            PgPool::connect_lazy("postgres://postgres:postgres@localhost/centaur_test").unwrap();
        let app = build_router_with_runtime(
            PgSessionStore::new(pool),
            SandboxRuntime::backend(Arc::new(TestBackend::default()), SandboxSpec::new("test")),
        );
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            body.contains(
                r#"http_server_requests_total{method="GET",route="/healthz",status="200"}"#
            )
        );
    }

    #[tokio::test]
    async fn hand_lease_routes_are_absent_when_hands_are_disabled() {
        let app = build_router_with_app_state(AppState::unready(test_auth()));
        let response = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/hands/leases")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn hand_lease_routes_report_503_before_the_pool_is_ready() {
        for (method, uri) in [
            (Method::POST, "/api/hands/leases"),
            (Method::POST, "/api/hands/leases/hls_test/touch"),
        ] {
            let app = build_router_with_app_state(
                AppState::unready(test_auth()).with_hands_enabled(true),
            );
            // A malformed JSON body is never read before readiness and the
            // token are checked.
            let response = app
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from("{not json"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{uri}");
        }
    }

    #[tokio::test]
    async fn healthz_is_available_before_runtime_is_ready() {
        let app = build_router_with_app_state(AppState::unready(test_auth()));

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn protected_routes_reject_anonymous_requests_before_handlers() {
        for request in [
            Request::builder()
                .method(Method::POST)
                .uri("/api/session/not-a-valid-thread-key")
                .body(Body::from("not-json"))
                .unwrap(),
            Request::builder()
                .uri("/api/slack/channels")
                .body(Body::empty())
                .unwrap(),
            Request::builder()
                .method(Method::POST)
                .uri("/api/sandboxes/drain")
                .body(Body::empty())
                .unwrap(),
            Request::builder()
                .method(Method::POST)
                .uri("/api/session/slack%3AC123%3A123.456/pause")
                .body(Body::empty())
                .unwrap(),
            Request::builder()
                .uri("/api/workflows/runs")
                .body(Body::empty())
                .unwrap(),
        ] {
            let response = build_router_with_app_state(AppState::unready(test_auth()))
                .oneshot(request)
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            assert_eq!(
                response.headers().get(header::WWW_AUTHENTICATE),
                Some(&"Bearer".parse().unwrap())
            );
        }
    }

    #[tokio::test]
    async fn admin_key_passes_every_capability_route_family() {
        for request in [
            Request::builder()
                .uri("/api/session/slack%3AC123%3A123.456")
                .header(header::AUTHORIZATION, format!("Bearer {}", admin_token()))
                .body(Body::empty())
                .unwrap(),
            Request::builder()
                .method(Method::POST)
                .uri("/api/session/slack%3AC123%3A123.456/interrupt")
                .header(header::AUTHORIZATION, format!("Bearer {}", admin_token()))
                .body(Body::empty())
                .unwrap(),
            Request::builder()
                .method(Method::POST)
                .uri("/api/sandboxes/drain")
                .header(header::AUTHORIZATION, format!("Bearer {}", admin_token()))
                .body(Body::empty())
                .unwrap(),
            Request::builder()
                .method(Method::POST)
                .uri("/api/session/slack%3AC123%3A123.456/pause")
                .header(header::AUTHORIZATION, format!("Bearer {}", admin_token()))
                .body(Body::empty())
                .unwrap(),
            Request::builder()
                .method(Method::DELETE)
                .uri("/api/session/slack%3AC123%3A123.456/sandbox")
                .header(header::AUTHORIZATION, format!("Bearer {}", admin_token()))
                .body(Body::empty())
                .unwrap(),
            Request::builder()
                .uri("/api/workflows/runs")
                .header(header::AUTHORIZATION, format!("Bearer {}", admin_token()))
                .body(Body::empty())
                .unwrap(),
            Request::builder()
                .method(Method::POST)
                .uri("/api/workflows/events")
                .header(header::AUTHORIZATION, format!("Bearer {}", admin_token()))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"event_name":"test.event","payload":{}}"#))
                .unwrap(),
        ] {
            let response = build_router_with_app_state(AppState::unready(test_auth()))
                .oneshot(request)
                .await
                .unwrap();
            assert_ne!(response.status(), StatusCode::UNAUTHORIZED);
            assert_ne!(response.status(), StatusCode::FORBIDDEN);
        }

        let slack_proxy = build_router_with_app_state(AppState::unready(test_auth()))
            .oneshot(
                Request::builder()
                    .uri("/api/slack/channels")
                    .header(header::AUTHORIZATION, format!("Bearer {}", admin_token()))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(slack_proxy.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn public_and_protocol_routes_are_outside_the_general_auth_gate() {
        for uri in [
            "/healthz",
            "/readyz",
            "/metrics",
            "/.well-known/oauth-protected-resource",
            "/.well-known/oauth-protected-resource/mcp",
        ] {
            let response = build_router_with_app_state(AppState::unready(test_auth()))
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_ne!(response.status(), StatusCode::UNAUTHORIZED, "{uri}");
        }

        let response = build_router_with_app_state(AppState::unready(test_auth()))
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/webhooks/example")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_ne!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn ingress_key_is_platform_scoped_and_capability_limited() {
        let authorized = format!("Bearer {}", "test-slackbot-key");
        for (request, expected) in [
            (
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/session/slack%3AC123%3A123.456")
                    .header(header::AUTHORIZATION, &authorized)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"harness_type":"codex"}"#))
                    .unwrap(),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/session/discord%3A123%3A456")
                    .header(header::AUTHORIZATION, &authorized)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"harness_type":"codex"}"#))
                    .unwrap(),
                StatusCode::FORBIDDEN,
            ),
            (
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/api/session/slack%3AC123%3A123.456/sandbox")
                    .header(header::AUTHORIZATION, &authorized)
                    .body(Body::empty())
                    .unwrap(),
                StatusCode::FORBIDDEN,
            ),
            (
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/sandboxes/drain")
                    .header(header::AUTHORIZATION, &authorized)
                    .body(Body::empty())
                    .unwrap(),
                StatusCode::FORBIDDEN,
            ),
            (
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/session/slack%3AC123%3A123.456/pause")
                    .header(header::AUTHORIZATION, &authorized)
                    .body(Body::empty())
                    .unwrap(),
                StatusCode::FORBIDDEN,
            ),
            (
                Request::builder()
                    .uri("/api/workflows/runs")
                    .header(header::AUTHORIZATION, &authorized)
                    .body(Body::empty())
                    .unwrap(),
                StatusCode::FORBIDDEN,
            ),
            (
                Request::builder()
                    .uri("/api/slack/channels")
                    .header(header::AUTHORIZATION, &authorized)
                    .body(Body::empty())
                    .unwrap(),
                StatusCode::FORBIDDEN,
            ),
            (
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/workflows/events")
                    .header(header::AUTHORIZATION, &authorized)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"event_name":"test.event","payload":{}}"#))
                    .unwrap(),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
        ] {
            let response = build_router_with_app_state(AppState::unready(test_auth_with_slack()))
                .oneshot(request)
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
        }
    }

    #[tokio::test]
    async fn workflow_actions_require_trusted_ingress_capability() {
        let mut message = json!({"channel": "C1", "blocks": [{"type": "actions", "elements": [{
            "type": "button", "action_id": "centaur.workflow.action:00000000-0000-0000-0000-000000000001:approve",
            "value": json!({"workflow_name": "review", "input": {"release_id": "r1"}}).to_string(),
        }]}]});
        centaur_workflows::slack_buttons::sign_message(&mut message, b"test-secret").unwrap();
        let signed = message["blocks"][0]["elements"][0]["value"]
            .as_str()
            .unwrap();
        for (token, button, expected) in [
            (
                "test-slackbot-key".to_owned(),
                signed,
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                "test-slackbot-key".to_owned(),
                r#"{"workflow_name":"review","input":{}}"#,
                StatusCode::FORBIDDEN,
            ),
            (
                principal_token("prn_sandbox"),
                signed,
                StatusCode::UNAUTHORIZED,
            ),
        ] {
            let request = json!({"button": button, "idempotency_key": "click-1", "click": {
                "id": "00000000-0000-0000-0000-000000000001", "action": "approve", "channel_id": "C1", "user_id": "U1",
            }});
            let response = build_router_with_app_state(AppState::unready(test_auth_with_slack()))
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/api/workflows/actions/invoke")
                        .header(header::AUTHORIZATION, format!("Bearer {token}"))
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(request.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
        }
    }

    #[tokio::test]
    async fn slack_external_team_ids_are_readable_by_slackbot_and_writable_by_admin() {
        let slackbot = "test-slackbot-key".to_owned();
        let body = r#"{"slack_external_team_ids":["T0PARTNER"]}"#;
        for (method, token, expected) in [
            (
                Method::GET,
                slackbot.clone(),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                Method::GET,
                principal_token("prn_sandbox"),
                StatusCode::UNAUTHORIZED,
            ),
            (Method::PUT, slackbot, StatusCode::FORBIDDEN),
            (Method::PUT, admin_token(), StatusCode::SERVICE_UNAVAILABLE),
        ] {
            let response = build_router_with_app_state(AppState::unready(test_auth_with_slack()))
                .oneshot(
                    Request::builder()
                        .method(&method)
                        .uri("/api/slack/external-team-ids")
                        .header(header::AUTHORIZATION, format!("Bearer {token}"))
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), expected, "{method}");
        }
    }

    #[tokio::test]
    async fn removed_principal_api_jwt_is_rejected() {
        // The old `centaur-api` principal JWT was replaced by the single
        // `centaur-sandbox` token; a stale one is no longer a credential.
        let principal = principal_token("prn_sandbox");
        for (method, uri) in [
            (Method::POST, "/api/session/slack%3AC123%3A123.456"),
            (
                Method::DELETE,
                "/api/session/slack%3AC123%3A123.456/sandbox",
            ),
            (Method::GET, "/api/slack/channels"),
        ] {
            let response = build_router_with_app_state(AppState::unready(test_auth()))
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .header(header::AUTHORIZATION, format!("Bearer {principal}"))
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(r#"{"harness_type":"codex"}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{uri}");
        }
    }

    #[tokio::test]
    async fn slack_proxy_user_message_and_reaction_routes_require_the_sandbox_token() {
        let routes = [
            (Method::GET, "/api/slack/users"),
            (Method::GET, "/api/slack/users?limit=10&cursor=next"),
            (Method::GET, "/api/slack/users/U123456789"),
            (
                Method::GET,
                "/api/slack/channels/C123456789/messages/1700000000.000001/permalink",
            ),
            (
                Method::POST,
                "/api/slack/channels/C123456789/messages/1700000000.000001/reactions/eyes",
            ),
            (
                Method::DELETE,
                "/api/slack/channels/C123456789/messages/1700000000.000001/reactions/eyes",
            ),
            (
                Method::POST,
                "/api/slack/channels/C123456789/messages/1700000000.000001/reactions/%2B1",
            ),
        ];
        let forged = encode(
            &Header::new(Algorithm::HS256),
            &json!({
                "iss": "centaur-console",
                "sub": "prn_sandbox",
                "aud": "centaur-api",
                "iat": 1_700_000_000i64,
                "exp": 4_102_444_800i64,
            }),
            &EncodingKey::from_secret(b"wrong-secret").unwrap(),
        )
        .unwrap();
        let principal = principal_token("prn_sandbox");

        for (method, uri) in routes {
            for (authorization, expected) in [
                (None, Some(StatusCode::UNAUTHORIZED)),
                (Some(forged.clone()), Some(StatusCode::UNAUTHORIZED)),
                (
                    Some("test-slackbot-key".to_owned()),
                    Some(StatusCode::FORBIDDEN),
                ),
                (Some(admin_token()), Some(StatusCode::FORBIDDEN)),
                // The old principal JWT is no longer a credential.
                (Some(principal.clone()), Some(StatusCode::UNAUTHORIZED)),
            ] {
                let mut request = Request::builder().method(&method).uri(uri);
                if let Some(token) = &authorization {
                    request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
                }
                let response =
                    build_router_with_app_state(AppState::unready(test_auth_with_slack()))
                        .oneshot(request.body(Body::empty()).unwrap())
                        .await
                        .unwrap();
                let status = response.status();
                match expected {
                    Some(expected) => assert_eq!(status, expected, "{method} {uri}"),
                    None => {
                        assert_ne!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
                        assert_ne!(status, StatusCode::FORBIDDEN, "{method} {uri}");
                        assert_ne!(status, StatusCode::NOT_FOUND, "{method} {uri}");
                        assert_ne!(status, StatusCode::METHOD_NOT_ALLOWED, "{method} {uri}");
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn healthz_decodes_slack_client_bearer_jwt_when_present() {
        let app = build_router_with_app_state(AppState::unready(test_auth()));
        let token = encode(
            &Header::new(Algorithm::HS256),
            &json!({
                "iss": "centaur-console",
                "sub": "principal_123",
                "aud": "centaur-api",
                "iat": 1_700_000_000i64,
                "exp": 4_102_444_800i64,
                "slack": {
                    "upload_channels": ["C123456789"],
                    "download_channels": ["C987654321"],
                    "history_channels": ["C111111111"]
                }
            }),
            &EncodingKey::from_secret(b"test-secret").unwrap(),
        )
        .unwrap();

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body.get("ok").and_then(Value::as_bool), Some(true));
        assert_eq!(
            body.pointer("/slack_client_jwt/claims/sub")
                .and_then(Value::as_str),
            Some("principal_123")
        );
        assert_eq!(
            body.pointer("/slack_client_jwt/claims/slack/upload_channels/0")
                .and_then(Value::as_str),
            Some("C123456789")
        );
        assert_eq!(
            body.pointer("/slack_client_jwt/claims/slack/download_channels/0")
                .and_then(Value::as_str),
            Some("C987654321")
        );
        assert_eq!(
            body.pointer("/slack_client_jwt/claims/slack/history_channels/0")
                .and_then(Value::as_str),
            Some("C111111111")
        );
    }

    #[tokio::test]
    async fn readyz_reports_starting_until_runtime_is_ready() {
        let state = AppState::unready(test_auth());
        let app = build_router_with_app_state(state.clone());

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/readyz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

        let pool =
            PgPool::connect_lazy("postgres://postgres:postgres@localhost/centaur_test").unwrap();
        state.mark_ready(
            centaur_session_runtime::SessionRuntime::new(
                PgSessionStore::new(pool),
                SandboxRuntime::backend(Arc::new(TestBackend::default()), SandboxSpec::new("test")),
                TestSessionPrincipalRegistrar,
            ),
            None,
            None,
            None,
        );
        let app = build_router_with_app_state(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/readyz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn token_endpoint_is_routed_only_while_api_clients_are_enabled() {
        for (enabled, status) in [
            (true, StatusCode::BAD_REQUEST),
            (false, StatusCode::NOT_FOUND),
        ] {
            let request = Request::builder()
                .method(Method::POST)
                .uri("/oauth/token")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("grant_type=password"))
                .unwrap();
            let response = build_router_with_app_state(AppState::unready(
                test_auth().with_api_clients_enabled(enabled),
            ))
            .oneshot(request)
            .await
            .unwrap();
            assert_eq!(response.status(), status, "enabled={enabled}");
        }
    }

    #[tokio::test]
    async fn runtime_routes_report_unavailable_until_runtime_is_ready() {
        for mut request in [
            Request::builder()
                .method(Method::GET)
                .uri("/api/session/slack%3AC123%3A123.456")
                .body(Body::empty())
                .unwrap(),
            Request::builder()
                .method(Method::POST)
                .uri("/api/session/slack%3AC123%3A123.456")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"harness_type":"codex"}"#))
                .unwrap(),
            Request::builder()
                .method(Method::POST)
                .uri("/api/session/slack%3AC123%3A123.456/messages")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"messages":[]}"#))
                .unwrap(),
            Request::builder()
                .method(Method::POST)
                .uri("/api/session/slack%3AC123%3A123.456/execute")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"input_lines":[]}"#))
                .unwrap(),
            Request::builder()
                .method(Method::GET)
                .uri("/api/session/slack%3AC123%3A123.456/events")
                .body(Body::empty())
                .unwrap(),
            Request::builder()
                .method(Method::POST)
                .uri("/api/sandboxes/drain")
                .body(Body::empty())
                .unwrap(),
            Request::builder()
                .method(Method::GET)
                .uri("/api/workflows/schedules")
                .body(Body::empty())
                .unwrap(),
            Request::builder()
                .method(Method::GET)
                .uri("/api/workflows/runs")
                .body(Body::empty())
                .unwrap(),
            Request::builder()
                .method(Method::POST)
                .uri("/api/workflows/runs")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"workflow_name":"echo","input":{}}"#))
                .unwrap(),
            Request::builder()
                .method(Method::GET)
                .uri("/api/workflows/runs/run-1")
                .body(Body::empty())
                .unwrap(),
            Request::builder()
                .method(Method::POST)
                .uri("/api/workflows/runs/run-1/cancel")
                .body(Body::empty())
                .unwrap(),
            Request::builder()
                .method(Method::POST)
                .uri("/api/workflows/events")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"event_name":"test.event","payload":{}}"#))
                .unwrap(),
            Request::builder()
                .method(Method::POST)
                .uri("/api/webhooks/test")
                .body(Body::empty())
                .unwrap(),
        ] {
            request.headers_mut().insert(
                header::AUTHORIZATION,
                format!("Bearer {}", admin_token()).parse().unwrap(),
            );
            let app = build_router_with_app_state(AppState::unready(test_auth()));
            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        }
    }

    #[test]
    fn mcp_requires_bearer_before_runtime_is_ready() {
        // MCP tests vary public URL configuration through process environment.
        let _lock = crate::mcp::MCP_ENV_LOCK.lock().unwrap();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let app = build_router_with_app_state(AppState::unready(test_auth()));

                let response = app
                    .oneshot(
                        Request::builder()
                            .method(Method::POST)
                            .uri("/mcp")
                            .header(header::HOST, "centaur.local")
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(Body::from(
                                r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
                            ))
                            .unwrap(),
                    )
                    .await
                    .unwrap();

                assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
                let challenge = response
                    .headers()
                    .get(header::WWW_AUTHENTICATE)
                    .and_then(|value| value.to_str().ok())
                    .unwrap();
                assert!(challenge.contains("Bearer"));
                assert!(challenge.contains(
                    "resource_metadata=\"http://centaur.local/.well-known/oauth-protected-resource/mcp\""
                ));
            });
    }

    /// Messages and executes carry attachments and long transcripts, so these
    /// routes must read bodies past axum's 2 MiB default limit.
    #[tokio::test]
    async fn session_writes_accept_bodies_over_the_default_limit() {
        let pool =
            PgPool::connect_lazy("postgres://postgres:postgres@localhost/centaur_test").unwrap();
        let app = build_router_with_runtime(
            PgSessionStore::new(pool),
            SandboxRuntime::backend(Arc::new(TestBackend::default()), SandboxSpec::new("test")),
        );
        let padding = "x".repeat(3 * 1024 * 1024);

        for (route, field) in [("messages", "messages"), ("execute", "input_lines")] {
            // A well-formed body with the wrong shape: rejecting it as 422 proves
            // the whole body was read and parsed rather than refused as too large.
            let body = json!({ field: padding }).to_string();
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(format!("/api/session/slack%3AC123%3A123.456/{route}"))
                        .header(header::AUTHORIZATION, format!("Bearer {}", admin_token()))
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();

            assert_eq!(
                response.status(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "{route}"
            );
        }
    }

    #[tokio::test]
    async fn session_context_exposes_slack_channel_and_thread_ts() {
        let pool =
            PgPool::connect_lazy("postgres://postgres:postgres@localhost/centaur_test").unwrap();
        let app = build_router_with_runtime(
            PgSessionStore::new(pool),
            SandboxRuntime::backend(Arc::new(TestBackend::default()), SandboxSpec::new("test")),
        );

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/session/slack%3AC123%3A123.456")
                    .header(header::AUTHORIZATION, format!("Bearer {}", admin_token()))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["thread_key"], "slack:C123:123.456");
        assert_eq!(body["platform"], "slack");
        assert_eq!(body["slack"]["channel_id"], "C123");
        assert_eq!(body["slack"]["thread_ts"], "123.456");
        assert!(body.get("discord").is_none());
        assert!(body.get("linear").is_none());
    }

    #[tokio::test]
    async fn session_context_exposes_discord_guild_channel_and_thread() {
        let pool =
            PgPool::connect_lazy("postgres://postgres:postgres@localhost/centaur_test").unwrap();
        let app = build_router_with_runtime(
            PgSessionStore::new(pool),
            SandboxRuntime::backend(Arc::new(TestBackend::default()), SandboxSpec::new("test")),
        );

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/session/discord%3A111%3A222%3A333")
                    .header(header::AUTHORIZATION, format!("Bearer {}", admin_token()))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["thread_key"], "discord:111:222:333");
        assert_eq!(body["platform"], "discord");
        assert_eq!(body["discord"]["guild_id"], "111");
        assert_eq!(body["discord"]["channel_id"], "222");
        assert_eq!(body["discord"]["thread_id"], "333");
        assert!(body.get("slack").is_none());
        assert!(body.get("linear").is_none());
    }

    #[tokio::test]
    async fn session_context_exposes_linear_issue_comment_and_session() {
        let pool =
            PgPool::connect_lazy("postgres://postgres:postgres@localhost/centaur_test").unwrap();
        let app = build_router_with_runtime(
            PgSessionStore::new(pool),
            SandboxRuntime::backend(Arc::new(TestBackend::default()), SandboxSpec::new("test")),
        );

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/session/linear%3AISSUE%3Ac%3ACMT%3As%3ASESS")
                    .header(header::AUTHORIZATION, format!("Bearer {}", admin_token()))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["thread_key"], "linear:ISSUE:c:CMT:s:SESS");
        assert_eq!(body["platform"], "linear");
        assert_eq!(body["linear"]["issue_id"], "ISSUE");
        assert_eq!(body["linear"]["comment_id"], "CMT");
        assert_eq!(body["linear"]["agent_session_id"], "SESS");
        assert!(body.get("slack").is_none());
        assert!(body.get("discord").is_none());
    }

    #[tokio::test]
    async fn session_context_exposes_github_repo_number_and_review_comment() {
        let pool =
            PgPool::connect_lazy("postgres://postgres:postgres@localhost/centaur_test").unwrap();
        let app = build_router_with_runtime(
            PgSessionStore::new(pool),
            SandboxRuntime::backend(Arc::new(TestBackend::default()), SandboxSpec::new("test")),
        );

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/session/github%3A0xSplits%2Fcentaur%3A704%3Arc%3A99")
                    .header(header::AUTHORIZATION, format!("Bearer {}", admin_token()))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["thread_key"], "github:0xSplits/centaur:704:rc:99");
        assert_eq!(body["platform"], "github");
        assert_eq!(body["github"]["owner"], "0xSplits");
        assert_eq!(body["github"]["repo"], "centaur");
        assert_eq!(body["github"]["number"], 704);
        assert_eq!(body["github"]["kind"], "pr");
        assert_eq!(body["github"]["review_comment_id"], 99);
        assert!(body.get("slack").is_none());
        assert!(body.get("discord").is_none());
        assert!(body.get("linear").is_none());
    }

    #[tokio::test]
    async fn session_context_omits_slack_for_non_slack_thread_key() {
        let pool =
            PgPool::connect_lazy("postgres://postgres:postgres@localhost/centaur_test").unwrap();
        let app = build_router_with_runtime(
            PgSessionStore::new(pool),
            SandboxRuntime::backend(Arc::new(TestBackend::default()), SandboxSpec::new("test")),
        );

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/session/cli%3Atest")
                    .header(header::AUTHORIZATION, format!("Bearer {}", admin_token()))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["thread_key"], "cli:test");
        assert_eq!(body["platform"], "unknown");
        assert!(body.get("slack").is_none());
        assert!(body.get("discord").is_none());
        assert!(body.get("linear").is_none());
    }

    #[tokio::test]
    async fn slack_execute_links_only_admitted_actors_and_refreshes_only_after_repair() {
        use centaur_iron_control::{IronControlClient, SessionRegistrar};
        use centaur_session_runtime::{SessionPrincipalAdmission, SessionRuntime};
        use centaur_session_sqlx::{TextSearchBackend, migrate};

        let Some(console) = crate::console::tests_db::test_pool().await else {
            return;
        };
        let Ok(session_url) = std::env::var("SESSION_SQLX_TEST_DATABASE_URL") else {
            assert!(
                std::env::var_os("CI").is_none(),
                "session test database is required in CI"
            );
            return;
        };
        let sessions = PgPool::connect(&session_url).await.unwrap();
        migrate(
            &mut sessions.acquire().await.unwrap(),
            TextSearchBackend::Postgres,
        )
        .await
        .unwrap();

        let mut bytes = [0; 12];
        getrandom::fill(&mut bytes).unwrap();
        let nonce = hex::encode_upper(bytes);
        let subject = format!("U{nonce}");
        let team = format!("T{nonce}");
        let email = format!("actor-{nonce}@example.test");
        let key = format!("slack:{team}:D{nonce}:1700000000.000001");
        let path = format!("/api/session/{}", urlencoding::encode(&key));
        let metadata = json!({
            "slack_user_id": subject,
            "slack_team_id": team,
            "slack_home_team_id": team,
            "slack_user_email": email,
        });
        let owner: i64 = sqlx::query_scalar(
            "WITH u AS (
                 INSERT INTO users (email, status, created_at, updated_at)
                 VALUES ($1, 'active', now(), now()) RETURNING id
             )
             INSERT INTO user_identities (user_id, provider, subject, email, email_verified, created_at, updated_at)
             SELECT id, 'okta', $1, $1, true, now(), now() FROM u RETURNING user_id",
        )
        .bind(&email)
        .fetch_one(&console)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO slack_bot_channels (team_id, channel_id, bot_user_id, name, created_at, updated_at)
             VALUES ($1, 'C000000001', 'U000000001', 'general', now(), now())",
        )
        .bind(&team)
        .execute(&console)
        .await
        .unwrap();
        let registrar = SessionRegistrar::new(IronControlClient::new(console.clone()));
        let runtime = SessionRuntime::new(
            PgSessionStore::new(sessions.clone()),
            SandboxRuntime::backend(Arc::new(TestBackend::default()), SandboxSpec::new("test")),
            registrar.clone(),
        )
        .with_session_principal_admission(SessionPrincipalAdmission::Preapproved);
        let state = AppState::ready(runtime, None, test_auth_with_slack());
        let app = build_router_with_app_state(state.clone().with_console_db(console.clone()));
        let post = |app: axum::Router, uri: String, body: Value| async move {
            app.oneshot(
                Request::post(uri)
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, "Bearer test-slackbot-key")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap()
        };
        assert_eq!(
            post(app.clone(), path.clone(), json!({ "metadata": metadata }))
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM user_surface_links WHERE user_id = $1")
                .bind(owner)
                .fetch_one(&console)
                .await
                .unwrap();
        assert_eq!(count, 0);

        let approved = registrar
            .resolve_session(&key, Some(&metadata), true)
            .await
            .unwrap();
        let principal = centaur_console_db::decode_oid("prn", &approved.id).unwrap();
        sqlx::query(
            "INSERT INTO user_surface_links (user_id, provider, subject, team_id, source, created_at, updated_at)
             VALUES ($1, 'slack', $2, $3, 'admin_link', now(), now())",
        )
        .bind(owner).bind(&subject).bind(&team).execute(&console).await.unwrap();
        let secret: i64 = sqlx::query_scalar(
            "WITH app AS (
                 INSERT INTO oauth_apps (slug, provider, owner_only, client_id, created_by_id, created_at, updated_at)
                 VALUES ($1, 'custom', true, 'fixture', $2, now(), now()) RETURNING id
             ), credential AS (
                 INSERT INTO broker_credentials (oauth_app_id, token_endpoint, created_by_id, created_at, updated_at)
                 SELECT id, 'https://idp.example.test/token', $2, now(), now() FROM app RETURNING id
             )
             INSERT INTO static_secrets (broker_credential_id, created_by_id, created_at, updated_at)
             SELECT id, $2, now(), now() FROM credential RETURNING id",
        )
        .bind(format!("slack-execute-{nonce}")).bind(owner).fetch_one(&console).await.unwrap();

        assert_eq!(
            post(app.clone(), path.clone(), json!({ "metadata": metadata }))
                .await
                .status(),
            StatusCode::OK
        );
        let quick_timeout = sqlx::postgres::PgPoolOptions::new()
            .after_connect(|conn, _| {
                Box::pin(async move {
                    sqlx::query("SET lock_timeout = '100ms'")
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect_with(console.connect_options().as_ref().clone())
            .await
            .unwrap();
        let with_link_failure = build_router_with_app_state(state.with_console_db(quick_timeout));
        for (app, expected_refresh, lock_owner) in [
            (app.clone(), true, false),
            (app, false, false),
            (with_link_failure, false, true),
        ] {
            let mut held = console.begin().await.unwrap();
            if lock_owner {
                sqlx::query("SELECT id FROM users WHERE id = $1 FOR NO KEY UPDATE")
                    .bind(owner)
                    .execute(&mut *held)
                    .await
                    .unwrap();
            }
            let response = post(
                app,
                format!("{path}/execute"),
                json!({
                    "metadata": metadata,
                    "input_lines": ["{}"],
                }),
            )
            .await;
            held.rollback().await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "lock_owner={lock_owner}");
            let body: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                    .unwrap();
            let execution_id = body["execution_id"].as_str().unwrap();
            let request: Value = sqlx::query_scalar(
                "SELECT request FROM session_executions WHERE execution_id = $1",
            )
            .bind(execution_id)
            .fetch_one(&sessions)
            .await
            .unwrap();
            PgSessionStore::new(sessions.clone())
                .complete_execution(execution_id)
                .await
                .unwrap();
            assert_eq!(
                request["metadata"]["refresh_proxy_config"].as_bool(),
                expected_refresh.then_some(true)
            );
        }
        let repaired: bool = sqlx::query_scalar(
            "SELECT p.console_user_id = $2 AND EXISTS (
                SELECT 1 FROM grants WHERE principal_id = p.id AND static_secret_id = $3
            ) FROM principals p WHERE p.id = $1",
        )
        .bind(principal)
        .bind(owner)
        .bind(secret)
        .fetch_one(&console)
        .await
        .unwrap();
        assert!(repaired);
    }

    #[derive(Default)]
    struct TestBackend {
        next_id: AtomicU64,
    }

    #[async_trait]
    impl SandboxBackend for TestBackend {
        fn name(&self) -> &'static str {
            "test"
        }

        async fn create(&self, _spec: SandboxSpec) -> SandboxResult<SandboxHandle> {
            let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
            Ok(SandboxHandle::new(
                SandboxId::new(format!("test-{id}")),
                self.name(),
            ))
        }

        async fn open_io(&self, _id: &SandboxId) -> SandboxResult<SandboxIo> {
            Err(SandboxError::Unsupported {
                backend: self.name(),
                operation: "open_io",
            })
        }

        async fn status(&self, _id: &SandboxId) -> SandboxResult<SandboxStatus> {
            Ok(SandboxStatus::Running)
        }

        async fn observe(&self, id: &SandboxId) -> SandboxResult<ObservedSandbox> {
            Ok(ObservedSandbox::new(
                id.clone(),
                self.name(),
                SandboxStatus::Running,
            ))
        }

        async fn list_observed(&self) -> SandboxResult<Vec<ObservedSandbox>> {
            Ok(Vec::new())
        }

        async fn stop(&self, _id: &SandboxId) -> SandboxResult<()> {
            Ok(())
        }

        async fn pause(&self, _id: &SandboxId) -> SandboxResult<()> {
            Err(SandboxError::Unsupported {
                backend: self.name(),
                operation: "pause",
            })
        }

        async fn resume(&self, _id: &SandboxId) -> SandboxResult<()> {
            Err(SandboxError::Unsupported {
                backend: self.name(),
                operation: "resume",
            })
        }
    }
}
