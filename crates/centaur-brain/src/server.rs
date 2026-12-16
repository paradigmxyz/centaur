//! The HTTP API api-rs calls for `nanocode` threads.

use std::{convert::Infallible, time::Duration};

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    http::{HeaderMap, StatusCode, header::AUTHORIZATION},
    middleware::{self, Next},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, post},
};
use centaur_codemode_protocol::token::{TurnClaims, TurnTokenVerifier, bearer};
use futures_util::Stream;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tracing::warn;

use crate::{
    codemode::{HandsToken, TurnToken},
    projector::{Entry, Projector, StreamEvent},
    sessions::SessionIds,
    worker::{Command, Page, SubmitError, ThreadRef},
};

/// Re-read the log at least this often, in case a wake-up was missed.
const TAIL_POLL: Duration = Duration::from_secs(5);
/// Maximum turn submission body size (allows inline base64 image attachments).
const MAX_TURN_BODY_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone)]
pub struct AppState {
    pub commands: mpsc::UnboundedSender<Command>,
    pub sessions: SessionIds,
    /// Verifies submitted Code Mode turn tokens.
    pub verifier: TurnTokenVerifier,
    /// Verifies submitted hands tokens.
    pub hands_verifier: TurnTokenVerifier,
}

impl AppState {
    /// The thread with its nanocode session, assigning one if it is new. With
    /// `pin`, a thread with no pinned system prompt pins this one (`None` pins
    /// none); see [`SessionIds::pin`].
    async fn thread(
        &self,
        thread_key: String,
        pin: Option<Option<&str>>,
    ) -> Result<ThreadRef, Box<Response>> {
        let resolved = match pin {
            Some(system_prompt) => self.sessions.pin(&thread_key, system_prompt).await,
            None => self.sessions.resolve(&thread_key).await,
        };
        match resolved {
            Ok(resolved) => Ok(ThreadRef {
                key: thread_key,
                session_id: resolved.session_id,
                system_prompt: resolved.system_prompt,
            }),
            Err(failure) => {
                warn!(%failure, "cannot resolve the thread's session");
                Err(Box::new(error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "cannot resolve the thread's session",
                )))
            }
        }
    }
}

pub fn router(state: AppState) -> Router {
    let threads = Router::new()
        .route("/v1/threads/{thread_key}", get(status))
        .route(
            "/v1/threads/{thread_key}/turns",
            post(submit).layer(DefaultBodyLimit::max(MAX_TURN_BODY_BYTES)),
        )
        .route("/v1/threads/{thread_key}/interrupt", post(interrupt))
        .route("/v1/threads/{thread_key}/events", get(events))
        // Before any body is read or stream task spawned: every thread route
        // requires a valid api-rs bearer token scoped to this thread.
        .route_layer(middleware::from_fn_with_state(state.clone(), require_auth));
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .merge(threads)
        .with_state(state)
}

#[derive(Deserialize)]
struct ThreadPath {
    thread_key: String,
}

async fn require_auth(
    State(state): State<AppState>,
    Path(ThreadPath { thread_key }): Path<ThreadPath>,
    request: Request,
    next: Next,
) -> Response {
    let Some(token) = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(bearer)
    else {
        return error(StatusCode::UNAUTHORIZED, "missing bearer token");
    };
    if let Err(failure) = state.verifier.verify_brain_request(token, &thread_key) {
        warn!(thread_key, %failure, "refused brain thread request");
        return error(StatusCode::UNAUTHORIZED, "invalid or expired bearer token");
    }
    next.run(request).await
}

#[derive(Deserialize)]
struct SubmitRequest {
    request_id: String,
    input_line: Value,
    #[serde(default)]
    steer: bool,
    /// The turn's Code Mode token, minted by api-rs. It is kept per thread,
    /// not in the nanocode submission: api-rs mints a fresh one on every
    /// retry of a request, which must not look like a different turn.
    #[serde(default)]
    tool_token: Option<String>,
    /// Optional alternate Code Mode token minted for a named bot's own
    /// principal on 1:1 Slack DMs, so `centaur_execute` can opt into bot
    /// credentials when the user's personal credentials conflict.
    #[serde(default)]
    bot_tool_token: Option<String>,
    /// The turn's hands token, a separate token for the lease API. The brain
    /// verifies it with the hands audience before storing it, so only a token
    /// minted for this thread and principal can authorize a hand.
    #[serde(default)]
    hands_token: Option<String>,
    /// The deployment's custom system prompt, from the Console; absent or
    /// blank when it has none. The thread's first turn pins it for life.
    #[serde(default)]
    system_prompt: Option<String>,
    /// Caller-supplied execution metadata for telemetry attribution.
    #[serde(default)]
    metadata: Option<Value>,
}

async fn submit(
    State(state): State<AppState>,
    Path(thread_key): Path<String>,
    headers: HeaderMap,
    Json(request): Json<SubmitRequest>,
) -> Response {
    if request.request_id.trim().is_empty() {
        return error(StatusCode::BAD_REQUEST, "request_id is required");
    }
    let traceparent = headers
        .get("traceparent")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    // Checked before anything is stored, so a rejected request leaves no
    // trace on the thread.
    let line = match serde_json::to_string(&request.input_line) {
        Ok(line) => line,
        Err(failure) => return error(StatusCode::BAD_REQUEST, &failure.to_string()),
    };
    match crate::blocks::parse(&line) {
        Ok(crate::blocks::Input::User(_)) => {}
        Ok(_) => return error(StatusCode::BAD_REQUEST, "input_line must be a user line"),
        Err(failure) => return error(StatusCode::BAD_REQUEST, &failure),
    }
    let tool_token = verified_token(&state, &thread_key, request.tool_token.as_deref());
    let bot_tool_token = verified_token(&state, &thread_key, request.bot_tool_token.as_deref());
    let hands_token = if tool_token
        .as_ref()
        .and_then(|token| token.as_of.as_deref())
        .is_some()
    {
        None
    } else {
        verified_hands_token(&state, &thread_key, request.hands_token.as_deref())
    };
    // The thread's first turn pins its custom system prompt for life.
    let system_prompt = crate::prompt::custom(request.system_prompt.as_deref());
    let thread = match state
        .thread(thread_key, Some(system_prompt.as_deref()))
        .await
    {
        Ok(thread) => thread,
        Err(response) => return *response,
    };
    let outcome = ask(&state, |reply| Command::Submit {
        thread,
        request_id: request.request_id.clone(),
        input_line: request.input_line,
        steer: request.steer,
        tool_token,
        bot_tool_token,
        hands_token,
        metadata: request.metadata,
        traceparent,
        reply,
    })
    .await;
    match outcome {
        Some(Ok(submitted)) => Json(json!({
            "request_id": request.request_id,
            "status": submitted.status,
            "created": submitted.created,
            "steered": submitted.steered,
            "model": submitted.model,
            "reasoning": submitted.reasoning,
        }))
        .into_response(),
        Some(Err(SubmitError::BadRequest(message))) => error(StatusCode::BAD_REQUEST, &message),
        Some(Err(SubmitError::Conflict(message))) => error(StatusCode::CONFLICT, &message),
        Some(Err(SubmitError::Internal(message))) => {
            error(StatusCode::INTERNAL_SERVER_ERROR, &message)
        }
        None => unavailable(),
    }
}

/// A submitted token's claims, once verified for this thread.
///
/// A token that does not verify, or was minted for another thread, is
/// dropped, not fatal: the turn still runs, only without what the token would
/// have granted, so a key mismatch or rotation never takes every `nanocode`
/// turn down. Nothing is stored for it.
fn verified(
    verifier: &TurnTokenVerifier,
    kind: &str,
    thread_key: &str,
    token: Option<&str>,
) -> Option<(String, TurnClaims)> {
    let token = token.map(str::trim).filter(|token| !token.is_empty())?;
    let claims = match verifier.verify(token) {
        Ok(claims) => claims,
        Err(failure) => {
            warn!(thread_key, %failure, "ignoring a {kind} token that does not verify");
            return None;
        }
    };
    if claims.thread_key != thread_key {
        warn!(
            thread_key,
            "ignoring a {kind} token minted for another thread"
        );
        return None;
    }
    Some((token.to_owned(), claims))
}

fn verified_token(state: &AppState, thread_key: &str, token: Option<&str>) -> Option<TurnToken> {
    let (token, claims) = verified(&state.verifier, "Code Mode", thread_key, token)?;
    Some(TurnToken {
        token,
        expires_at: claims.exp,
        as_of: claims.as_of,
    })
}

fn verified_hands_token(
    state: &AppState,
    thread_key: &str,
    token: Option<&str>,
) -> Option<HandsToken> {
    let (token, claims) = verified(&state.hands_verifier, "hands", thread_key, token)?;
    Some(HandsToken {
        token,
        expires_at: claims.exp,
        principal: claims.principal().to_owned(),
    })
}

