//! MCP-only `nanocode` subagent API under `/api/v1/sandbox/subagents`.
//!
//! Only MCP Code Mode callers receive `Capability::SandboxSubagents`—either via
//! a signed `TurnClaims.mcp` token on the shared executor or a legacy
//! per-principal Code Mode sandbox. Every subagent runs as a
//! `HarnessType::Nanocode` session in `mcp-subagent:<principal_oid>:<subagent_id>`,
//! strictly bound to the caller's principal.

use std::time::{Duration, Instant};

use axum::{
    Json,
    extract::{Path, State},
    routing::post,
};
use centaur_console_db::{
    ConsoleProxy,
    areas::bots::{BotSessionRuntime, find_bot_runtime_by_slug, resolve_principal_caller_roles},
    oid,
};
use centaur_session_core::{
    HarnessType, MessageRole, SessionEvent, SessionExecution, SessionMessageInput, ThreadKey,
};
use centaur_session_runtime::{
    ExecuteSessionInput, HarnessConflictPolicy, HarnessSelection, SessionRuntime,
    SessionRuntimeError,
};
use centaur_session_sqlx::SessionStoreError;
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::timeout;

use crate::{
    ApiError, AppState,
    auth::Capability,
    console::{guard::GuardedRoutes, sandbox::SandboxContext},
};

const THREAD_PREFIX: &str = "mcp-subagent";
const SUBAGENT_ID_PREFIX: &str = "sa_";
const SUBAGENT_ID_HEX_LEN: usize = 32;
const MAX_PROMPT_BYTES: usize = 256 * 1024;
const DEFAULT_WAIT_TIMEOUT_SECS: u64 = 60;
const MAX_WAIT_TIMEOUT_SECS: u64 = 120;

/// Routes under `/api/v1/sandbox` (paths relative to that prefix).
pub(crate) fn sandbox(routes: GuardedRoutes) -> GuardedRoutes {
    routes
        .sandbox(
            "/subagents",
            post(spawn_subagent),
            Capability::SandboxSubagents,
        )
        .sandbox(
            "/subagents/{id}/wait",
            post(wait_subagent),
            Capability::SandboxSubagents,
        )
        .sandbox(
            "/subagents/{id}/message",
            post(message_subagent),
            Capability::SandboxSubagents,
        )
        .sandbox(
            "/subagents/{id}/interrupt",
            post(interrupt_subagent),
            Capability::SandboxSubagents,
        )
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpawnRequest {
    prompt: String,
    #[serde(default)]
    bot: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct WaitRequest {
    /// Seconds to wait (`0` for non-blocking snapshot; default `60`, max `120`).
    #[serde(default)]
    timeout_secs: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MessageRequest {
    message: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct InterruptRequest {
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Debug, Default)]
struct TurnOutcome {
    status: String,
    done: bool,
    execution_id: Option<String>,
    output: Option<String>,
    error: Option<String>,
}

fn require_mcp_principal(context: &SandboxContext) -> Result<(i64, String), ApiError> {
    let allowed = context
        .proxy
        .as_ref()
        .is_some_and(ConsoleProxy::is_mcp_codemode)
        || crate::console::sandbox::is_mcp_codemode_claims(&context.claims);
    if !allowed {
        return Err(ApiError::Forbidden(
            "subagents are only available from MCP Code Mode".to_owned(),
        ));
    }
    let principal_id = context
        .principal_id()
        .ok_or_else(|| ApiError::Forbidden("caller has no bound principal".to_owned()))?;
    Ok((principal_id, oid("prn", principal_id)))
}

fn generate_subagent_id() -> Result<String, ApiError> {
    let mut bytes = [0u8; SUBAGENT_ID_HEX_LEN / 2];
    getrandom::fill(&mut bytes)
        .map_err(|error| ApiError::Internal(format!("generating subagent id: {error}")))?;
    Ok(format!("{SUBAGENT_ID_PREFIX}{}", hex::encode(bytes)))
}

fn validate_subagent_id(raw: &str) -> Result<&str, ApiError> {
    let valid = raw.strip_prefix(SUBAGENT_ID_PREFIX).is_some_and(|hex| {
        hex.len() == SUBAGENT_ID_HEX_LEN
            && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    });
    if !valid {
        return Err(ApiError::BadRequest(format!("invalid subagent id {raw:?}")));
    }
    Ok(raw)
}

fn subagent_thread_key(principal_oid: &str, id: &str) -> Result<ThreadKey, ApiError> {
    validate_subagent_id(id)?;
    ThreadKey::parse(format!("{THREAD_PREFIX}:{principal_oid}:{id}")).map_err(ApiError::from)
}

fn validate_text(raw: &str, field: &str) -> Result<String, ApiError> {
    if raw.len() > MAX_PROMPT_BYTES {
        return Err(ApiError::PayloadTooLarge(format!(
            "{field} exceeds maximum size of {MAX_PROMPT_BYTES} bytes"
        )));
    }
    if raw.trim().is_empty() {
        return Err(ApiError::BadRequest(format!("{field} must not be blank")));
    }
    Ok(raw.to_owned())
}

fn clean_opt(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|s| !s.is_empty())
}

fn metadata_str<'a>(metadata: &'a Value, key: &str) -> Option<&'a str> {
    clean_opt(metadata.get(key).and_then(Value::as_str))
}

