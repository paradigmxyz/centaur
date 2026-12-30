//! The executor against a fake tenancy proxy: turn tokens gate everything,
//! and every connector request goes through the proxy with the turn token.

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
};

use axum::{
    Router,
    extract::Request,
    http::{Method, StatusCode},
    response::IntoResponse,
};
use centaur_codemode_protocol::token::{
    ToolPolicy, TurnGrant, TurnTokenSigner, TurnTokenVerifier, testing,
};
use serde_json::{Value, json};

use crate::{catalog::Catalog, engine::Engine, executor};

const CONNECTOR: &str = r#"
import type { Ctx } from "../centaur";

/** GET a URL and return what came back. */
export async function get(args: { url: string }, ctx: Ctx): Promise<{ status: number; body: string }> {
  const res = await ctx.fetch(args.url);
  return { status: res.status, body: await res.text() };
}

/** The calling context's thread and principal. */
export async function context(args: {}, ctx: Ctx): Promise<{ thread_key: string | null; principal: string | null; harness: string | null }> {
  return {
    thread_key: ctx.context?.thread_key ?? null,
    principal: ctx.context?.sandbox?.principal_id ?? null,
    harness: ctx.context?.harness ?? null,
  };
}

/**
 * Write text to a workspace file and read it back.
 * @requires files
 */
export async function save_and_read(args: { path: string; text: string }, ctx: Ctx): Promise<{ path: string; content: string }> {
  if (!ctx.files) throw new Error("no files capability");
  const info = await ctx.files.write(args.path, args.text);
  const content = await ctx.files.readText(info.path);
  return { path: info.path, content };
}
"#;

const OTHER: &str = r#"
import type { Ctx } from "../centaur";

/** Another connector a policy may hide. */
export async function ping(args: {}, ctx: Ctx): Promise<{ pong: boolean }> {
  return { pong: true };
}
"#;

/// What the fake proxy saw: method, target, and Proxy-Authorization.
type Seen = Arc<Mutex<Vec<(String, String, String)>>>;