async fn status(State(state): State<AppState>, Path(thread_key): Path<String>) -> Response {
    let thread = match state.thread(thread_key, None).await {
        Ok(thread) => thread,
        Err(response) => return *response,
    };
    match ask(&state, |reply| Command::Status { thread, reply }).await {
        Some(Ok(status)) => Json(json!({
            "running": status.running,
            "queued": status.queued,
        }))
        .into_response(),
        Some(Err(message)) => error(StatusCode::INTERNAL_SERVER_ERROR, &message),
        None => unavailable(),
    }
}

async fn interrupt(State(state): State<AppState>, Path(thread_key): Path<String>) -> Response {
    let thread = match state.thread(thread_key, None).await {
        Ok(thread) => thread,
        Err(response) => return *response,
    };
    match ask(&state, |reply| Command::Interrupt { thread, reply }).await {
        Some(Ok(request_id)) => Json(json!({
            "interrupted": request_id.is_some(),
            "request_id": request_id,
        }))
        .into_response(),
        Some(Err(message)) => error(StatusCode::INTERNAL_SERVER_ERROR, &message),
        None => unavailable(),
    }
}

#[derive(Deserialize)]
struct EventsQuery {
    after_event_id: Option<u64>,
    execution_id: Option<String>,
}

async fn events(
    State(state): State<AppState>,
    Path(thread_key): Path<String>,
    Query(query): Query<EventsQuery>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let (sender, receiver) = mpsc::channel(256);
    tokio::spawn(follow(
        state,
        thread_key,
        query.after_event_id.unwrap_or(0),
        query.execution_id,
        sender,
    ));
    let stream = futures_util::stream::unfold(receiver, |mut receiver| async move {
        receiver.recv().await.map(|event| (Ok(event), receiver))
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// Replay the thread's log from the start (the projection is stateful per
/// turn), sending events after the cursor, then tail it.
async fn follow(
    state: AppState,
    thread_key: String,
    after_event_id: u64,
    execution_id: Option<String>,
    sender: mpsc::Sender<Event>,
) {
    let mut thread = match state.sessions.resolve(&thread_key).await {
        Ok(resolved) => ThreadRef {
            key: thread_key.clone(),
            session_id: resolved.session_id,
            system_prompt: resolved.system_prompt,
        },
        Err(failure) => {
            let _ = sender
                .send(stream_error(&format!(
                    "cannot resolve the thread's session: {failure}"
                )))
                .await;
            return;
        }
    };
    let mut projector: Option<Projector> = None;
    let mut cursor = 0;
    loop {
        // Until its first turn pins a prompt the thread has no events; look
        // again each round so the stream picks that turn up.
        if thread.system_prompt.is_none()
            && let Ok(resolved) = state.sessions.resolve(&thread_key).await
        {
            thread.system_prompt = resolved.system_prompt;
        }
        let Some(page) = page(&state, &thread, cursor).await else {
            let _ = sender.send(stream_error("the brain is unavailable")).await;
            return;
        };
        let page = match page {
            Ok(page) => page,
            Err(message) => {
                let _ = sender.send(stream_error(&message)).await;
                return;
            }
        };
        let Page {
            session_id,
            events,
            next_cursor,
            has_more,
            mut wake,
        } = page;
        let projector = projector.get_or_insert_with(|| Projector::new(&session_id, &thread_key));
        for logged in &events {
            let body: Value = serde_json::from_str(logged.event.get()).unwrap_or_default();
            let entry = Entry {
                seq: logged.seq,
                request_id: logged.request_id.as_deref(),
                created_at_ms: logged.created_at,
                body: &body,
            };
            for event in projector.project(&entry) {
                if event.id <= after_event_id
                    || execution_id
                        .as_deref()
                        .is_some_and(|wanted| wanted != event.execution_id)
                {
                    continue;
                }
                let done = execution_id.is_some() && event.terminal;
                if sender.send(sse(&event)).await.is_err() {
                    return;
                }
                if done {
                    return;
                }
            }
        }
        cursor = next_cursor;
        if !has_more {
            tokio::select! {
                changed = wake.changed() => {
                    if changed.is_err() {
                        tokio::time::sleep(TAIL_POLL).await;
                    }
                }
                () = tokio::time::sleep(TAIL_POLL) => {}
                () = sender.closed() => return,
            }
        }
    }
}

async fn page(state: &AppState, thread: &ThreadRef, after: u64) -> Option<Result<Page, String>> {
    ask(state, |reply| Command::Page {
        thread: thread.clone(),
        after,
        reply,
    })
    .await
}

fn sse(event: &StreamEvent) -> Event {
    Event::default()
        .id(event.id.to_string())
        .event(event.event_type)
        .data(&event.data)
}

fn stream_error(message: &str) -> Event {
    warn!(message, "event stream failed");
    Event::default()
        .event("session.stream_error")
        .data(json!({"error": message}).to_string())
}

async fn ask<T>(
    state: &AppState,
    command: impl FnOnce(oneshot::Sender<T>) -> Command,
) -> Option<T> {
    let (reply, answer) = oneshot::channel();
    state.commands.send(command(reply)).ok()?;
    answer.await.ok()
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}

fn unavailable() -> Response {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "the nanocode worker is unavailable",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{codemode::tests::keys, worker};
    use centaur_codemode_protocol::token::{
        HANDS_AUDIENCE, ToolPolicy, TurnGrant, TurnTokenSigner,
    };

    struct Brain {
        url: String,
        signer: TurnTokenSigner,
        client: reqwest::Client,
        sessions: SessionIds,
    }

    /// A brain on an in-memory log, with Code Mode on the executor at
    /// `code_mode_url` and hands when given theirs.
    async fn brain_with(
        model_url: &str,
        code_mode_url: &str,
        hands: Option<std::sync::Arc<crate::hands::Hands>>,
    ) -> Brain {
        brain_with_tracer(model_url, code_mode_url, hands, None).await
    }

    async fn brain_with_tracer(
        model_url: &str,
        code_mode_url: &str,
        hands: Option<std::sync::Arc<crate::hands::Hands>>,
        tracer: Option<opentelemetry_sdk::trace::SdkTracer>,
    ) -> Brain {
        let (private, public) = keys::pair();
        let (commands, receiver) = mpsc::unbounded_channel();
        let code_mode = std::sync::Arc::new(
            crate::codemode::CodeMode::new(
                crate::codemode::Endpoints {
                    executor_url: code_mode_url.trim_end_matches('/').to_owned(),
                },
                tokio::runtime::Handle::current(),
            )
            .unwrap(),
        );
        worker::spawn(
            worker::Config {
                hands,
                database_url: None,
                default_model: "luna".into(),
                thinking: "low".into(),
                openai_base_url: Some(model_url.into()),
                anthropic_base_url: Some(model_url.into()),
                gemini_base_url: Some(model_url.into()),
                code_mode,
                activity_events: None,
                tracer,
                capture_transcripts: false,
                capture_tool_traces: false,
            },
            receiver,
        )
        .unwrap();
        let sessions = SessionIds::new(None).unwrap();
        let state = AppState {
            commands,
            sessions: sessions.clone(),
            verifier: TurnTokenVerifier::from_pem(public.as_bytes()).unwrap(),
            hands_verifier: TurnTokenVerifier::from_pem_for(public.as_bytes(), HANDS_AUDIENCE)
                .unwrap(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router(state)).await });
        Brain {
            url,
            signer: TurnTokenSigner::from_pem(private.as_bytes()).unwrap(),
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            sessions,
        }
    }

    impl Brain {
        fn token(&self, thread_key: &str, issued_at: i64) -> (String, i64) {
            self.token_with_as_of(thread_key, issued_at, None)
        }

        fn token_with_as_of(
            &self,
            thread_key: &str,
            issued_at: i64,
            as_of: Option<&str>,
        ) -> (String, i64) {
            let grant = TurnGrant {
                principal: "prn_channel".into(),
                fallback_principal: None,
                requester: None,
                thread_key: thread_key.into(),
                execution_id: "exe_1".into(),
                tools: ToolPolicy::default(),
                as_of: as_of.map(ToOwned::to_owned),
            };
            let (token, claims) = self.signer.sign(&grant, issued_at).unwrap();
            (token, claims.exp)
        }

        async fn submit(
            &self,
            thread_key: &str,
            request_id: &str,
            token: Option<&str>,
        ) -> (u16, Value) {
            self.submit_body(
                thread_key,
                json!({
                    "request_id": request_id,
                    "input_line": {"type": "user", "message": {"content": [{"type": "text", "text": "hi"}]}},
                    "tool_token": token,
                }),
            )
            .await
        }

        fn auth_header(&self, thread_key: &str) -> String {
            let (token, _) = self.signer.sign_brain_request(thread_key, now()).unwrap();
            format!("Bearer {token}")
        }

        async fn submit_body(&self, thread_key: &str, body: Value) -> (u16, Value) {
            let response = self
                .client
                .post(format!("{}/v1/threads/{thread_key}/turns", self.url))
                .header(AUTHORIZATION, self.auth_header(thread_key))
                .json(&body)
                .send()
                .await
                .unwrap();
            (response.status().as_u16(), response.json().await.unwrap())
        }
    }

    fn now() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    /// A hands token is verified for the `centaur-hands` audience and its
    /// claims are kept with the token; an unverifiable one is dropped.
    #[test]
    fn a_hands_token_is_verified_and_keeps_its_claims() {
        let (private, public) = keys::pair();
        let signer = TurnTokenSigner::from_pem(private.as_bytes()).unwrap();
        let grant = TurnGrant {
            principal: "prn_channel".into(),
            fallback_principal: None,
            requester: Some("prn_user".into()),
            thread_key: "slack:T:C:1".into(),
            execution_id: "exe_1".into(),
            tools: ToolPolicy::default(),
            as_of: None,
        };
        let (token, claims) = signer.sign_for(&grant, now(), HANDS_AUDIENCE).unwrap();
        let (commands, _receiver) = mpsc::unbounded_channel();
        let state = AppState {
            commands,
            sessions: SessionIds::new(None).unwrap(),
            verifier: TurnTokenVerifier::from_pem(public.as_bytes()).unwrap(),
            hands_verifier: TurnTokenVerifier::from_pem_for(public.as_bytes(), HANDS_AUDIENCE)
                .unwrap(),
        };
        let verified = verified_hands_token(&state, "slack:T:C:1", Some(&token)).unwrap();
        assert_eq!(verified.token, token);
        assert_eq!(verified.expires_at, claims.exp);
        assert_eq!(verified.principal, "prn_channel");
        assert!(verified_hands_token(&state, "slack:T:C:1", Some("junk")).is_none());
        assert!(verified_hands_token(&state, "slack:T:C:1", Some("  ")).is_none());
        assert!(
            verified_hands_token(&state, "slack:T:C:2", Some(&token)).is_none(),
            "a token for another thread is dropped"
        );
    }

    /// A brain whose model runs one cell per turn, on a mock executor.
    async fn brain_with_cells(
        gate: Option<std::sync::Arc<tokio::sync::Semaphore>>,
    ) -> (
        Brain,
        crate::codemode::tests::Seen,
        std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    ) {
        use crate::codemode::tests::{Seen, serve};
        let seen = Seen::default();
        let executor = serve(
            vec![(
                "/v1/exec",
                200,
                json!({"ok": true, "result": 1, "logs": []}),
            )],
            &seen,
        )
        .await;
        let (model_url, bodies) = model_server(gate).await;
        (brain_with(&model_url, &executor, None).await, seen, bodies)
    }

    /// A token that does not verify is dropped: the turn still runs, and its
    /// tool calls reach no executor.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_turn_token_that_does_not_verify_is_dropped_not_fatal() {
        let (brain, seen, _) = brain_with_cells(None).await;
        let (other_thread, _) = brain.token("slack:T:C:2", now());
        let (expired, _) = brain.token("slack:T:C:1", now() - 2 * 3600);
        let (private, _) = keys::pair();
        let (other_key, _) = TurnTokenSigner::from_pem(private.as_bytes())
            .unwrap()
            .sign(
                &TurnGrant {
                    principal: "prn_channel".into(),
                    fallback_principal: None,
                    requester: None,
                    thread_key: "slack:T:C:1".into(),
                    execution_id: "exe_1".into(),
                    tools: ToolPolicy::default(),
                    as_of: None,
                },
                now(),
            )
            .unwrap();
        let tokens = [
            Some(other_thread.as_str()),
            Some("junk"),
            Some(expired.as_str()),
            Some(other_key.as_str()),
            None,
        ];
        for (index, token) in tokens.into_iter().enumerate() {
            let request_id = format!("exe_{index}");
            let (status, body) = brain.submit("slack:T:C:1", &request_id, token).await;
            assert_eq!(status, 200, "{body}");
            assert_eq!(body["created"], true, "{body}");
            let stream = events(&brain, "slack:T:C:1", &request_id).await;
            assert!(stream.contains("The answer is 42."), "{stream}");
            assert!(stream.contains(crate::codemode::UNAVAILABLE), "{stream}");
        }
        assert!(seen.lock().unwrap().is_empty());
    }

    /// api-rs mints a new token for every retry of a request. The retry is the
    /// same turn, which keeps the token it was first submitted with.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_retry_is_the_same_turn_with_its_first_token() {
        let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
        let (brain, seen, _) = brain_with_cells(Some(std::sync::Arc::clone(&gate))).await;
        let thread = "slack:T:C:1";
        let (first, _) = brain.token(thread, now() - 60);
        let (second, _) = brain.token(thread, now());
        let (status, body) = brain.submit(thread, "exe_1", Some(&first)).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["created"], true);
        let (status, body) = brain.submit(thread, "exe_1", Some(&second)).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["created"], false);
        gate.add_permits(1);
        let stream = events(&brain, thread, "exe_1").await;
        assert!(stream.contains("The answer is 42."), "{stream}");
        assert_eq!(seen.lock().unwrap()[0].1, format!("Bearer {first}"));
    }

    /// With hands on, a thread's model sees `centaur_hand_checkout` alongside
    /// the Code Mode tools (still direct-only, never nanocode's own `exec`) and
    /// instructions that explain hands.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn hand_tools_and_instructions_reach_the_model_only_when_enabled() {
        use crate::hands::tests::{Seen, fake_api};
        let seen = Seen::default();
        let api = fake_api(None, 404, seen.clone()).await;
        let hands = std::sync::Arc::new(
            crate::hands::Hands::new(&format!("http://{api}"), tokio::runtime::Handle::current())
                .unwrap(),
        );
        use crate::codemode::tests::{Seen as ExecutorSeen, serve};
        let executor_seen = ExecutorSeen::default();
        let executor = serve(
            vec![(
                "/v1/exec",
                200,
                json!({"ok": true, "result": 1, "logs": []}),
            )],
            &executor_seen,
        )
        .await;
        let (model_url, bodies) = model_server(None).await;
        let brain = brain_with(&model_url, &executor, Some(hands)).await;
        let thread = "slack:T:C:11";
        let (token, _) = brain.token(thread, now());
        let (status, body) = brain.submit(thread, "exe_1", Some(&token)).await;
        assert_eq!(status, 200, "{body}");
        let stream = events(&brain, thread, "exe_1").await;
        assert!(stream.contains("The answer is 42."), "{stream}");

        let request = bodies.lock().unwrap()[0].to_string();
        for name in [crate::hands::CHECKOUT, "centaur_execute"] {
            let definition = format!("\"name\":\"{name}\"");
            assert!(
                request.contains(&definition),
                "{name} is offered: {request}"
            );
        }
        for name in ["exec", "wait"] {
            let definition = format!("\"name\":\"{name}\"");
            assert!(
                !request.contains(&definition),
                "{name} must not be offered: {request}"
            );
        }
        assert!(request.contains("[Hands]"), "{request}");

        // Without hands, the same thread gets the Code Mode tools and neither
        // nanocode's code mode nor the hand tools.
        let brain = brain_with(&model_url, &executor, None).await;
        let thread = "slack:T:C:12";
        let (token, _) = brain.token(thread, now());
        let (status, body) = brain.submit(thread, "exe_1", Some(&token)).await;
        assert_eq!(status, 200, "{body}");
        let stream = events(&brain, thread, "exe_1").await;
        assert!(stream.contains("The answer is 42."), "{stream}");
        let request = bodies.lock().unwrap().last().cloned().unwrap().to_string();
        assert!(
            request.contains("\"name\":\"centaur_execute\""),
            "{request}"
        );
        for name in [crate::hands::CHECKOUT, "exec"] {
            let definition = format!("\"name\":\"{name}\"");
            assert!(!request.contains(&definition), "{name} is off: {request}");
        }
        assert!(!request.contains("[Hands]"), "{request}");
    }

    /// A scripted OpenAI Responses endpoint: it calls `centaur_execute` once,
    /// then answers. Returns its base URL and the request bodies it saw. With
    /// a `gate`, each tool call waits for a permit.
    async fn model_server(
        gate: Option<std::sync::Arc<tokio::sync::Semaphore>>,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
        use axum::{extract::State as Shared, response::IntoResponse};
        type Bodies = std::sync::Arc<std::sync::Mutex<Vec<Value>>>;
        type Gate = Option<std::sync::Arc<tokio::sync::Semaphore>>;
        async fn responses(
            Shared((bodies, gate)): Shared<(Bodies, Gate)>,
            Json(body): Json<Value>,
        ) -> impl IntoResponse {
            // Each turn calls the tool once, then answers: answered when a
            // tool output follows the turn's own (last) user message.
            let input = body["input"].as_array().cloned().unwrap_or_default();
            let last_user = input
                .iter()
                .rposition(|item| item["role"] == "user")
                .unwrap_or(0);
            let answered = input[last_user..]
                .iter()
                .any(|item| item["type"] == "function_call_output");
            // Numbered by the tool outputs before it, so each turn's call id
            // is new.
            let turn = 1 + input
                .iter()
                .filter(|item| item["type"] == "function_call_output")
                .count();
            bodies.lock().unwrap().push(body);
            if !answered && let Some(gate) = gate {
                gate.acquire().await.unwrap().forget();
            }
            let usage = json!({
                "input_tokens": 0, "input_tokens_details": {"cached_tokens": 0},
                "output_tokens": 0, "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": 0
            });
            let response = |status: &str, output: Value| json!({"id": "resp_1", "object": "response", "model": "luna", "status": status, "output": output, "usage": usage});
            let events = if answered {
                let part =
                    json!({"type": "output_text", "text": "The answer is 42.", "annotations": []});
                let message = |status: &str, content: Value| json!({"type": "message", "id": "msg_1", "role": "assistant", "status": status, "content": content});
                vec![
                    json!({"type": "response.created", "response": response("in_progress", json!([]))}),
                    json!({"type": "response.output_item.added", "output_index": 0, "item": message("in_progress", json!([]))}),
                    json!({"type": "response.output_text.delta", "item_id": "msg_1", "output_index": 0, "content_index": 0, "delta": "The answer is 42."}),
                    json!({"type": "response.output_item.done", "output_index": 0, "item": message("completed", json!([part]))}),
                    json!({"type": "response.completed", "response": response("completed", json!([message("completed", json!([part]))]))}),
                ]
            } else {
                let call = json!({
                    "type": "function_call", "id": format!("fc_{turn}"), "call_id": format!("call_cell_{turn}"), "status": "completed",
                    "name": "centaur_execute", "arguments": "{\"code\":\"return 42\"}"
                });
                vec![
                    json!({"type": "response.created", "response": response("in_progress", json!([]))}),
                    json!({"type": "response.output_item.added", "output_index": 0, "item": call}),
                    json!({"type": "response.output_item.done", "output_index": 0, "item": call}),
                    json!({"type": "response.completed", "response": response("completed", json!([call]))}),
                ]
            };
            let stream = events
                .into_iter()
                .enumerate()
                .map(|(sequence, mut event)| {
                    event["sequence_number"] = json!(sequence);
                    format!(
                        "event: {}\ndata: {event}\n\n",
                        event["type"].as_str().unwrap()
                    )
                })
                .collect::<String>();
            ([("content-type", "text/event-stream")], stream)
        }
        let bodies = Bodies::default();
        let router = Router::new()
            .route("/v1/responses", post(responses))
            .with_state((std::sync::Arc::clone(&bodies), gate));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        (url, bodies)
    }

    async fn events(brain: &Brain, thread: &str, execution_id: &str) -> String {
        tokio::time::timeout(
            Duration::from_secs(60),
            brain
                .client
                .get(format!(
                    "{}/v1/threads/{thread}/events?execution_id={execution_id}",
                    brain.url
                ))
                .header(AUTHORIZATION, brain.auth_header(thread))
                .send()
                .await
                .unwrap()
                .text(),
        )
        .await
        .expect("the turn ends")
        .unwrap()
    }

    /// A running turn's tool calls use its own token, even after another
    /// requester's turn, with a later-expiring token, is queued behind it; the
    /// queued turn then runs with its own.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_queued_turns_token_does_not_reach_the_running_turn() {
        let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
        let (brain, seen, bodies) = brain_with_cells(Some(std::sync::Arc::clone(&gate))).await;
        let thread = "slack:T:C:8";
        let (first, _) = brain.token(thread, now() - 60);
        let (second, _) = brain.token(thread, now());
        assert_eq!(brain.submit(thread, "exe_1", Some(&first)).await.0, 200);
        tokio::time::timeout(Duration::from_secs(30), async {
            while bodies.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the first turn reaches the model");

        let (status, body) = brain.submit(thread, "exe_2", Some(&second)).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["steered"], false, "{body}");
        gate.add_permits(2);
        for execution in ["exe_1", "exe_2"] {
            let stream = events(&brain, thread, execution).await;
            assert!(stream.contains("The answer is 42."), "{stream}");
        }
        let seen = seen.lock().unwrap();
        let tokens = seen.iter().map(|entry| entry.1.clone()).collect::<Vec<_>>();
        assert_eq!(
            tokens,
            [format!("Bearer {first}"), format!("Bearer {second}")],
            "each turn used its own token"
        );
    }

    /// A model's Code Mode call reaches the executor with the turn's token,
    /// its result reaches the model, and the stream shows it as an MCP call.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_turn_runs_a_cell_through_the_executor() {
        use crate::codemode::tests::{Seen, serve};
        let seen = Seen::default();
        let executor = serve(
            vec![(
                "/v1/exec",
                200,
                json!({"ok": true, "result": {"answer": 42}, "logs": []}),
            )],
            &seen,
        )
        .await;
        let (model_url, bodies) = model_server(None).await;
        let brain = brain_with(&model_url, &executor, None).await;
        let thread = "slack:T:C:9";
        let (token, _) = brain.token(thread, now());
        let (status, body) = brain.submit(thread, "exe_1", Some(&token)).await;
        assert_eq!(status, 200, "{body}");

        let stream = tokio::time::timeout(
            Duration::from_secs(60),
            brain
                .client
                .get(format!(
                    "{}/v1/threads/{thread}/events?execution_id=exe_1",
                    brain.url
                ))
                .header(AUTHORIZATION, brain.auth_header(thread))
                .send()
                .await
                .unwrap()
                .text(),
        )
        .await
        .expect("the turn ends")
        .unwrap();
        let lines = stream
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|data| serde_json::from_str::<Value>(data).ok())
            .collect::<Vec<_>>();
        assert!(
            lines
                .iter()
                .any(|line| line["result_text"] == "The answer is 42."),
            "{stream}"
        );
        let tool_items = lines
            .iter()
            .filter(|line| line["params"]["item"]["type"] == "mcpToolCall")
            .map(|line| (line["method"].as_str().unwrap(), &line["params"]["item"]))
            .collect::<Vec<_>>();
        assert_eq!(tool_items.len(), 2, "{stream}");
        assert_eq!(tool_items[0].0, "item/started");
        assert_eq!(tool_items[1].0, "item/completed");
        let completed = tool_items[1].1;
        assert_eq!(completed["server"], "centaur");
        assert_eq!(completed["tool"], "centaur_execute");
        assert_eq!(completed["status"], "completed", "{completed}");
        assert_eq!(completed["id"], "call_cell_1");
        assert_eq!(completed["arguments"], json!({"code": "return 42"}));
        assert!(
            completed["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("\"answer\": 42")
        );

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "/v1/exec");
        assert_eq!(seen[0].1, format!("Bearer {token}"));
        assert_eq!(
            seen[0].2,
            json!({"code": "return 42", "cell_id": "call_cell_1"})
        );

        // The model sees the tools as direct functions and the instructions
        // as developer instructions.
        let bodies = bodies.lock().unwrap();
        let developer = bodies[0]["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["role"] == "developer")
            .collect::<Vec<_>>();
        let mut tool_names = Vec::new();
        let mut pending = developer
            .iter()
            .flat_map(|item| item["tools"].as_array().cloned().unwrap_or_default())
            .collect::<Vec<_>>();
        while let Some(tool) = pending.pop() {
            if let Some(nested) = tool["tools"].as_array() {
                pending.extend(nested.iter().cloned());
            } else if tool["type"] != "custom" {
                tool_names.push(tool["name"].as_str().unwrap_or_default().to_owned());
            }
        }
        // Code Mode + nanocode subagent tools: no nanocode `exec`.
        tool_names.sort();
        assert_eq!(
            tool_names,
            [
                "centaur_catalog_load",
                "centaur_catalog_search",
                "centaur_execute",
                "close_agent",
                "interrupt_agent",
                "list_agent_models",
                "list_agents",
                "send_agent_message",
                "spawn_agent",
                "submit_result",
                "wait_agent",
            ],
        );
        assert!(
            developer
                .iter()
                .any(|item| item["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|part| part["text"].as_str().is_some_and(
                        |text| text.contains(centaur_codemode_protocol::tools::INSTRUCTIONS)
                    ))),
            "the Code Mode instructions reach the model"
        );
        let output = bodies[1]["input"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["type"] == "function_call_output")
            .unwrap();
        assert_eq!(output["call_id"], "call_cell_1");
    }

    /// The developer texts of one model request, in order.
    fn developer_texts(body: &Value) -> Vec<String> {
        body["input"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|item| item["role"] == "developer")
            .flat_map(|item| item["content"].as_array().cloned().unwrap_or_default())
            .filter_map(|part| part["text"].as_str().map(str::to_owned))
            .collect()
    }

    /// A thread's first turn pins its custom system prompt, after the base
    /// prompt and the Code Mode instructions, for life: later turns keep it
    /// whatever they bring, and a new thread takes the current one. Reads
    /// before the first turn pin nothing, and a stream following the thread
    /// from before its first turn sees every turn.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_first_turn_pins_the_system_prompt() {
        let (brain, _, bodies) = brain_with_cells(None).await;
        let turn = |thread: &str, request_id: &str, system_prompt: Option<&str>| {
            let (token, _) = brain.token(thread, now());
            let mut body = json!({
                "request_id": request_id,
                "input_line": {"type": "user", "message": {"content": [{"type": "text", "text": "hi"}]}},
                "tool_token": token,
            });
            if let Some(system_prompt) = system_prompt {
                body["system_prompt"] = json!(system_prompt);
            }
            body
        };
        // The instructions of the latest model request: the developer texts
        // that carry the brain's base prompt. A pinned prompt is sent once.
        let latest = || {
            let bodies = bodies.lock().unwrap();
            developer_texts(bodies.last().unwrap())
                .into_iter()
                .filter(|text| text.contains(&crate::prompt::base(false)))
                .collect::<Vec<_>>()
        };
        let thread = "slack:T:C:prompt";

        let status = brain
            .client
            .get(format!("{}/v1/threads/{thread}", brain.url))
            .header(AUTHORIZATION, brain.auth_header(thread))
            .send()
            .await
            .unwrap();
        assert_eq!(
            status.json::<Value>().await.unwrap(),
            json!({"running": null, "queued": []})
        );
        let follower = tokio::spawn({
            let client = brain.client.clone();
            let url = format!("{}/v1/threads/{thread}/events", brain.url);
            let auth = brain.auth_header(thread);
            async move {
                let mut response = client
                    .get(url)
                    .header(AUTHORIZATION, auth)
                    .send()
                    .await
                    .unwrap();
                let mut seen = String::new();
                while seen.matches("session.execution_completed").count() < 3 {
                    match response.chunk().await.unwrap() {
                        Some(chunk) => seen.push_str(&String::from_utf8_lossy(&chunk)),
                        None => break,
                    }
                }
                seen
            }
        });

        for (request_id, system_prompt) in [
            ("exe_1", Some("  Answer like a pirate.\n")),
            ("exe_2", Some("Answer like a poet.")),
            ("exe_3", None),
        ] {
            let (status, body) = brain
                .submit_body(thread, turn(thread, request_id, system_prompt))
                .await;
            assert_eq!(status, 200, "{body}");
            let stream = events(&brain, thread, request_id).await;
            assert!(stream.contains("The answer is 42."), "{stream}");
            let instructions = latest();
            assert_eq!(instructions.len(), 1, "{instructions:?}");
            let text = &instructions[0];
            let tools = text
                .find(centaur_codemode_protocol::tools::INSTRUCTIONS)
                .expect("the Code Mode instructions reach the model");
            let custom = text.find("---\n\nAnswer like a pirate.\n").expect(text);
            assert!(tools < custom, "the custom prompt comes last");
            assert!(!text.contains("poet"), "{text}");
        }

        let other = "slack:T:C:other";
        let (status, body) = brain
            .submit_body(other, turn(other, "exe_4", Some("Answer like a poet.")))
            .await;
        assert_eq!(status, 200, "{body}");
        events(&brain, other, "exe_4").await;
        let instructions = latest();
        assert!(instructions[0].contains("---\n\nAnswer like a poet.\n"));

        let none = "slack:T:C:none";
        let (status, body) = brain
            .submit_body(none, turn(none, "exe_5", Some(" ")))
            .await;
        assert_eq!(status, 200, "{body}");
        events(&brain, none, "exe_5").await;
        let instructions = latest();
        assert!(!instructions[0].contains("Answer like"), "{instructions:?}");

        let followed = tokio::time::timeout(Duration::from_secs(30), follower)
            .await
            .expect("the follower sees every turn")
            .unwrap();
        for execution in ["exe_1", "exe_2", "exe_3"] {
            assert!(
                followed.contains(&format!("\"execution_id\":\"{execution}\"")),
                "{execution}: {followed}"
            );
        }
    }

    /// Only a valid submitted turn sets a thread up: a rejected request pins
    /// nothing, and a read in the gap between the pin and the turn creates no
    /// session, so the session starts with the turn's own model.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn only_a_valid_turn_sets_up_a_thread() {
        let (brain, _, bodies) = brain_with_cells(None).await;
        let thread = "slack:T:C:setup";
        let (token, _) = brain.token(thread, now());
        let (status, body) = brain
            .submit_body(
                thread,
                json!({
                    "request_id": "exe_0",
                    "input_line": {"type": "interrupt"},
                    "system_prompt": "Answer like a pirate.",
                }),
            )
            .await;
        assert_eq!(status, 400, "{body}");
        assert_eq!(
            brain.sessions.resolve(thread).await.unwrap().system_prompt,
            None
        );

        // The pin a submit makes before it reaches the worker, then reads.
        brain
            .sessions
            .pin(thread, Some("Answer like a poet."))
            .await
            .unwrap();
        let status = brain
            .client
            .get(format!("{}/v1/threads/{thread}", brain.url))
            .header(AUTHORIZATION, brain.auth_header(thread))
            .send()
            .await
            .unwrap();
        assert_eq!(
            status.json::<Value>().await.unwrap(),
            json!({"running": null, "queued": []})
        );
        let interrupt = brain
            .client
            .post(format!("{}/v1/threads/{thread}/interrupt", brain.url))
            .header(AUTHORIZATION, brain.auth_header(thread))
            .json(&json!({"reason": "test"}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            interrupt.json::<Value>().await.unwrap()["interrupted"],
            false
        );

        let (status, body) = brain
            .submit_body(
                thread,
                json!({
                    "request_id": "exe_1",
                    "input_line": {"type": "user", "model": "terra", "reasoning": "high", "message": {"content": [{"type": "text", "text": "hi"}]}},
                    "tool_token": token,
                    "system_prompt": "Answer like a pirate.",
                }),
            )
            .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(
            body["model"], "gpt-6.1-terra",
            "submit response reports resolved model"
        );
        assert_eq!(
            body["reasoning"], "high",
            "submit response reports resolved reasoning"
        );
        events(&brain, thread, "exe_1").await;
        let bodies = bodies.lock().unwrap();
        let last = bodies.last().unwrap();
        assert_eq!(last["model"], "gpt-6.1-terra", "the turn's model");
        assert_eq!(
            last["reasoning"]["effort"], "high",
            "the turn's thinking level"
        );
        let instructions = developer_texts(last)
            .into_iter()
            .find(|text| text.contains(&crate::prompt::base(false)))
            .unwrap();
        assert!(
            instructions.contains("Answer like a poet."),
            "the pinned prompt"
        );
        assert!(!instructions.contains("pirate"), "{instructions}");
    }

    /// Thread routes require a valid api-rs bearer token scoped to the route's
    /// thread; `/healthz` remains open for probes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn thread_routes_require_a_valid_thread_scoped_bearer_token() {
        let (brain, _, _) = brain_with_cells(None).await;
        let health = brain
            .client
            .get(format!("{}/healthz", brain.url))
            .send()
            .await
            .unwrap();
        assert_eq!(health.status(), StatusCode::OK);

        let thread = "slack:T:C:auth";
        let (wrong_thread, _) = brain
            .signer
            .sign_brain_request("slack:T:C:other", now())
            .unwrap();
        let (expired, _) = brain
            .signer
            .sign_brain_request(thread, now() - 600)
            .unwrap();
        let (turn_token, _) = brain.token(thread, now());
        let (other_private, _) = keys::pair();
        let (wrong_key, _) = TurnTokenSigner::from_pem(other_private.as_bytes())
            .unwrap()
            .sign_brain_request(thread, now())
            .unwrap();

        let bad_headers = [
            None,
            Some("Bearer junk".to_owned()),
            Some(format!("Bearer {wrong_thread}")),
            Some(format!("Bearer {expired}")),
            Some(format!("Bearer {turn_token}")),
            Some(format!("Bearer {wrong_key}")),
        ];
        for header in bad_headers {
            let apply = |mut req: reqwest::RequestBuilder| {
                if let Some(value) = &header {
                    req = req.header(AUTHORIZATION, value);
                }
                req
            };
            let status = apply(
                brain
                    .client
                    .get(format!("{}/v1/threads/{thread}", brain.url)),
            )
            .send()
            .await
            .unwrap();
            assert_eq!(status.status(), StatusCode::UNAUTHORIZED, "{header:?}");

            let submit = apply(
                brain
                    .client
                    .post(format!("{}/v1/threads/{thread}/turns", brain.url))
                    .json(&json!({
                        "request_id": "exe_unauth",
                        "input_line": {"type": "user", "message": {"content": [{"type": "text", "text": "hi"}]}},
                    })),
            )
            .send()
            .await
            .unwrap();
            assert_eq!(submit.status(), StatusCode::UNAUTHORIZED, "{header:?}");

            let interrupt = apply(
                brain
                    .client
                    .post(format!("{}/v1/threads/{thread}/interrupt", brain.url))
                    .json(&json!({"reason": "stop"})),
            )
            .send()
            .await
            .unwrap();
            assert_eq!(interrupt.status(), StatusCode::UNAUTHORIZED, "{header:?}");

            let events = apply(
                brain
                    .client
                    .get(format!("{}/v1/threads/{thread}/events", brain.url)),
            )
            .send()
            .await
            .unwrap();
            assert_eq!(events.status(), StatusCode::UNAUTHORIZED, "{header:?}");
        }
    }

    /// A Claude turn offers the brain's tools as direct tools. Without them
    /// nanocode puts the agent in Code Mode and sends no tools at all, so the
    /// model writes its `exec` calls out as text.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_claude_turn_sends_the_brain_tools() {
        use axum::{extract::State as Shared, response::IntoResponse};
        type Bodies = std::sync::Arc<std::sync::Mutex<Vec<Value>>>;
        async fn messages(
            Shared(bodies): Shared<Bodies>,
            Json(body): Json<Value>,
        ) -> impl IntoResponse {
            bodies.lock().unwrap().push(body);
            let events = [
                (
                    "message_start",
                    json!({"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant", "model": "claude-opus-5-5", "content": [], "stop_reason": null, "stop_sequence": null, "usage": {"input_tokens": 1, "output_tokens": 1}}}),
                ),
                (
                    "content_block_start",
                    json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
                ),
                (
                    "content_block_delta",
                    json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "ok"}}),
                ),
                (
                    "content_block_stop",
                    json!({"type": "content_block_stop", "index": 0}),
                ),
                (
                    "message_delta",
                    json!({"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": null}, "usage": {"output_tokens": 1}}),
                ),
                ("message_stop", json!({"type": "message_stop"})),
            ];
            let stream = events
                .into_iter()
                .map(|(event, data)| format!("event: {event}\ndata: {data}\n\n"))
                .collect::<String>();
            ([("content-type", "text/event-stream")], stream)
        }
        let bodies = Bodies::default();
        let model = Router::new()
            .route("/v1/messages", post(messages))
            .with_state(std::sync::Arc::clone(&bodies));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model_url = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, model).await });
        let brain = brain_with(&model_url, "http://127.0.0.1:9", None).await;
        let thread = "slack:T:C:77";
        let (token, _) = brain.token(thread, now());
        let (status, body) = brain
            .submit_body(
                thread,
                json!({
                    "request_id": "exe_1",
                    "input_line": {"type": "user", "model": "claude-opus-5-5", "message": {"content": [{"type": "text", "text": "hi"}]}},
                    "tool_token": token,
                }),
            )
            .await;
        assert_eq!(status, 200, "{body}");
        tokio::time::timeout(Duration::from_secs(30), events(&brain, thread, "exe_1"))
            .await
            .expect("the Claude turn finishes");

        let bodies = bodies.lock().unwrap();
        let request = bodies.first().expect("the turn reaches the model");
        let tools: Vec<&str> = request["tools"]
            .as_array()
            .map(|tools| {
                tools
                    .iter()
                    .filter_map(|tool| tool["name"].as_str())
                    .collect()
            })
            .unwrap_or_default();
        assert!(tools.contains(&"centaur_execute"), "{tools:?}");
        assert!(tools.contains(&"spawn_agent"), "{tools:?}");
        assert!(
            !request["messages"]
                .to_string()
                .contains("upgraded to Code Mode"),
            "{request}"
        );
    }

    /// A Claude turn with an `as_of` cutoff omits nanocode's built-in
    /// `WebSearch` and `WebFetch` tools (which bypass time-bounded connectors)
    /// and pins the environment date to the cutoff day.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_claude_as_of_turn_omits_web_tools_and_pins_date() {
        use axum::{extract::State as Shared, response::IntoResponse};
        type Bodies = std::sync::Arc<std::sync::Mutex<Vec<Value>>>;
        async fn messages(
            Shared(bodies): Shared<Bodies>,
            Json(body): Json<Value>,
        ) -> impl IntoResponse {
            bodies.lock().unwrap().push(body);
            let events = [
                (
                    "message_start",
                    json!({"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant", "model": "claude-opus-5-5", "content": [], "stop_reason": null, "stop_sequence": null, "usage": {"input_tokens": 1, "output_tokens": 1}}}),
                ),
                (
                    "content_block_start",
                    json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
                ),
                (
                    "content_block_delta",
                    json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "ok"}}),
                ),
                (
                    "content_block_stop",
                    json!({"type": "content_block_stop", "index": 0}),
                ),
                (
                    "message_delta",
                    json!({"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": null}, "usage": {"output_tokens": 1}}),
                ),
                ("message_stop", json!({"type": "message_stop"})),
            ];
            let stream = events
                .into_iter()
                .map(|(event, data)| format!("event: {event}\ndata: {data}\n\n"))
                .collect::<String>();
            ([("content-type", "text/event-stream")], stream)
        }
        let bodies = Bodies::default();
        let model = Router::new()
            .route("/v1/messages", post(messages))
            .with_state(std::sync::Arc::clone(&bodies));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model_url = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, model).await });
        let brain = brain_with(&model_url, "http://127.0.0.1:9", None).await;
        let thread = "slack:T:C:78";
        let (token, _) = brain.token_with_as_of(thread, now(), Some("2025-06-15T00:00:00Z"));
        let (status, body) = brain
            .submit_body(
                thread,
                json!({
                    "request_id": "exe_1",
                    "input_line": {"type": "user", "model": "claude-opus-5-5", "message": {"content": [{"type": "text", "text": "hi"}]}},
                    "tool_token": token,
                }),
            )
            .await;
        assert_eq!(status, 200, "{body}");
        tokio::time::timeout(Duration::from_secs(30), events(&brain, thread, "exe_1"))
            .await
            .expect("the Claude as_of turn finishes");

        {
            let bodies = bodies.lock().unwrap();
            let request = bodies.first().expect("the turn reaches the model");
            let tools: Vec<&str> = request["tools"]
                .as_array()
                .map(|tools| {
                    tools
                        .iter()
                        .filter_map(|tool| tool["name"].as_str())
                        .collect()
                })
                .unwrap_or_default();
            assert!(tools.contains(&"centaur_execute"), "{tools:?}");
            assert!(!tools.contains(&"WebSearch"), "{tools:?}");
            assert!(!tools.contains(&"WebFetch"), "{tools:?}");
            assert!(
                request.to_string().contains("2025-06-15"),
                "expected as_of date in Claude request: {request}"
            );
        }

        // A later turn without the pinned cutoff is rejected.
        let (no_cutoff_token, _) = brain.token(thread, now());
        let (status, body) = brain
            .submit_body(
                thread,
                json!({
                    "request_id": "exe_2",
                    "input_line": {"type": "user", "model": "claude-opus-5-5", "message": {"content": [{"type": "text", "text": "hi again"}]}},
                    "tool_token": no_cutoff_token,
                }),
            )
            .await;
        assert_eq!(status, 400, "{body}");
    }

    /// A `neon` / `gemini-4-neon` turn runs on nanocode's Antigravity harness
    /// with Centaur's system instructions and only the Code Mode tools (never
    /// local shell or filesystem tools).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn neon_turn_runs_on_antigravity_with_only_code_mode_tools() {
        let seen_requests: std::sync::Arc<std::sync::Mutex<Vec<(String, Value)>>> =
            Default::default();
        let captured = std::sync::Arc::clone(&seen_requests);
        let gemini_app =
            Router::new().fallback(move |uri: axum::http::Uri, Json(body): Json<Value>| {
                let captured = std::sync::Arc::clone(&captured);
                async move {
                    captured.lock().unwrap().push((uri.to_string(), body));
                    let chunk = json!({
                        "candidates": [{
                            "content": {
                                "role": "model",
                                "parts": [{"text": "Hello from Neon."}]
                            },
                            "finishReason": "STOP"
                        }],
                        "usageMetadata": {
                            "promptTokenCount": 12,
                            "candidatesTokenCount": 4,
                            "totalTokenCount": 16
                        }
                    });
                    let sse = format!("data: {chunk}\n\n");
                    (
                        StatusCode::OK,
                        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                        sse,
                    )
                }
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gemini_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, gemini_app).await });

        let brain = brain_with(&gemini_url, "http://127.0.0.1:1", None).await;
        let thread = "slack:T:C:neon";
        let (token, _) = brain.token(thread, now());
        let (status, body) = brain
            .submit_body(
                thread,
                json!({
                    "request_id": "exe_neon",
                    "input_line": {
                        "type": "user",
                        "model": "neon",
                        "message": {"content": [{"type": "text", "text": "say hi"}]}
                    },
                    "tool_token": token,
                    "system_prompt": "Always greet cheerfully.",
                }),
            )
            .await;
        assert_eq!(status, 200, "{body}");

        let stream = events(&brain, thread, "exe_neon").await;
        assert!(
            stream.contains("Hello from Neon."),
            "streamed reply missing Neon text: {stream}"
        );

        let recorded = seen_requests.lock().unwrap();
        assert_eq!(recorded.len(), 1, "expected one Gemini model call");
        let (uri, req_body) = &recorded[0];
        assert!(
            uri.contains("gemini-4-neon"),
            "expected gemini-4-neon in request URI, got {uri}"
        );
        let system_text: String = req_body["systemInstruction"]["parts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            system_text.contains(&crate::prompt::base(false)),
            "Centaur base prompt missing from Antigravity systemInstruction"
        );
        assert!(
            system_text.contains("Always greet cheerfully."),
            "custom system prompt missing from Antigravity systemInstruction"
        );
        let declarations: Vec<&Value> = req_body["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| t["functionDeclarations"].as_array())
            .flatten()
            .collect();
        let tool_names: Vec<&str> = declarations
            .iter()
            .filter_map(|d| d["name"].as_str())
            .collect();
        let mut expected = vec![
            centaur_codemode_protocol::tools::EXECUTE,
            centaur_codemode_protocol::tools::LOAD,
            centaur_codemode_protocol::tools::SEARCH,
            "close_agent",
            "interrupt_agent",
            "list_agents",
            "send_agent_message",
            "spawn_agent",
            "submit_result",
            "wait_agent",
        ];
        expected.sort();
        let mut actual = tool_names;
        actual.sort();
        assert_eq!(
            actual, expected,
            "Antigravity turn must expose Code Mode and subagent tools"
        );
        let spawn_decl = declarations
            .iter()
            .find(|d| d["name"] == "spawn_agent")
            .expect("spawn_agent declaration present");
        let spawn_schema = spawn_decl["parametersJsonSchema"].to_string();
        assert!(
            !spawn_schema.contains("$defs") && !spawn_schema.contains("$ref"),
            "Gemini spawn_agent schema must not contain cyclic $defs/$ref: {spawn_schema}"
        );
    }

    /// A root turn can spawn a subagent, finish its first pass while the
    /// subagent runs a Code Mode cell (inheriting the root turn's token) and
    /// calls `submit_result`, and then synthesize the final answer in a
    /// continuation pass—producing one `turn/completed` and one
    /// `session.execution_completed`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_turn_can_spawn_a_subagent_that_runs_a_cell_and_completes() {
        use crate::codemode::tests::{Seen, serve};
        use axum::extract::State;

        type Bodies = std::sync::Arc<std::sync::Mutex<Vec<Value>>>;
        type StatePair = (Bodies, std::sync::Arc<tokio::sync::Semaphore>);

        let seen = Seen::default();
        let executor = serve(
            vec![(
                "/v1/exec",
                200,
                json!({"ok": true, "result": {"answer": 42}, "logs": []}),
            )],
            &seen,
        )
        .await;

        async fn responses(
            State((bodies, root_paused)): State<StatePair>,
            Json(body): Json<Value>,
        ) -> ([(&'static str, &'static str); 1], String) {
            bodies.lock().unwrap().push(body.clone());
            let input_str = body["input"].to_string();
            let is_subagent = input_str.contains("Act as a specialist subagent.");
            let outputs: Vec<&Value> = body["input"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|item| item["type"] == "function_call_output")
                .collect();

            let usage = json!({
                "input_tokens": 10, "input_tokens_details": {"cached_tokens": 0},
                "output_tokens": 5, "output_tokens_details": {"reasoning_tokens": 0},
                "total_tokens": 15
            });
            let resp = |status: &str, output: Value| json!({"id": "resp_1", "object": "response", "model": "luna", "status": status, "output": output, "usage": usage});
            let msg_events = |id: &str, text: &str| {
                let part = json!({"type": "output_text", "text": text, "annotations": []});
                let message = |status: &str, content: Value| json!({"type": "message", "id": id, "role": "assistant", "status": status, "content": content});
                vec![
                    json!({"type": "response.created", "response": resp("in_progress", json!([]))}),
                    json!({"type": "response.output_item.added", "output_index": 0, "item": message("in_progress", json!([]))}),
                    json!({"type": "response.output_text.delta", "item_id": id, "output_index": 0, "content_index": 0, "delta": text}),
                    json!({"type": "response.output_item.done", "output_index": 0, "item": message("completed", json!([part]))}),
                    json!({"type": "response.completed", "response": resp("completed", json!([message("completed", json!([part]))]))}),
                ]
            };
            let call_events = |id: &str, call_id: &str, name: &str, args: Value| {
                let call = json!({
                    "type": "function_call", "id": id, "call_id": call_id, "status": "completed",
                    "name": name, "arguments": args.to_string()
                });
                vec![
                    json!({"type": "response.created", "response": resp("in_progress", json!([]))}),
                    json!({"type": "response.output_item.added", "output_index": 0, "item": call}),
                    json!({"type": "response.output_item.done", "output_index": 0, "item": call}),
                    json!({"type": "response.completed", "response": resp("completed", json!([call]))}),
                ]
            };

            let events = if is_subagent {
                if outputs.is_empty() {
                    // Hold the subagent until the root finishes its first pass,
                    // exercising the async `subagent-completion:...` continuation.
                    let _ = root_paused.acquire().await;
                    call_events(
                        "fc_sub_1",
                        "call_sub_cell",
                        "centaur_execute",
                        json!({"code": "return 42"}),
                    )
                } else if outputs.len() == 1 {
                    call_events(
                        "fc_sub_2",
                        "call_sub_submit",
                        "submit_result",
                        json!({"output": {"answer": 42}}),
                    )
                } else {
                    msg_events("msg_sub_done", "Submitted result.")
                }
            } else if input_str.contains("Subagent 1") {
                msg_events("msg_root_final", "Subagent answered 42.")
            } else if outputs.is_empty() {
                call_events(
                    "fc_root_1",
                    "call_root_spawn",
                    "spawn_agent",
                    json!({
                        "role": "researcher",
                        "task": "Compute 42 using centaur_execute",
                        "output_contract": {
                            "kind": "object",
                            "fields": [{"name": "answer", "schema": {"kind": "integer"}, "required": true}]
                        }
                    }),
                )
            } else {
                let gate = std::sync::Arc::clone(&root_paused);
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    gate.add_permits(1);
                });
                msg_events("msg_root_wait", "Waiting for researcher.")
            };

            let stream = events
                .into_iter()
                .enumerate()
                .map(|(sequence, mut event)| {
                    event["sequence_number"] = json!(sequence);
                    format!(
                        "event: {}\ndata: {event}\n\n",
                        event["type"].as_str().unwrap()
                    )
                })
                .collect::<String>();
            ([("content-type", "text/event-stream")], stream)
        }

        let bodies = Bodies::default();
        let root_paused = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
        let router = Router::new()
            .route("/v1/responses", post(responses))
            .with_state((std::sync::Arc::clone(&bodies), root_paused));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model_url = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });

        let brain = brain_with(&model_url, &executor, None).await;
        let thread = "slack:T:C:subagent";
        let (token, _) = brain.token(thread, now());
        let (status, body) = brain.submit(thread, "exe_sub", Some(&token)).await;
        assert_eq!(status, 200, "{body}");

        let stream = events(&brain, thread, "exe_sub").await;
        let lines: Vec<Value> = stream
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|data| serde_json::from_str::<Value>(data).ok())
            .collect();

        let turn_completed_count = lines
            .iter()
            .filter(|line| line["method"] == "turn/completed")
            .count();
        assert_eq!(turn_completed_count, 1, "{stream}");
        assert!(
            lines
                .iter()
                .any(|line| line["result_text"] == "Subagent answered 42."),
            "{stream}"
        );

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "/v1/exec");
        assert_eq!(seen[0].1, format!("Bearer {token}"));
        assert_eq!(
            seen[0].2,
            json!({"code": "return 42", "cell_id": "call_sub_cell"})
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_turn_exports_otlp_spans_and_propagates_traceparent() {
        use opentelemetry::trace::TracerProvider as _;
        use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};

        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let tracer = provider.tracer("centaur-brain");

        let seen_traceparent = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
        let seen_tp = std::sync::Arc::clone(&seen_traceparent);
        let executor_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let executor_url = format!("http://{}", executor_listener.local_addr().unwrap());
        let executor_app = Router::new().route(
            "/v1/exec",
            post(move |headers: HeaderMap| {
                let seen_tp = std::sync::Arc::clone(&seen_tp);
                async move {
                    *seen_tp.lock().unwrap() = headers
                        .get("traceparent")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);
                    Json(json!({"ok": true, "result": 1, "logs": []}))
                }
            }),
        );
        tokio::spawn(async move { axum::serve(executor_listener, executor_app).await });

        let (model_url, _) = model_server(None).await;
        let brain = brain_with_tracer(&model_url, &executor_url, None, Some(tracer)).await;
        let thread = "slack:T:C:otel";
        let (token, _) = brain.token(thread, now());
        let incoming_tp = "00-abcdef0123456789abcdef0123456789-2222222222222222-01";
        let response = brain
            .client
            .post(format!("{}/v1/threads/{thread}/turns", brain.url))
            .header(AUTHORIZATION, brain.auth_header(thread))
            .header("traceparent", incoming_tp)
            .json(&json!({
                "request_id": "exe_otel",
                "input_line": {
                    "type": "user",
                    "thread_key": thread,
                    "message": {"role": "user", "content": [{"type": "text", "text": "go"}]},
                },
                "tool_token": token,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);

        let stream = events(&brain, thread, "exe_otel").await;
        assert!(stream.contains("The answer is 42."), "{stream}");

        let spans = exporter.get_finished_spans().unwrap();
        let turn = spans
            .iter()
            .find(|s| s.name == "centaur.brain.turn")
            .expect("turn span");
        let llm_spans: Vec<_> = spans
            .iter()
            .filter(|s| s.name == "nanocode.model.call")
            .collect();
        let tool = spans
            .iter()
            .find(|s| s.name == "nanocode.tool.centaur_execute")
            .expect("tool span");

        assert_eq!(
            turn.span_context.trace_id().to_string(),
            "abcdef0123456789abcdef0123456789"
        );
        assert_eq!(turn.parent_span_id.to_string(), "2222222222222222");
        assert!(
            !llm_spans.is_empty(),
            "expected at least one nanocode.model.call span"
        );
        for llm in &llm_spans {
            assert_eq!(llm.parent_span_id, turn.span_context.span_id());
        }
        assert_eq!(tool.parent_span_id, turn.span_context.span_id());

        let forwarded = seen_traceparent
            .lock()
            .unwrap()
            .clone()
            .expect("executor should receive traceparent header");
        let expected_tp = format!(
            "00-{}-{}-01",
            turn.span_context.trace_id(),
            turn.span_context.span_id()
        );
        assert_eq!(
            forwarded, expected_tp,
            "forwarded traceparent should parent executor spans to the turn span"
        );
    }

    /// A turn submitted with a verified `bot_tool_token` advertises the
    /// `credentials` selector on `centaur_execute`, includes the credentials
    /// instructions in the prompt, and forwards `bot_tool_token` to the
    /// executor when the model calls `centaur_execute` with
    /// `credentials: "bot"`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn bot_tool_token_enables_credentials_selector_and_routes_bot_calls() {
        use crate::codemode::tests::{Seen, serve};
        use axum::{extract::State as Shared, response::IntoResponse};

        let seen = Seen::default();
        let executor = serve(
            vec![(
                "/v1/exec",
                200,
                json!({"ok": true, "result": 42, "logs": []}),
            )],
            &seen,
        )
        .await;

        let bodies: std::sync::Arc<std::sync::Mutex<Vec<Value>>> = Default::default();
        async fn responses(
            Shared(bodies): Shared<std::sync::Arc<std::sync::Mutex<Vec<Value>>>>,
            Json(body): Json<Value>,
        ) -> impl IntoResponse {
            let input = body["input"].as_array().cloned().unwrap_or_default();
            let last_user = input
                .iter()
                .rposition(|item| item["role"] == "user")
                .unwrap_or(0);
            let answered = input[last_user..]
                .iter()
                .any(|item| item["type"] == "function_call_output");
            bodies.lock().unwrap().push(body);
            let usage = json!({
                "input_tokens": 0, "input_tokens_details": {"cached_tokens": 0},
                "output_tokens": 0, "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": 0
            });
            let response = |status: &str, output: Value| json!({"id": "resp_1", "object": "response", "model": "luna", "status": status, "output": output, "usage": usage});
            let events = if answered {
                let part = json!({"type": "output_text", "text": "Done with bot creds.", "annotations": []});
                let message = |status: &str, content: Value| json!({"type": "message", "id": "msg_1", "role": "assistant", "status": status, "content": content});
                vec![
                    json!({"type": "response.created", "response": response("in_progress", json!([]))}),
                    json!({"type": "response.output_item.added", "output_index": 0, "item": message("in_progress", json!([]))}),
                    json!({"type": "response.output_text.delta", "item_id": "msg_1", "output_index": 0, "content_index": 0, "delta": "Done with bot creds."}),
                    json!({"type": "response.output_item.done", "output_index": 0, "item": message("completed", json!([part]))}),
                    json!({"type": "response.completed", "response": response("completed", json!([message("completed", json!([part]))]))}),
                ]
            } else {
                let call = json!({
                    "type": "function_call",
                    "id": "fc_bot_1",
                    "call_id": "call_bot_1",
                    "status": "completed",
                    "name": "centaur_execute",
                    "arguments": "{\"code\":\"return 42\",\"credentials\":\"bot\"}"
                });
                vec![
                    json!({"type": "response.created", "response": response("in_progress", json!([]))}),
                    json!({"type": "response.output_item.added", "output_index": 0, "item": call}),
                    json!({"type": "response.output_item.done", "output_index": 0, "item": call}),
                    json!({"type": "response.completed", "response": response("completed", json!([call]))}),
                ]
            };
            let stream = events
                .into_iter()
                .enumerate()
                .map(|(sequence, mut event)| {
                    event["sequence_number"] = json!(sequence);
                    format!(
                        "event: {}\ndata: {event}\n\n",
                        event["type"].as_str().unwrap()
                    )
                })
                .collect::<String>();
            ([("content-type", "text/event-stream")], stream)
        }

        let model_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model_url = format!("http://{}/v1", model_listener.local_addr().unwrap());
        let model_app = Router::new()
            .route("/v1/responses", post(responses))
            .with_state(bodies.clone());
        tokio::spawn(async move { axum::serve(model_listener, model_app).await });

        let brain = brain_with(&model_url, &executor, None).await;
        let thread = "slack:bot:ea:T1:D1:1700.1";
        let (user_token, _) = brain.token(thread, now());
        let (bot_token, _) = brain
            .signer
            .sign(
                &TurnGrant {
                    principal: "prn_bot_ea".into(),
                    fallback_principal: None,
                    requester: None,
                    thread_key: thread.into(),
                    execution_id: "exe_bot_1".into(),
                    tools: ToolPolicy::default(),
                    as_of: None,
                },
                now(),
            )
            .unwrap();

        let response = brain
            .client
            .post(format!("{}/v1/threads/{thread}/turns", brain.url))
            .header(AUTHORIZATION, brain.auth_header(thread))
            .json(&json!({
                "request_id": "exe_bot_1",
                "input_line": {
                    "type": "user",
                    "thread_key": thread,
                    "message": {"role": "user", "content": [{"type": "text", "text": "check gcal"}]},
                },
                "tool_token": user_token,
                "bot_tool_token": bot_token,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);

        let stream = events(&brain, thread, "exe_bot_1").await;
        assert!(stream.contains("Done with bot creds."), "{stream}");

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].1, format!("Bearer {bot_token}"));

        let bodies = bodies.lock().unwrap();
        let request_text = bodies[0].to_string();
        assert!(
            request_text.contains("[Credentials]"),
            "request should include credentials guidance: {request_text}"
        );
        assert!(
            request_text.contains("\"name\":\"centaur_execute\"")
                && request_text.contains("\"credentials\""),
            "centaur_execute tool should expose credentials selector: {request_text}"
        );
    }
}