fn nanocode_input_line(text: &str) -> String {
    json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": [{ "type": "text", "text": text }],
        },
    })
    .to_string()
}

async fn admit_bot_for_principal(
    state: &AppState,
    principal_id: i64,
    bot_slug: &str,
) -> Result<BotSessionRuntime, ApiError> {
    let pool = state.console_db()?;
    let bot = find_bot_runtime_by_slug(&pool, bot_slug)
        .await
        .map_err(|error| ApiError::Internal(format!("failed to load bot {bot_slug:?}: {error}")))?
        .ok_or_else(|| ApiError::NotFound(format!("bot {bot_slug:?} not found")))?;
    if !bot.enabled {
        return Err(ApiError::BotAccessDenied(format!(
            "bot {bot_slug:?} is disabled"
        )));
    }
    let roles = resolve_principal_caller_roles(&pool, principal_id)
        .await
        .map_err(|error| {
            ApiError::Internal(format!("failed to resolve roles for {bot_slug:?}: {error}"))
        })?;
    if !roles.is_allowed(&bot.access_mode, &bot.allowed_role_ids) {
        return Err(ApiError::BotAccessDenied(format!(
            "caller is not permitted to invoke bot {bot_slug:?}"
        )));
    }
    Ok(bot)
}

async fn load_owned_thread(
    runtime: &SessionRuntime,
    principal_oid: &str,
    raw_id: &str,
) -> Result<(String, ThreadKey), ApiError> {
    let id = validate_subagent_id(raw_id)?.to_owned();
    let thread_key = subagent_thread_key(principal_oid, &id)?;
    let session = match runtime.session(&thread_key).await {
        Ok(session) => session,
        Err(SessionRuntimeError::Store(SessionStoreError::NotFound { .. })) => {
            return Err(ApiError::NotFound(format!("subagent {id:?} not found")));
        }
        Err(error) => return Err(error.into()),
    };
    if session.iron_control_principal.as_deref() != Some(principal_oid) {
        return Err(ApiError::NotFound(format!("subagent {id:?} not found")));
    }
    Ok((id, thread_key))
}

async fn enqueue_turn(
    runtime: &SessionRuntime,
    thread_key: &ThreadKey,
    text: &str,
) -> Result<SessionExecution, ApiError> {
    let message = SessionMessageInput {
        client_message_id: None,
        role: MessageRole::User,
        parts: vec![json!({ "type": "text", "text": text })],
        metadata: json!({ "source": "mcp_subagent" }),
    };
    runtime.append_messages(thread_key, &[message]).await?;

    let execution = runtime
        .enqueue_session_execution(
            thread_key,
            ExecuteSessionInput {
                idempotency_key: None,
                metadata: Some(json!({ "source": "mcp_subagent" })),
                input_lines: vec![nanocode_input_line(text)],
                idle_timeout_ms: None,
                max_duration_ms: None,
            },
        )
        .await?;

    let _ = runtime
        .merge_session_metadata(
            thread_key,
            &json!({ "last_execution_id": execution.execution_id }),
        )
        .await;
    Ok(execution)
}

fn apply_terminal_event(outcome: &mut TurnOutcome, event: &SessionEvent) -> bool {
    let payload_str = |key: &str| {
        event
            .payload
            .get(key)
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    };
    match event.event_type.as_str() {
        "session.execution_completed" => {
            outcome.status = "completed".to_owned();
            outcome.output = payload_str("result_text");
            outcome.error = None;
        }
        "session.execution_failed" => {
            outcome.status = "failed".to_owned();
            outcome.error = payload_str("error").or_else(|| Some("execution failed".to_owned()));
        }
        "session.execution_cancelled" => {
            outcome.status = "cancelled".to_owned();
            outcome.error = payload_str("reason");
        }
        _ => return false,
    }
    outcome.done = true;
    outcome.execution_id = event
        .execution_id
        .clone()
        .or_else(|| payload_str("execution_id"))
        .or_else(|| outcome.execution_id.take());
    true
}