/// A fake tenancy proxy. Absolute-form requests are answered directly (the
/// proxy plays every upstream); a CONNECT is recorded and refused, which is
/// enough to see what credential the tunnel carried.
async fn fake_proxy() -> (String, Seen) {
    let seen: Seen = Arc::default();
    let record = seen.clone();
    let app = Router::new().fallback(move |request: Request| {
        let record = record.clone();
        async move {
            let auth = request
                .headers()
                .get("proxy-authorization")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_owned();
            record.lock().unwrap().push((
                request.method().to_string(),
                request.uri().to_string(),
                auth,
            ));
            if request.method() == Method::CONNECT {
                return StatusCode::FORBIDDEN.into_response();
            }
            if request.uri().path() == "/api/v1/sandbox/permissions" {
                return axum::Json(json!({ "data": { "principal_id": "prn_from_console" } }))
                    .into_response();
            }
            format!("upstream {}", request.uri().path()).into_response()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address: SocketAddr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}"), seen)
}

struct Fixture {
    _dir: tempfile::TempDir,
    url: String,
    signer: TurnTokenSigner,
    seen: Seen,
}

async fn executor() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    for (name, source) in [("demo", CONNECTOR), ("other", OTHER)] {
        let connector = dir.path().join("connectors").join(name);
        std::fs::create_dir_all(&connector).unwrap();
        std::fs::write(
            connector.join("connector.toml"),
            format!("description = \"{name} connector\"\n"),
        )
        .unwrap();
        std::fs::write(connector.join("index.ts"), source).unwrap();
    }
    let catalog = Catalog::load(&[dir.path().join("connectors")], true).unwrap();
    let engine = Engine::new(Arc::new(catalog), None, None, None).unwrap();
    let (proxy, seen) = fake_proxy().await;
    let (private, public) = testing::pair();
    let app = executor::router(
        engine,
        executor::Config {
            verifier: TurnTokenVerifier::from_pem(public.as_bytes()).unwrap(),
            proxy_url: proxy,
            console_url: Some("http://console.test".to_owned()),
            max_cells: 4,
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Fixture {
        _dir: dir,
        url: format!("http://{address}"),
        signer: TurnTokenSigner::from_pem(private.as_bytes()).unwrap(),
        seen,
    }
}

impl Fixture {
    fn token(&self, principal: &str, tools: ToolPolicy) -> String {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        self.signer
            .sign(
                &TurnGrant {
                    principal: principal.to_owned(),
                    fallback_principal: None,
                    requester: None,
                    thread_key: format!("slack:T1:C1:{principal}"),
                    execution_id: "exe_1".to_owned(),
                    tools,
                    as_of: None,
                },
                now,
            )
            .unwrap()
            .0
    }

    async fn post(&self, path: &str, token: Option<&str>, body: Value) -> (u16, Value) {
        let mut request = reqwest::Client::new()
            .post(format!("{}{path}", self.url))
            .json(&body);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    async fn exec(&self, token: &str, code: &str) -> Value {
        let (status, body) = self
            .post(
                "/v1/exec",
                Some(token),
                json!({ "code": code, "cell_id": "call_1" }),
            )
            .await;
        assert_eq!(status, 200, "{body}");
        body
    }

    fn seen(&self) -> Vec<(String, String, String)> {
        self.seen.lock().unwrap().clone()
    }
}

#[tokio::test]
async fn nothing_runs_without_a_valid_turn_token() {
    let fx = executor().await;
    let (other, _) = testing::pair();
    let forged = TurnTokenSigner::from_pem(other.as_bytes())
        .unwrap()
        .sign(
            &TurnGrant {
                principal: "prn_x".to_owned(),
                fallback_principal: None,
                requester: None,
                thread_key: "t".to_owned(),
                execution_id: "e".to_owned(),
                tools: ToolPolicy::default(),
                as_of: None,
            },
            0,
        )
        .unwrap()
        .0;
    for path in ["/v1/exec", "/v1/search", "/v1/load"] {
        for token in [None, Some("not-a-token"), Some(forged.as_str())] {
            let (status, _) = fx
                .post(
                    path,
                    token,
                    json!({ "code": "return 1;", "cell_id": "c", "query": "q", "tool": "demo" }),
                )
                .await;
            assert_eq!(status, 401, "{path} {token:?}");
        }
    }
    assert!(fx.seen().is_empty(), "nothing reached the proxy");
}

#[tokio::test]
async fn connector_requests_go_through_the_proxy_with_the_turn_token() {
    let fx = executor().await;
    let token_a = fx.token("prn_a", ToolPolicy::default());
    let token_b = fx.token("prn_b", ToolPolicy::default());

    let body = fx
        .exec(
            &token_a,
            r#"return await tools.demo.get({ url: "http://api.example.test/v1/x" });"#,
        )
        .await;
    assert_eq!(
        body["result"],
        json!({ "status": 200, "body": "upstream /v1/x" }),
        "{body}"
    );
    fx.exec(
        &token_b,
        r#"return await tools.demo.get({ url: "http://api.example.test/v1/y" });"#,
    )
    .await;
    // HTTPS goes through a CONNECT tunnel carrying the same credential.
    let body = fx
        .exec(&token_a, r#"try { await tools.demo.get({ url: "https://secure.example.test/" }); } catch (e) { return String(e); }"#)
        .await;
    assert!(body["result"].as_str().is_some(), "{body}");

    let seen = fx.seen();
    let request = |target: &str| {
        seen.iter()
            .find(|(_, uri, _)| uri.contains(target))
            .unwrap_or_else(|| panic!("{target} never reached the proxy: {seen:?}"))
            .clone()
    };
    assert_eq!(request("/v1/x").2, format!("Bearer {token_a}"));
    assert_eq!(request("/v1/y").2, format!("Bearer {token_b}"));
    let (method, target, auth) = request("secure.example.test");
    assert_eq!(
        (method.as_str(), target.as_str()),
        ("CONNECT", "secure.example.test:443")
    );
    assert_eq!(auth, format!("Bearer {token_a}"));
}

#[tokio::test]
async fn the_turn_token_decides_policy_and_context() {
    let fx = executor().await;
    let token = fx.token(
        "prn_a",
        ToolPolicy {
            allowlist: None,
            blocklist: Some(vec!["other".to_owned()]),
        },
    );
    let body = fx
        .exec(
            &token,
            r#"return { tools: Object.keys(tools), context: await tools.demo.context({}) };"#,
        )
        .await;
    assert_eq!(body["result"]["tools"], json!(["demo"]), "{body}");
    assert_eq!(
        body["result"]["context"],
        json!({ "thread_key": "slack:T1:C1:prn_a", "principal": "prn_from_console", "harness": "codemode" })
    );
    // Console permissions came through the proxy, with the turn's credential.
    assert!(
        fx.seen()
            .iter()
            .any(|(_, uri, auth)| uri.contains("/api/v1/sandbox/permissions")
                && *auth == format!("Bearer {token}"))
    );

    let (status, search) = fx
        .post(
            "/v1/search",
            Some(&token),
            json!({ "query": "ping another connector" }),
        )
        .await;
    assert_eq!(status, 200);
    assert!(
        search["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|hit| hit["tool"] == "demo"),
        "{search}"
    );
    let (status, _) = fx
        .post("/v1/load", Some(&token), json!({ "tool": "other" }))
        .await;
    assert_eq!(status, 404);
    let (status, load) = fx
        .post("/v1/load", Some(&token), json!({ "tool": "demo" }))
        .await;
    assert_eq!(status, 200);
    assert!(load["brief"].as_str().unwrap().contains("get(args"));
}

/// The request's hand reaches the cell and receives only its verified
/// principal-only `egress_token` in `x-centaur-egress-token` — never `turn.raw`.
#[tokio::test]
async fn exec_gives_the_cell_the_requests_hand() {
    let fx = executor().await;
    let token = fx.token("prn_hand", ToolPolicy::default());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let (egress_token, _) = fx
        .signer
        .sign_egress_only("prn_hand", "slack:T1:C1:prn_hand", "exe_1", now)
        .unwrap();
    let code = "return typeof tools.hand;";
    let hand = json!({
        "url": "http://127.0.0.1:1",
        "token": "hand-tok-1",
        "egress_token": egress_token,
    });
    for (body, expected) in [
        (json!({ "code": code, "cell_id": "c1" }), "undefined"),
        (
            json!({ "code": code, "cell_id": "c2", "hand": hand }),
            "object",
        ),
    ] {
        let (status, response) = fx.post("/v1/exec", Some(&token), body).await;
        assert_eq!(status, 200, "{response}");
        assert_eq!(response["result"], expected, "{response}");
    }

    // Spin up a fake hand server and verify x-centaur-egress-token carries only
    // the principal-only egress token (never the full turn token).
    type SeenHandHeaders = Arc<Mutex<Vec<(String, Option<String>)>>>;
    let seen_headers: SeenHandHeaders = Arc::default();
    let seen_for_srv = Arc::clone(&seen_headers);
    let hand_app = Router::new().route(
        "/tools/{name}",
        axum::routing::post(move |request: Request| {
            let seen = Arc::clone(&seen_for_srv);
            async move {
                let auth = request
                    .headers()
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned();
                let egress = request
                    .headers()
                    .get("x-centaur-egress-token")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                seen.lock().unwrap().push((auth, egress));
                axum::Json(json!({ "success": true, "output": "ok" }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hand_addr = listener.local_addr().unwrap();
    let hand_server = tokio::spawn(async move { axum::serve(listener, hand_app).await.unwrap() });

    // 1. Valid principal-only egress_token is forwarded.
    let (status, response) = fx
        .post(
            "/v1/exec",
            Some(&token),
            json!({
                "code": "return await tools.hand.exec_command({ cmd: 'echo hi' });",
                "cell_id": "c3",
                "hand": {
                    "url": format!("http://{hand_addr}"),
                    "token": "hand-tok-2",
                    "egress_token": egress_token,
                },
            }),
        )
        .await;
    assert_eq!(status, 200, "{response}");
    assert_eq!(response["ok"], true, "{response}");

    // 2. Passing a full turn token (not egress_only) as hand.egress_token is NOT forwarded.
    let (status, response) = fx
        .post(
            "/v1/exec",
            Some(&token),
            json!({
                "code": "return await tools.hand.exec_command({ cmd: 'echo hi2' });",
                "cell_id": "c4",
                "hand": {
                    "url": format!("http://{hand_addr}"),
                    "token": "hand-tok-2",
                    "egress_token": token,
                },
            }),
        )
        .await;
    assert_eq!(status, 200, "{response}");
    assert_eq!(response["ok"], true, "{response}");

    // 3. When as_of is set on the turn token, the hand is stripped completely.
    let (as_of_token, _) = fx
        .signer
        .sign(
            &TurnGrant {
                principal: "prn_hand".to_owned(),
                fallback_principal: None,
                requester: None,
                thread_key: "slack:T1:C1:prn_hand".to_owned(),
                execution_id: "exe_as_of".to_owned(),
                tools: ToolPolicy::default(),
                as_of: Some("2026-06-01T00:00:00Z".to_owned()),
            },
            now,
        )
        .unwrap();
    let (status, response) = fx
        .post(
            "/v1/exec",
            Some(&as_of_token),
            json!({
                "code": "return typeof tools.hand;",
                "cell_id": "c5",
                "hand": {
                    "url": format!("http://{hand_addr}"),
                    "token": "hand-tok-2",
                    "egress_token": egress_token,
                },
            }),
        )
        .await;
    assert_eq!(status, 200, "{response}");
    assert_eq!(response["result"], "undefined", "{response}");

    assert_eq!(
        seen_headers.lock().unwrap().as_slice(),
        &[
            ("Bearer hand-tok-2".to_owned(), Some(egress_token)),
            ("Bearer hand-tok-2".to_owned(), None),
        ]
    );
    hand_server.abort();
}

#[tokio::test]
async fn egress_only_tokens_are_rejected_with_403_on_executor_routes() {
    let fx = executor().await;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let (egress_token, _) = fx
        .signer
        .sign_egress_only("prn_hand", "slack:T1:C1:1.2", "exe_hand", now)
        .unwrap();

    for (path, body) in [
        ("/v1/exec", json!({ "code": "return 1;", "cell_id": "c1" })),
        ("/v1/search", json!({ "query": "demo" })),
        ("/v1/load", json!({ "tool": "demo" })),
    ] {
        let (status, body) = fx.post(path, Some(&egress_token), body).await;
        assert_eq!(status, 403, "{path} returned {status}: {body}");
    }
}

#[tokio::test]
async fn each_cell_gets_an_isolated_ephemeral_files_dir() {
    let fx = executor().await;
    let token_a = fx.token("prn_a", ToolPolicy::default());
    let token_b = fx.token("prn_b", ToolPolicy::default());

    // `@requires files` functions are visible in the executor's catalog.
    let (status, load) = fx
        .post("/v1/load", Some(&token_a), json!({ "tool": "demo" }))
        .await;
    assert_eq!(status, 200);
    assert!(
        load["brief"].as_str().unwrap().contains("save_and_read"),
        "{load}"
    );

    // Two concurrent cells writing the same relative path stay isolated and
    // their scratch directories are removed once each cell returns.
    let (res_a, res_b) = tokio::join!(
        fx.exec(
            &token_a,
            r#"return await tools.demo.save_and_read({ path: "out/chart.txt", text: "from-a" });"#
        ),
        fx.exec(
            &token_b,
            r#"return await tools.demo.save_and_read({ path: "out/chart.txt", text: "from-b" });"#
        ),
    );
    assert_eq!(res_a["ok"], true, "{res_a}");
    assert_eq!(res_b["ok"], true, "{res_b}");
    assert_eq!(res_a["result"]["content"], "from-a");
    assert_eq!(res_b["result"]["content"], "from-b");

    let path_a = res_a["result"]["path"].as_str().unwrap();
    let path_b = res_b["result"]["path"].as_str().unwrap();
    assert_eq!(
        path_a, "out/chart.txt",
        "ephemeral files should return relative paths"
    );
    assert_eq!(
        path_b, "out/chart.txt",
        "ephemeral files should return relative paths"
    );

    // Out-of-root errors must not leak the host temp directory path.
    let err = fx
        .exec(
            &token_a,
            r#"return await tools.demo.save_and_read({ path: "/etc/passwd", text: "x" });"#,
        )
        .await;
    assert_eq!(err["ok"], false, "{err}");
    let message = err["error"]["message"].as_str().unwrap_or("");
    assert!(
        !message.contains("codemode-cell-"),
        "error leaked host scratch dir: {message}"
    );
}

#[test]
fn cleanup_stale_scratch_dirs_removes_only_matching_directories() {
    let dir = tempfile::tempdir().unwrap();
    let stale = dir.path().join("codemode-cell-old123");
    let keep_dir = dir.path().join("unrelated-dir");
    let target = dir.path().join("real-target");
    let symlink = dir.path().join("codemode-cell-symlink");
    std::fs::create_dir_all(stale.join("nested")).unwrap();
    std::fs::write(stale.join("nested/f.txt"), "leftover").unwrap();
    std::fs::create_dir_all(&keep_dir).unwrap();
    std::fs::create_dir_all(&target).unwrap();
    std::os::unix::fs::symlink(&target, &symlink).unwrap();

    executor::cleanup_stale_scratch_dirs(dir.path());

    assert!(!stale.exists(), "stale scratch dir should be removed");
    assert!(keep_dir.exists(), "unrelated dir must be kept");
    assert!(target.exists(), "symlink target must not be touched");
    assert!(
        symlink.symlink_metadata().is_ok(),
        "symlink must not be followed"
    );
}

#[tokio::test]
async fn mcp_only_connectors_require_signed_mcp_claim() {
    let dir = tempfile::tempdir().unwrap();
    let mcp_dir = dir.path().join("centaur_subagents");
    std::fs::create_dir_all(&mcp_dir).unwrap();
    std::fs::write(
        mcp_dir.join("connector.toml"),
        "description = \"MCP subagents\"\nmcp_only = true\n",
    )
    .unwrap();
    std::fs::write(
        mcp_dir.join("index.ts"),
        "export async function spawn(): Promise<string> { return \"spawned\"; }\n",
    )
    .unwrap();

    let catalog = Arc::new(
        crate::catalog::Catalog::load_with_mcp(&[dir.path().to_path_buf()], true, true).unwrap(),
    );
    let engine = crate::engine::Engine::new(catalog, None, None, None).unwrap();
    let (priv_pem, pub_pem) = centaur_codemode_protocol::token::testing::mldsa65_pair();
    let signer =
        centaur_codemode_protocol::token::TurnTokenSigner::from_pem(priv_pem.as_bytes()).unwrap();
    let verifier =
        centaur_codemode_protocol::token::TurnTokenVerifier::from_pem(pub_pem.as_bytes()).unwrap();

    let app = executor::router(
        engine,
        executor::Config {
            verifier,
            proxy_url: "http://127.0.0.1:1".to_owned(),
            console_url: None,
            max_cells: 2,
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let grant = centaur_codemode_protocol::token::TurnGrant {
        principal: "prn_1".to_owned(),
        fallback_principal: None,
        requester: None,
        thread_key: "mcp:prn_1".to_owned(),
        execution_id: "exe_1".to_owned(),
        tools: centaur_codemode_protocol::token::ToolPolicy::default(),
        as_of: None,
    };
    let (brain_token, _) = signer.sign(&grant, now).unwrap();
    let (mcp_token, _) = signer.sign_mcp(&grant, now).unwrap();
    let http = reqwest::Client::new();

    // Brain token (even with an mcp: thread key) cannot load or exec mcp_only connectors.
    let brain_load = http
        .post(format!("http://{addr}/v1/load"))
        .bearer_auth(&brain_token)
        .json(&serde_json::json!({"tool": "centaur_subagents"}))
        .send()
        .await
        .unwrap();
    assert_eq!(brain_load.status(), reqwest::StatusCode::NOT_FOUND);

    let brain_exec: serde_json::Value = http
        .post(format!("http://{addr}/v1/exec"))
        .bearer_auth(&brain_token)
        .json(&serde_json::json!({
            "code": "return await tools.centaur_subagents.spawn();",
            "cell_id": "c1",
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(brain_exec["ok"], false, "{brain_exec}");

    // Signed MCP token CAN load and exec mcp_only connectors.
    let mcp_load = http
        .post(format!("http://{addr}/v1/load"))
        .bearer_auth(&mcp_token)
        .json(&serde_json::json!({"tool": "centaur_subagents"}))
        .send()
        .await
        .unwrap();
    assert_eq!(mcp_load.status(), reqwest::StatusCode::OK);

    let mcp_exec: serde_json::Value = http
        .post(format!("http://{addr}/v1/exec"))
        .bearer_auth(&mcp_token)
        .json(&serde_json::json!({
            "code": "return await tools.centaur_subagents.spawn();",
            "cell_id": "c2",
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(mcp_exec["ok"], true, "{mcp_exec}");
    assert_eq!(mcp_exec["result"], "spawned");

    server.abort();
}
