use std::{
    net::SocketAddr,
    path::PathBuf,
    time::{Duration, Instant},
};

use centaur_hand::{Config, RunningHand};
use serde_json::{Value, json};
use tempfile::TempDir;

struct Fixture {
    _dir: TempDir,
    workspace: PathBuf,
    token: String,
    hand: RunningHand,
    client: reqwest::Client,
}

impl Fixture {
    async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let token_file = dir.path().join("token");
        let token = "test-hand-token-secret".to_owned();
        std::fs::write(&token_file, format!("{token}\n")).unwrap();

        let hand = centaur_hand::start(Config {
            listen: SocketAddr::from(([127, 0, 0, 1], 0)),
            health_listen: SocketAddr::from(([127, 0, 0, 1], 0)),
            token_file,
            workspace: workspace.clone(),
        })
        .await
        .expect("start hand daemon");

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        Self {
            _dir: dir,
            workspace,
            token,
            hand,
            client,
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.hand.listen())
    }

    async fn call_tool(&self, name: &str, body: Value) -> (u16, Value) {
        let resp = self
            .client
            .post(format!("{}/tools/{name}", self.base_url()))
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let json: Value = resp.json().await.unwrap();
        (status, json)
    }
}

fn extract_session_id(text: &str) -> Option<i64> {
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Process running with session ID ") {
            return rest.trim().parse().ok();
        }
    }
    None
}

#[test]
fn read_token_validates_file() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing");
    assert!(centaur_hand::read_token(&missing).is_err());

    let empty = dir.path().join("empty");
    std::fs::write(&empty, "   \n").unwrap();
    assert!(centaur_hand::read_token(&empty).is_err());

    let token = dir.path().join("token");
    std::fs::write(&token, "  token-value \n").unwrap();
    assert_eq!(centaur_hand::read_token(&token).unwrap(), "token-value");
}

#[tokio::test]
async fn health_auth_and_tool_listing() {
    let fixture = Fixture::start().await;

    // Health endpoint requires no auth.
    let health = fixture
        .client
        .get(format!("http://{}/healthz", fixture.hand.health()))
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), 200);
    assert_eq!(health.text().await.unwrap(), "ok");

    // Missing and wrong bearer tokens are rejected.
    let unauth = fixture
        .client
        .get(format!("{}/tools", fixture.base_url()))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), 401);

    let wrong = fixture
        .client
        .get(format!("{}/tools", fixture.base_url()))
        .bearer_auth("wrong-token")
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), 401);

    let wrong_post = fixture
        .client
        .post(format!("{}/tools/exec_command", fixture.base_url()))
        .bearer_auth("wrong-token")
        .json(&json!({"cmd": "echo hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_post.status(), 401);

    // Valid token returns tool descriptors.
    let resp = fixture
        .client
        .get(format!("{}/tools", fixture.base_url()))
        .bearer_auth(&fixture.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let tools: Vec<Value> = resp.json().await.unwrap();
    let names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"exec_command"), "{names:?}");
    assert!(names.contains(&"write_stdin"), "{names:?}");
    assert!(names.contains(&"apply_patch"), "{names:?}");
    for tool in &tools {
        assert!(tool["description"].is_string());
        assert!(tool["input_schema"].is_object());
    }
}

#[tokio::test]
async fn unknown_tool_bad_json_and_body_cap() {
    let fixture = Fixture::start().await;

    let (status, _) = fixture.call_tool("does_not_exist", json!({})).await;
    assert_eq!(status, 404);

    let bad = fixture
        .client
        .post(format!("{}/tools/exec_command", fixture.base_url()))
        .bearer_auth(&fixture.token)
        .header("content-type", "application/json")
        .body("{not valid json")
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 400);

    let oversized = "x".repeat(5 * 1024 * 1024);
    let too_big = fixture
        .client
        .post(format!("{}/tools/exec_command", fixture.base_url()))
        .bearer_auth(&fixture.token)
        .body(oversized)
        .send()
        .await
        .unwrap();
    assert_eq!(too_big.status(), 413);
}