async fn spawn_subagent(
    State(state): State<AppState>,
    context: SandboxContext,
    Json(body): Json<SpawnRequest>,
) -> Result<Json<Value>, ApiError> {
    let (principal_id, principal_oid) = require_mcp_principal(&context)?;
    let runtime = state.runtime()?;
    let prompt = validate_text(&body.prompt, "prompt")?;
    let bot = match clean_opt(body.bot.as_deref()) {
        Some(slug) => Some(admit_bot_for_principal(&state, principal_id, slug).await?),
        None => None,
    };

    let id = generate_subagent_id()?;
    let thread_key = subagent_thread_key(&principal_oid, &id)?;
    let mut session_meta =
        serde_json::Map::from_iter([("source".to_owned(), json!("mcp_subagent"))]);
    if let Some(bot) = bot.as_ref() {
        session_meta.insert("bot_slug".to_owned(), json!(bot.slug));
    }

    runtime
        .create_or_get_session_with_principal_and_as_of(
            &thread_key,
            HarnessSelection::Explicit(HarnessType::Nanocode),
            None,
            Some(Value::Object(session_meta)),
            HarnessConflictPolicy::Reject,
            Some(&principal_oid),
            None,
        )
        .await?;

    let execution = enqueue_turn(&runtime, &thread_key, &prompt).await?;

    Ok(Json(json!({
        "data": {
            "id": id,
            "thread_key": thread_key,
            "execution_id": execution.execution_id,
            "status": execution.status.to_string(),
            "bot": bot.map(|b| b.slug),
        }
    })))
}

async fn wait_subagent(
    State(state): State<AppState>,
    context: SandboxContext,
    Path(raw_id): Path<String>,
    body: Option<Json<WaitRequest>>,
) -> Result<Json<Value>, ApiError> {
    let (_principal_id, principal_oid) = require_mcp_principal(&context)?;
    let runtime = state.runtime()?;
    let (id, thread_key) = load_owned_thread(&runtime, &principal_oid, &raw_id).await?;
    let timeout_secs = body
        .and_then(|Json(req)| req.timeout_secs)
        .unwrap_or(DEFAULT_WAIT_TIMEOUT_SECS)
        .min(MAX_WAIT_TIMEOUT_SECS);
    let started = Instant::now();

    let status = runtime.brain_thread_status(&thread_key).await?;
    let active_exec = status.queued.into_iter().last().or(status.running);
    let target_exec = match active_exec.as_ref() {
        Some(exec_id) => Some(exec_id.clone()),
        None => runtime
            .session_metadata(&thread_key)
            .await
            .ok()
            .and_then(|meta| metadata_str(&meta, "last_execution_id").map(ToOwned::to_owned)),
    };

    let mut outcome = TurnOutcome {
        status: if target_exec.is_some() {
            "running".to_owned()
        } else {
            "idle".to_owned()
        },
        done: target_exec.is_none(),
        execution_id: target_exec.clone(),
        output: None,
        error: None,
    };

    // Non-blocking snapshot (`timeout_secs == 0`) returns immediately while
    // active; otherwise replay/tail the target execution from `centaur-brain`.
    if !(timeout_secs == 0 && active_exec.is_some())
        && let Some(exec_id) = target_exec
    {
        let mut stream = runtime.brain_events(&thread_key, 0, Some(&exec_id)).await?;
        let wait_for = Duration::from_secs(if timeout_secs == 0 { 2 } else { timeout_secs });
        let wait_result = timeout(wait_for, async {
            while let Some(item) = stream.next().await {
                let event = item.map_err(SessionRuntimeError::from)?;
                if apply_terminal_event(&mut outcome, &event) {
                    break;
                }
            }
            Ok::<(), ApiError>(())
        })
        .await;
        match wait_result {
            Ok(Err(error)) => return Err(error),
            Ok(Ok(())) if !outcome.done => {
                let live = runtime.brain_thread_status(&thread_key).await?;
                if live.running.is_none() && live.queued.is_empty() {
                    outcome.status = "unknown".to_owned();
                    outcome.done = true;
                }
            }
            Ok(Ok(())) | Err(_) => {}
        }
    }

    Ok(Json(json!({
        "data": {
            "id": id,
            "thread_key": thread_key,
            "execution_id": outcome.execution_id,
            "status": outcome.status,
            "done": outcome.done,
            "output": outcome.output,
            "error": outcome.error,
            "elapsed_ms": started.elapsed().as_millis() as u64,
        }
    })))
}

