use std::{net::SocketAddr, path::PathBuf, time::Duration};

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
async fn health_needs_no_token_and_tools_need_the_hand_token() {
    let fixture = Fixture::start().await;

    let health = fixture
        .client
        .get(format!("http://{}/healthz", fixture.hand.health()))
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), 200);
    assert_eq!(health.text().await.unwrap(), "ok");

    let url = format!("{}/tools/exec_command", fixture.base_url());
    for bearer in [None, Some("wrong-token")] {
        let mut request = fixture.client.post(&url).json(&json!({"cmd": "echo hi"}));
        if let Some(bearer) = bearer {
            request = request.bearer_auth(bearer);
        }
        assert_eq!(request.send().await.unwrap().status(), 401, "{bearer:?}");
    }
    let (status, body) = fixture
        .call_tool("exec_command", json!({"cmd": "echo hi"}))
        .await;
    assert_eq!(status, 200, "{body}");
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
            json!({"cmd": "sleep 1.0; echo polled_done", "tty": true, "yield_time_ms": 250}),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(out["success"], true);
    // The answer is the tool's structured result: a running process reports
    // its session id as a number, ready for write_stdin.
    let session_id = out["session_id"]
        .as_i64()
        .unwrap_or_else(|| panic!("a running process reports its session id: {out}"));
    assert!(out.get("exit_code").is_none(), "{out}");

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
        if poll["exit_code"] == 0 && poll["output"].as_str().unwrap().contains("polled_done") {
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
    // Rendezvous via two files in the workspace: each command signals its own
    // arrival and waits for the other before exiting. Serial execution would
    // deadlock until timeout, whereas concurrent execution unblocks immediately
    // regardless of runner scheduling jitter.
    let a_ready = fixture.workspace.join("a_ready");
    let b_ready = fixture.workspace.join("b_ready");
    let cmd_a = format!(
        "touch '{}' && i=0; while [ ! -f '{}' ]; do i=$((i+1)); [ $i -ge 200 ] && exit 1; sleep 0.05; done; echo one",
        a_ready.display(),
        b_ready.display()
    );
    let cmd_b = format!(
        "touch '{}' && i=0; while [ ! -f '{}' ]; do i=$((i+1)); [ $i -ge 200 ] && exit 1; sleep 0.05; done; echo two",
        b_ready.display(),
        a_ready.display()
    );
    let (a, b) = tokio::join!(
        fixture.call_tool(
            "exec_command",
            json!({"cmd": cmd_a, "yield_time_ms": 15000})
        ),
        fixture.call_tool(
            "exec_command",
            json!({"cmd": cmd_b, "yield_time_ms": 15000})
        ),
    );
    assert_eq!(a.0, 200);
    assert_eq!(b.0, 200);
    assert_eq!(a.1["exit_code"], 0, "call A did not rendezvous: {}", a.1);
    assert_eq!(b.1["exit_code"], 0, "call B did not rendezvous: {}", b.1);
    assert!(a.1["output"].as_str().unwrap().contains("one"));
    assert!(b.1["output"].as_str().unwrap().contains("two"));
}

#[tokio::test]
async fn client_disconnect_kills_only_that_calls_process() {
    let fixture = Fixture::start().await;

    // 1. Start a background session that should survive another call's cancellation.
    let (status, bg) = fixture
        .call_tool(
            "exec_command",
            json!({"cmd": "sleep 2.0; echo bg_survived", "tty": true, "yield_time_ms": 250}),
        )
        .await;
    assert_eq!(status, 200);
    let bg_session_id = bg["session_id"].as_i64().expect("background session id");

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
        if poll["exit_code"] == 0 && poll["output"].as_str().unwrap().contains("bg_survived") {
            survived = true;
            break;
        }
    }
    assert!(survived, "unrelated background session did not survive");
}