#[tokio::test]
async fn exec_command_write_stdin_and_apply_patch_work() {
    let fixture = Fixture::start().await;

    // Simple command in workspace.
    let (status, out) = fixture
        .call_tool("exec_command", json!({"cmd": "pwd && echo hello_hand"}))
        .await;
    assert_eq!(status, 200);
    assert_eq!(out["success"], true);
    let text = out["output"].as_str().unwrap();
    assert!(text.contains("hello_hand"), "{text}");
    assert!(
        text.contains(&fixture.workspace.display().to_string()),
        "{text}"
    );

    // Long command yields a session id; write_stdin polls it to completion.
    let (status, out) = fixture
        .call_tool(
            "exec_command",
            json!({"cmd": "sleep 1.0; echo polled_done", "yield_time_ms": 250}),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(out["success"], true);
    let session_id = extract_session_id(out["output"].as_str().unwrap())
        .expect("expected session ID in yielded output");

    let mut completed = false;
    for _ in 0..10 {
        let (status, poll) = fixture
            .call_tool(
                "write_stdin",
                json!({"session_id": session_id, "chars": "", "yield_time_ms": 1000}),
            )
            .await;
        assert_eq!(status, 200);
        assert_eq!(poll["success"], true);
        let poll_text = poll["output"].as_str().unwrap();
        if poll_text.contains("polled_done") && poll_text.contains("Process exited with code 0") {
            completed = true;
            break;
        }
    }
    assert!(completed, "write_stdin did not see command completion");

    // apply_patch edits files on disk.
    let (status, patch) = fixture
        .call_tool(
            "apply_patch",
            json!({
                "input": "*** Begin Patch\n*** Add File: hello.txt\n+from patch\n*** End Patch\n"
            }),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(patch["success"], true, "{patch}");
    assert_eq!(
        std::fs::read_to_string(fixture.workspace.join("hello.txt")).unwrap(),
        "from patch\n"
    );
}

#[tokio::test]
async fn concurrent_calls_run_concurrently() {
    let fixture = Fixture::start().await;
    let started = Instant::now();
    let (a, b) = tokio::join!(
        fixture.call_tool("exec_command", json!({"cmd": "sleep 0.4; echo one"})),
        fixture.call_tool("exec_command", json!({"cmd": "sleep 0.4; echo two"})),
    );
    let elapsed = started.elapsed();
    assert_eq!(a.0, 200);
    assert_eq!(b.0, 200);
    assert!(a.1["output"].as_str().unwrap().contains("one"));
    assert!(b.1["output"].as_str().unwrap().contains("two"));
    assert!(
        elapsed < Duration::from_millis(750),
        "expected concurrent execution, took {elapsed:?}"
    );
}

#[tokio::test]
async fn client_disconnect_kills_only_that_calls_process() {
    let fixture = Fixture::start().await;

    // 1. Start a background session that should survive another call's cancellation.
    let (status, bg) = fixture
        .call_tool(
            "exec_command",
            json!({"cmd": "sleep 2.0; echo bg_survived", "yield_time_ms": 250}),
        )
        .await;
    assert_eq!(status, 200);
    let bg_session_id =
        extract_session_id(bg["output"].as_str().unwrap()).expect("expected background session id");

    // 2. Start a foreground command over a dedicated HTTP client and abort the
    //    request once the child writes its PID.
    let pidfile = fixture.workspace.join("cancel.pid");
    let cancel_cmd = format!("echo $$ > {}; exec sleep 30", pidfile.display());
    let url = format!("{}/tools/exec_command", fixture.base_url());
    let token = fixture.token.clone();
    let cancel_client = reqwest::Client::builder().no_proxy().build().unwrap();
    let req_task = tokio::spawn(async move {
        let _ = cancel_client
            .post(url)
            .bearer_auth(token)
            .json(&json!({"cmd": cancel_cmd, "yield_time_ms": 30000}))
            .send()
            .await;
    });

    let mut pid = None;
    for _ in 0..80 {
        if let Ok(contents) = std::fs::read_to_string(&pidfile)
            && let Ok(parsed) = contents.trim().parse::<i32>()
        {
            pid = Some(parsed);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let pid = pid.expect("foreground command never wrote pidfile");

    // Disconnect the HTTP client by aborting the request task.
    req_task.abort();
    let _ = req_task.await;

    // The foreground child process must exit promptly.
    let mut exited = false;
    for _ in 0..60 {
        if !std::path::Path::new(&format!("/proc/{pid}")).exists() {
            exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        exited,
        "child process {pid} was not terminated after client disconnect"
    );

    // 3. The unrelated background session must still complete cleanly.
    let mut survived = false;
    for _ in 0..10 {
        let (status, poll) = fixture
            .call_tool(
                "write_stdin",
                json!({"session_id": bg_session_id, "chars": "", "yield_time_ms": 1500}),
            )
            .await;
        assert_eq!(status, 200);
        let text = poll["output"].as_str().unwrap();
        if text.contains("bg_survived") && text.contains("Process exited with code 0") {
            survived = true;
            break;
        }
    }
    assert!(survived, "unrelated background session did not survive");
}