async fn message_subagent(
    State(state): State<AppState>,
    context: SandboxContext,
    Path(raw_id): Path<String>,
    Json(body): Json<MessageRequest>,
) -> Result<Json<Value>, ApiError> {
    let (principal_id, principal_oid) = require_mcp_principal(&context)?;
    let runtime = state.runtime()?;
    let (id, thread_key) = load_owned_thread(&runtime, &principal_oid, &raw_id).await?;
    let text = validate_text(&body.message, "message")?;

    let metadata = runtime
        .session_metadata(&thread_key)
        .await
        .unwrap_or(Value::Null);
    if let Some(slug) = metadata_str(&metadata, "bot_slug") {
        admit_bot_for_principal(&state, principal_id, slug).await?;
    }

    let execution = enqueue_turn(&runtime, &thread_key, &text).await?;
    let status_str = execution.status.to_string();
    Ok(Json(json!({
        "data": {
            "id": id,
            "thread_key": thread_key,
            "execution_id": execution.execution_id,
            "status": status_str,
            "queued": status_str == "queued",
        }
    })))
}

async fn interrupt_subagent(
    State(state): State<AppState>,
    context: SandboxContext,
    Path(raw_id): Path<String>,
    body: Option<Json<InterruptRequest>>,
) -> Result<Json<Value>, ApiError> {
    let (_principal_id, principal_oid) = require_mcp_principal(&context)?;
    let runtime = state.runtime()?;
    let (id, thread_key) = load_owned_thread(&runtime, &principal_oid, &raw_id).await?;
    let reason = body
        .and_then(|Json(req)| req.reason)
        .as_deref()
        .and_then(|s| clean_opt(Some(s)))
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| "Interrupted from MCP subagent connector".to_owned());

    let outcome = runtime
        .interrupt_active_execution(&thread_key, &reason)
        .await?;

    Ok(Json(json!({
        "data": {
            "id": id,
            "thread_key": thread_key,
            "interrupted": outcome.interrupted,
            "execution_id": outcome.execution_id,
        }
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::console::sandbox::{SandboxClaims, SandboxSlackClaims};

    fn mcp_context(is_codemode: bool, principal_id: Option<i64>) -> SandboxContext {
        SandboxContext {
            proxy: Some(ConsoleProxy {
                id: 7,
                name: "cm-proxy".to_owned(),
                labels: if is_codemode {
                    json!({ "centaur.ai/workload": "codemode" })
                } else {
                    json!({})
                },
                principal_id,
            }),
            claims: SandboxClaims {
                sub: principal_id.map(|id| oid("prn", id)).unwrap_or_default(),
                sandbox_id: "cm-proxy".to_owned(),
                proxy_id: oid("prx", 7),
                binding: String::new(),
                requester: String::new(),
                capabilities: vec!["sandbox.subagents".to_owned()],
                slack: SandboxSlackClaims::default(),
                console_delegate: false,
                iat: None,
                exp: None,
            },
        }
    }

    #[test]
    fn subagent_id_validation_rejects_traversal_and_colons() {
        let valid = generate_subagent_id().unwrap();
        assert_eq!(validate_subagent_id(&valid).unwrap(), valid);
        for bad in [
            "sa_short",
            "sa_0123456789abcdef0123456789ABCDEF",
            "sa_0123456789abcdef0123456789abcd:extra",
            "../other",
        ] {
            assert!(validate_subagent_id(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn require_mcp_principal_rejects_non_codemode_and_shared_executor() {
        assert_eq!(
            require_mcp_principal(&mcp_context(true, Some(42))).unwrap(),
            (42, oid("prn", 42))
        );
        assert!(matches!(
            require_mcp_principal(&mcp_context(false, Some(42))),
            Err(ApiError::Forbidden(_))
        ));
        let mut brain_claims = mcp_context(true, Some(42)).claims;
        brain_claims.binding = "codemode".to_owned();
        brain_claims.sandbox_id = "codemode".to_owned();
        brain_claims.proxy_id.clear();
        let brain_shared = SandboxContext {
            proxy: None,
            claims: brain_claims.clone(),
        };
        assert!(matches!(
            require_mcp_principal(&brain_shared),
            Err(ApiError::Forbidden(_))
        ));

        let mut mcp_executor_claims = brain_claims;
        mcp_executor_claims.sandbox_id = "mcp-codemode".to_owned();
        let mcp_executor = SandboxContext {
            proxy: None,
            claims: mcp_executor_claims,
        };
        assert_eq!(
            require_mcp_principal(&mcp_executor).unwrap(),
            (42, oid("prn", 42))
        );
    }

    #[test]
    fn nanocode_input_line_builds_valid_blocks_protocol_json() {
        let parsed: Value = serde_json::from_str(&nanocode_input_line("hello")).unwrap();
        assert_eq!(parsed["type"], "user");
        assert_eq!(parsed["message"]["role"], "user");
        assert_eq!(parsed["message"]["content"][0]["text"], "hello");
    }
}