#[tokio::test]
async fn files_endpoint_streams_and_enforces_workspace_containment() {
    let fixture = Fixture::start().await;
    let file_url = |path: &str| {
        reqwest::Url::parse_with_params(&format!("{}/files", fixture.base_url()), &[("path", path)])
            .unwrap()
    };

    // Both GET and PUT require the hand bearer token.
    assert_eq!(
        fixture
            .client
            .get(file_url("a.txt"))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        fixture
            .client
            .put(file_url("a.txt"))
            .bearer_auth("wrong-token")
            .body("hi")
            .send()
            .await
            .unwrap()
            .status(),
        401
    );

    // PUT creates nested directories atomically and GET streams exact bytes back.
    let payload: Vec<u8> = (0u8..=255).cycle().take(12 * 1024 * 1024).collect();
    let put = fixture
        .client
        .put(file_url("out/nested/blob.bin"))
        .bearer_auth(&fixture.token)
        .body(payload.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(put.status(), 200);
    let put_json: Value = put.json().await.unwrap();
    assert_eq!(put_json["path"], "out/nested/blob.bin");
    assert_eq!(put_json["bytes"], payload.len() as u64);

    let get = fixture
        .client
        .get(file_url("out/nested/blob.bin"))
        .bearer_auth(&fixture.token)
        .send()
        .await
        .unwrap();
    assert_eq!(get.status(), 200);
    assert_eq!(
        get.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/octet-stream")
    );
    assert_eq!(
        get.headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok()),
        Some(payload.len().to_string().as_str())
    );
    assert_eq!(get.bytes().await.unwrap().as_ref(), payload.as_slice());

    // Workspace-absolute paths inside the workspace also work.
    let abs = fixture.workspace.join("out/nested/blob.bin");
    let get_abs = fixture
        .client
        .get(file_url(abs.to_str().unwrap()))
        .bearer_auth(&fixture.token)
        .send()
        .await
        .unwrap();
    assert_eq!(get_abs.status(), 200);

    // Missing file -> 404.
    assert_eq!(
        fixture
            .client
            .get(file_url("does/not/exist"))
            .bearer_auth(&fixture.token)
            .send()
            .await
            .unwrap()
            .status(),
        404
    );

    // Directory -> 400 for both GET and PUT.
    assert_eq!(
        fixture
            .client
            .get(file_url("out"))
            .bearer_auth(&fixture.token)
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    assert_eq!(
        fixture
            .client
            .put(file_url("out"))
            .bearer_auth(&fixture.token)
            .body("nope")
            .send()
            .await
            .unwrap()
            .status(),
        400
    );

    // Invalid paths and escapes -> 400.
    for bad in [
        "",
        "../escape",
        "out/../../escape",
        "/etc/hostname",
        "./out/a",
    ] {
        assert_eq!(
            fixture
                .client
                .get(file_url(bad))
                .bearer_auth(&fixture.token)
                .send()
                .await
                .unwrap()
                .status(),
            400,
            "GET {bad:?}"
        );
        assert_eq!(
            fixture
                .client
                .put(file_url(bad))
                .bearer_auth(&fixture.token)
                .body("x")
                .send()
                .await
                .unwrap()
                .status(),
            400,
            "PUT {bad:?}"
        );
    }

    // Symlink escaping the workspace -> 403 on GET; PUT over symlink replaces
    // the link itself without touching the outside target.
    let outside = fixture._dir.path().join("outside-secret");
    std::fs::write(&outside, "secret").unwrap();
    std::os::unix::fs::symlink(&outside, fixture.workspace.join("link")).unwrap();
    assert_eq!(
        fixture
            .client
            .get(file_url("link"))
            .bearer_auth(&fixture.token)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    let replace = fixture
        .client
        .put(file_url("link"))
        .bearer_auth(&fixture.token)
        .body("safe")
        .send()
        .await
        .unwrap();
    assert_eq!(replace.status(), 200);
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "secret");
    assert_eq!(
        std::fs::read_to_string(fixture.workspace.join("link")).unwrap(),
        "safe"
    );

    // Symlink in parent directory -> 403 for both GET and PUT without touching outside dir.
    let outside_dir = fixture._dir.path().join("outside-dir");
    std::fs::create_dir(&outside_dir).unwrap();
    std::fs::write(outside_dir.join("data.txt"), "private").unwrap();
    std::os::unix::fs::symlink(&outside_dir, fixture.workspace.join("dirlink")).unwrap();
    assert_eq!(
        fixture
            .client
            .get(file_url("dirlink/data.txt"))
            .bearer_auth(&fixture.token)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        fixture
            .client
            .put(file_url("dirlink/new.txt"))
            .bearer_auth(&fixture.token)
            .body("x")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert!(!outside_dir.join("new.txt").exists());

    // FIFO inside workspace -> 400 immediately without blocking for a writer.
    let fifo_status = std::process::Command::new("mkfifo")
        .arg(fixture.workspace.join("pipe"))
        .status()
        .unwrap();
    assert!(fifo_status.success());
    let fifo_resp = tokio::time::timeout(
        Duration::from_secs(2),
        fixture
            .client
            .get(file_url("pipe"))
            .bearer_auth(&fixture.token)
            .send(),
    )
    .await
    .expect("GET on FIFO must not block")
    .unwrap();
    assert_eq!(fifo_resp.status(), 400);

    // PUT advertising Content-Length > 100 MiB is rejected upfront without creating parent dirs.
    let oversized_len = (100u64 * 1024 * 1024 + 1).to_string();
    let oversized_resp = fixture
        .client
        .put(file_url("never-created/big.bin"))
        .bearer_auth(&fixture.token)
        .header("content-length", oversized_len)
        .body(reqwest::Body::wrap_stream(futures_util::stream::pending::<
            Result<Vec<u8>, std::io::Error>,
        >()))
        .send()
        .await
        .unwrap();
    assert_eq!(oversized_resp.status(), 413);
    assert!(!fixture.workspace.join("never-created").exists());
}
