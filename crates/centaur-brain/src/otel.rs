//! OpenTelemetry spans for `centaur-brain` turns, model calls, and tool calls.
//!
//! Emits one root (or parented) span per turn (`centaur.brain.turn`), a child
//! `LLM` span per model call (`nanocode.model.call`), and a child `TOOL` span
//! per tool invocation (`nanocode.tool.<name>`), carrying Laminar-compatible
//! session, usage, and tool attributes.
//!
//! Transcript capture (user prompt and assistant answer text) is opt-in via
//! `CENTAUR_TELEMETRY_CAPTURE_TRANSCRIPTS`, matching `harness-server`.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    env,
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use opentelemetry::{
    Context, KeyValue,
    trace::{
        Span as _, SpanBuilder, SpanContext, SpanId, SpanKind, Status, TraceContextExt as _,
        TraceFlags, TraceId, TraceState,
    },
};
use opentelemetry_sdk::trace::{SdkTracer, Span as SdkSpan};
use serde_json::{Value, json};

const LAMINAR_METADATA_PREFIX: &str = "lmnr.association.properties.metadata.";
const TRANSCRIPT_CAPTURE_ENV: &str = "CENTAUR_TELEMETRY_CAPTURE_TRANSCRIPTS";
const MAX_SPAN_IO_BYTES: usize = 60 * 1024;
const TRUNCATION_SUFFIX: &str = "…[truncated]";
const MAX_PENDING_TURNS: usize = 64;
const MAX_ACTIVE_TOOLS: usize = 128;
const MAX_FINISHED_TOOLS: usize = 1024;

/// Fast substring pre-filter on raw nanocode log JSON so high-frequency token
/// delta events are not parsed when only OTLP tracing needs them.
pub(crate) fn needs_event(raw: &str) -> bool {
    raw.contains("\"running\"")
        || raw.contains("\"result\"")
        || raw.contains("\"model.call.")
        || raw.contains("\"tool.call\"")
        || raw.contains("\"tool.result\"")
}

/// Validates a W3C `traceparent` header (`00-<32 hex>-<16 hex>-<2 hex>`) with
/// non-zero trace and span ids.
pub(crate) fn parse_traceparent(raw: &str) -> Option<SpanContext> {
    let trimmed = raw.trim();
    let mut parts = trimmed.split('-');
    let version = parts.next()?;
    let trace_id = parts.next()?;
    let span_id = parts.next()?;
    let flags = parts.next()?;
    if parts.next().is_some()
        || version != "00"
        || trace_id.len() != 32
        || span_id.len() != 16
        || flags.len() != 2
    {
        return None;
    }
    let context = SpanContext::new(
        TraceId::from_hex(trace_id).ok()?,
        SpanId::from_hex(span_id).ok()?,
        TraceFlags::new(u8::from_str_radix(flags, 16).ok()?),
        true,
        TraceState::default(),
    );
    context.is_valid().then_some(context)
}

fn format_traceparent(context: &SpanContext) -> String {
    format!(
        "00-{}-{}-{:02x}",
        context.trace_id(),
        context.span_id(),
        context.trace_flags().to_u8()
    )
}

fn env_flag_enabled(name: &str) -> bool {
    env::var(name).ok().is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Per-thread OTLP span recorder shared across `Thread::submit`, `Host::publish`,
/// and Code Mode tool calls.
pub(crate) struct ThreadTracer {
    tracer: SdkTracer,
    thread_key: String,
    session_id: String,
    default_model: String,
    default_backend: String,
    thinking: String,
    capture_transcripts: bool,
    state: Mutex<TracerState>,
}

#[derive(Default)]
struct TracerState {
    pending: VecDeque<(String, PendingTurn)>,
    active: HashMap<String, ActiveTurn>,
}

impl TracerState {
    fn take_pending(&mut self, request_id: &str) -> Option<PendingTurn> {
        let index = self.pending.iter().position(|(id, _)| id == request_id)?;
        self.pending.remove(index).map(|(_, pending)| pending)
    }

    fn get_pending(&self, request_id: &str) -> Option<&PendingTurn> {
        self.pending
            .iter()
            .find(|(id, _)| id == request_id)
            .map(|(_, pending)| pending)
    }
}

struct PendingTurn {
    traceparent: Option<String>,
    input: Option<String>,
}

struct ActiveTurn {
    span: SdkSpan,
    context: Context,
    traceparent: String,
    tools: HashMap<String, ActiveTool>,
    finished_tools: HashSet<String>,
}

struct ActiveTool {
    span: SdkSpan,
    traceparent: String,
}

impl Drop for TracerState {
    fn drop(&mut self) {
        for (_, mut turn) in self.active.drain() {
            for (_, mut tool) in turn.tools.drain() {
                finish_tool_span(&mut tool.span, "cancelled", None);
            }
            turn.span.end();
        }
    }
}

impl ThreadTracer {
    pub(crate) fn new(
        tracer: SdkTracer,
        thread_key: impl Into<String>,
        session_id: impl Into<String>,
        default_model: impl Into<String>,
        default_backend: impl Into<String>,
        thinking: impl Into<String>,
    ) -> Self {
        Self::with_transcript_capture(
            tracer,
            thread_key,
            session_id,
            default_model,
            default_backend,
            thinking,
            env_flag_enabled(TRANSCRIPT_CAPTURE_ENV),
        )
    }

    pub(crate) fn with_transcript_capture(
        tracer: SdkTracer,
        thread_key: impl Into<String>,
        session_id: impl Into<String>,
        default_model: impl Into<String>,
        default_backend: impl Into<String>,
        thinking: impl Into<String>,
        capture_transcripts: bool,
    ) -> Self {
        Self {
            tracer,
            thread_key: thread_key.into(),
            session_id: session_id.into(),
            default_model: default_model.into(),
            default_backend: default_backend.into(),
            thinking: thinking.into(),
            capture_transcripts,
            state: Mutex::new(TracerState::default()),
        }
    }

    /// Records submission-time metadata before the turn is enqueued. Returns
    /// `true` if a new pending entry was inserted (`false` when `request_id` is
    /// already pending or active, e.g. on an idempotent retry).
    pub(crate) fn register_submission(
        &self,
        request_id: &str,
        traceparent: Option<&str>,
        input: &str,
    ) -> bool {
        let traceparent = traceparent
            .filter(|value| parse_traceparent(value).is_some())
            .map(|value| value.trim().to_owned());
        let input = self
            .capture_transcripts
            .then(|| clean_optional(Some(input)).map(|text| bounded_span_value(&text)))
            .flatten();
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.active.contains_key(request_id) || state.get_pending(request_id).is_some() {
            return false;
        }
        while state.pending.len() >= MAX_PENDING_TURNS {
            state.pending.pop_front();
        }
        state
            .pending
            .push_back((request_id.to_owned(), PendingTurn { traceparent, input }));
        true
    }

    /// Removes a pending entry when a pre-registered submission is not accepted.
    pub(crate) fn cancel_submission(&self, request_id: &str) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.take_pending(request_id);
    }

    /// Returns the W3C `traceparent` for an outbound call (e.g. Code Mode
    /// executor), preferring the active tool span, then the active turn span,
    /// then any incoming `traceparent` registered at submission time.
    pub(crate) fn traceparent(&self, request_id: &str, call_id: Option<&str>) -> Option<String> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(turn) = state.active.get(request_id) {
            if let Some(id) = call_id
                && let Some(tool) = turn.tools.get(id)
            {
                return Some(tool.traceparent.clone());
            }
            return Some(turn.traceparent.clone());
        }
        state
            .get_pending(request_id)
            .and_then(|pending| pending.traceparent.clone())
    }

    /// Observes one expanded nanocode log event and emits corresponding spans.
    pub(crate) fn observe_event(&self, request_id: Option<&str>, created_at_ms: u64, body: &Value) {
        let Some(request_id) = request_id.or_else(|| body["request_id"].as_str()) else {
            return;
        };
        let at = wall_time(created_at_ms);
        match body["type"].as_str() {
            Some("running") => {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                self.ensure_turn_started(&mut state, request_id, at);
            }
            Some("result") => {
                let status = body["status"].as_str().unwrap_or_default();
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if status == "cancelled" && body["steered"] == true {
                    // Steered input folded into the running turn; drop any
                    // pending metadata without ending an active turn span.
                    state.take_pending(request_id);
                    return;
                }
                self.finish_turn(&mut state, request_id, status, body, at);
            }
            _ if body["source"] == "agent" => {
                let event = &body["event"];
                let Some(kind) = event["type"].as_str() else {
                    return;
                };
                let payload = &event["payload"];
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match kind {
                    "model.call.completed" => {
                        self.record_model_call_completed(&mut state, request_id, payload, at);
                    }
                    "model.call.failed" => {
                        self.record_model_call_failed(&mut state, request_id, payload, at);
                    }
                    "tool.call" => {
                        self.start_tool(&mut state, request_id, payload, at);
                    }
                    "tool.result" => {
                        self.finish_tool(&mut state, request_id, payload, at);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn common_attributes(&self, request_id: &str) -> Vec<KeyValue> {
        vec![
            KeyValue::new("centaur.thread_key", self.thread_key.clone()),
            KeyValue::new("centaur.execution_id", request_id.to_owned()),
            KeyValue::new("centaur.session_id", self.session_id.clone()),
            KeyValue::new(
                "lmnr.association.properties.session_id",
                self.thread_key.clone(),
            ),
            KeyValue::new(
                format!("{LAMINAR_METADATA_PREFIX}execution_id"),
                request_id.to_owned(),
            ),
            KeyValue::new(
                format!("{LAMINAR_METADATA_PREFIX}thread_key"),
                self.thread_key.clone(),
            ),
        ]
    }

    fn ensure_turn_started<'a>(
        &self,
        state: &'a mut TracerState,
        request_id: &str,
        at: SystemTime,
    ) -> &'a mut ActiveTurn {
        if !state.active.contains_key(request_id) {
            let pending = state.take_pending(request_id);
            let parent_context = pending
                .as_ref()
                .and_then(|p| p.traceparent.as_deref())
                .and_then(parse_traceparent)
                .map(|sc| Context::new().with_remote_span_context(sc))
                .unwrap_or_default();
            let mut attributes = self.common_attributes(request_id);
            attributes.extend([
                KeyValue::new("lmnr.span.type", "DEFAULT"),
                KeyValue::new("centaur.harness", "nanocode"),
                KeyValue::new("centaur.turn_id", request_id.to_owned()),
                KeyValue::new("centaur.model", self.default_model.clone()),
                KeyValue::new("centaur.thinking", self.thinking.clone()),
            ]);
            if let Some(input) = pending.and_then(|p| p.input) {
                attributes.push(KeyValue::new("input.value", input.clone()));
                attributes.push(KeyValue::new(
                    "lmnr.span.input",
                    legacy_chat_message_json("user", &input),
                ));
            }
            let span = SpanBuilder::from_name("centaur.brain.turn")
                .with_kind(SpanKind::Internal)
                .with_start_time(at)
                .with_attributes(attributes)
                .start_with_context(&self.tracer, &parent_context);
            let span_context = span.span_context().clone();
            let traceparent = format_traceparent(&span_context);
            let context = Context::new().with_remote_span_context(span_context);
            state.active.insert(
                request_id.to_owned(),
                ActiveTurn {
                    span,
                    context,
                    traceparent,
                    tools: HashMap::new(),
                    finished_tools: HashSet::new(),
                },
            );
        }
        state
            .active
            .get_mut(request_id)
            .expect("turn just inserted")
    }

    fn finish_turn(
        &self,
        state: &mut TracerState,
        request_id: &str,
        status: &str,
        body: &Value,
        at: SystemTime,
    ) {
        let Some(mut turn) = state.active.remove(request_id) else {
            state.take_pending(request_id);
            return;
        };
        let normalized_status = match status {
            "completed" => "completed",
            "cancelled" => "cancelled",
            _ => "failed",
        };
        let dangling_status = if normalized_status == "cancelled" {
            "cancelled"
        } else {
            "failed"
        };
        for (_, mut tool) in turn.tools.drain() {
            finish_tool_span(&mut tool.span, dangling_status, Some(at));
        }
        turn.span.set_attribute(KeyValue::new(
            "centaur.turn_status",
            normalized_status.to_owned(),
        ));
        if self.capture_transcripts
            && let Some(answer) = body
                .pointer("/ok/message")
                .and_then(Value::as_str)
                .and_then(|text| clean_optional(Some(text)))
        {
            let bounded = bounded_span_value(&answer);
            turn.span
                .set_attribute(KeyValue::new("output.value", bounded.clone()));
            turn.span.set_attribute(KeyValue::new(
                "lmnr.span.output",
                legacy_chat_message_json("assistant", &bounded),
            ));
        } else {
            turn.span.set_attribute(KeyValue::new(
                "lmnr.span.output",
                json!({ "status": normalized_status }).to_string(),
            ));
        }
        match normalized_status {
            "completed" => turn.span.set_status(Status::Ok),
            "cancelled" => turn.span.set_status(Status::error("turn cancelled")),
            _ => {
                let error = body["error"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("turn failed");
                turn.span.set_status(Status::error(error.to_owned()));
            }
        }
        turn.span.end_with_timestamp(at);
    }

    fn record_model_call_completed(
        &self,
        state: &mut TracerState,
        request_id: &str,
        payload: &Value,
        end: SystemTime,
    ) {
        let turn = self.ensure_turn_started(state, request_id, end);
        let parent = turn.context.clone();
        let start = payload["duration_ns"]
            .as_u64()
            .and_then(|ns| end.checked_sub(Duration::from_nanos(ns)))
            .unwrap_or(end);
        let model = payload["model"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&self.default_model);
        let system = gen_ai_system(&self.default_backend, model);
        let mut attributes = self.common_attributes(request_id);
        attributes.extend([
            KeyValue::new("lmnr.span.type", "LLM"),
            KeyValue::new("gen_ai.operation.name", "chat"),
            KeyValue::new("gen_ai.system", system),
            KeyValue::new("gen_ai.request.model", model.to_owned()),
            KeyValue::new("gen_ai.response.model", model.to_owned()),
            KeyValue::new("centaur.harness", "nanocode"),
            KeyValue::new("centaur.turn_id", request_id.to_owned()),
        ]);
        if let Some(call_index) = payload["call_index"]
            .as_u64()
            .or_else(|| payload["model_call_index"].as_u64())
        {
            attributes.push(KeyValue::new("centaur.model.call_index", call_index as i64));
        }
        if let Some(attempt) = payload["attempt"].as_u64() {
            attributes.push(KeyValue::new("centaur.model.attempt", attempt as i64));
        }
        if let Some(ttft_ns) = payload["time_to_first_event_ns"].as_u64() {
            attributes.push(KeyValue::new(
                "centaur.model.ttft_ms",
                (ttft_ns / 1_000_000) as i64,
            ));
        }
        if let Some(ttfo_ns) = payload["time_to_first_output_ns"].as_u64() {
            attributes.push(KeyValue::new(
                "centaur.model.ttfo_ms",
                (ttfo_ns / 1_000_000) as i64,
            ));
        }
        if let Some(tool_calls) = payload["tool_calls"].as_u64() {
            attributes.push(KeyValue::new("centaur.model.tool_calls", tool_calls as i64));
        }
        if let Some(status) = payload["status"].as_str() {
            attributes.push(KeyValue::new("centaur.model.status", status.to_owned()));
        }
        add_usage_attributes(&mut attributes, &payload["usage"]);

        let mut span = SpanBuilder::from_name("nanocode.model.call")
            .with_kind(SpanKind::Internal)
            .with_start_time(start)
            .with_attributes(attributes)
            .start_with_context(&self.tracer, &parent);
        span.set_status(Status::Ok);
        span.end_with_timestamp(end);
    }

    fn record_model_call_failed(
        &self,
        state: &mut TracerState,
        request_id: &str,
        payload: &Value,
        end: SystemTime,
    ) {
        let turn = self.ensure_turn_started(state, request_id, end);
        let parent = turn.context.clone();
        let start = payload["duration_ns"]
            .as_u64()
            .and_then(|ns| end.checked_sub(Duration::from_nanos(ns)))
            .unwrap_or(end);
        let model = payload["model"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&self.default_model);
        let system = gen_ai_system(&self.default_backend, model);
        let mut attributes = self.common_attributes(request_id);
        attributes.extend([
            KeyValue::new("lmnr.span.type", "LLM"),
            KeyValue::new("gen_ai.operation.name", "chat"),
            KeyValue::new("gen_ai.system", system),
            KeyValue::new("gen_ai.request.model", model.to_owned()),
            KeyValue::new("gen_ai.response.model", model.to_owned()),
            KeyValue::new("centaur.harness", "nanocode"),
            KeyValue::new("centaur.turn_id", request_id.to_owned()),
            KeyValue::new("centaur.model.status", "failed"),
        ]);
        if let Some(call_index) = payload["call_index"]
            .as_u64()
            .or_else(|| payload["model_call_index"].as_u64())
        {
            attributes.push(KeyValue::new("centaur.model.call_index", call_index as i64));
        }
        let error = payload["error"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("model call failed");
        let mut span = SpanBuilder::from_name("nanocode.model.call")
            .with_kind(SpanKind::Internal)
            .with_start_time(start)
            .with_attributes(attributes)
            .start_with_context(&self.tracer, &parent);
        span.set_status(Status::error(error.to_owned()));
        span.end_with_timestamp(end);
    }

    fn start_tool(
        &self,
        state: &mut TracerState,
        request_id: &str,
        payload: &Value,
        at: SystemTime,
    ) {
        let Some(call_id) = payload["call_id"].as_str() else {
            return;
        };
        let tool_name = payload["tool"].as_str().unwrap_or("tool");
        let common = self.common_attributes(request_id);
        let turn = self.ensure_turn_started(state, request_id, at);
        if turn.finished_tools.contains(call_id)
            || turn.tools.contains_key(call_id)
            || turn.tools.len() >= MAX_ACTIVE_TOOLS
        {
            return;
        }
        let span = self.build_tool_span(&turn.context, common, tool_name, call_id, at);
        let traceparent = format_traceparent(span.span_context());
        turn.tools
            .insert(call_id.to_owned(), ActiveTool { span, traceparent });
    }

    fn finish_tool(
        &self,
        state: &mut TracerState,
        request_id: &str,
        payload: &Value,
        at: SystemTime,
    ) {
        let Some(call_id) = payload["call_id"].as_str() else {
            return;
        };
        let status = if payload["status"] == "completed" {
            "completed"
        } else {
            "failed"
        };
        let common = self.common_attributes(request_id);
        let turn = self.ensure_turn_started(state, request_id, at);
        if turn.finished_tools.contains(call_id) {
            return;
        }
        if turn.finished_tools.len() < MAX_FINISHED_TOOLS {
            turn.finished_tools.insert(call_id.to_owned());
        }
        if let Some(mut tool) = turn.tools.remove(call_id) {
            finish_tool_span(&mut tool.span, status, Some(at));
            return;
        }
        let tool_name = payload["tool"].as_str().unwrap_or("tool");
        let start = payload["duration_ns"]
            .as_u64()
            .and_then(|ns| at.checked_sub(Duration::from_nanos(ns)))
            .unwrap_or(at);
        let mut span = self.build_tool_span(&turn.context, common, tool_name, call_id, start);
        finish_tool_span(&mut span, status, Some(at));
    }

    fn build_tool_span(
        &self,
        parent: &Context,
        mut attributes: Vec<KeyValue>,
        tool_name: &str,
        call_id: &str,
        start: SystemTime,
    ) -> SdkSpan {
        let kind = tool_kind(tool_name);
        attributes.extend([
            KeyValue::new("lmnr.span.type", "TOOL"),
            KeyValue::new("tool.kind", kind),
            KeyValue::new("tool.name", tool_name.to_owned()),
            KeyValue::new("tool.call_id", call_id.to_owned()),
            KeyValue::new(
                "lmnr.span.input",
                json!({ "kind": kind, "tool": tool_name, "call_id": call_id }).to_string(),
            ),
        ]);
        SpanBuilder::from_name(format!("nanocode.tool.{tool_name}"))
            .with_kind(SpanKind::Internal)
            .with_start_time(start)
            .with_attributes(attributes)
            .start_with_context(&self.tracer, parent)
    }
}

fn finish_tool_span(span: &mut SdkSpan, status: &str, at: Option<SystemTime>) {
    span.set_attribute(KeyValue::new("tool.status", status.to_owned()));
    span.set_attribute(KeyValue::new(
        "lmnr.span.output",
        json!({ "status": status }).to_string(),
    ));
    span.set_status(if status == "completed" {
        Status::Ok
    } else {
        Status::error(format!("tool {status}"))
    });
    match at {
        Some(ts) => span.end_with_timestamp(ts),
        None => span.end(),
    }
}

fn tool_kind(tool_name: &str) -> &'static str {
    if tool_name.starts_with("centaur_") {
        "codemode"
    } else if tool_name.starts_with("hand_") {
        "hand"
    } else {
        "nanocode"
    }
}

fn gen_ai_system(backend: &str, model: &str) -> &'static str {
    let backend = backend.trim().to_ascii_lowercase();
    let model = model.trim().to_ascii_lowercase();
    if backend == "claude" || model.contains("claude") {
        "anthropic"
    } else if backend == "antigravity" || model.contains("gemini") || model.contains("neon") {
        "gemini"
    } else if backend == "codex"
        || backend == "openai"
        || model.starts_with("gpt")
        || model.starts_with("o1")
        || model.starts_with("o3")
        || model.starts_with("o4")
        || model == "luna"
    {
        "openai"
    } else {
        "unknown"
    }
}

fn add_usage_attributes(attributes: &mut Vec<KeyValue>, usage: &Value) {
    let input = usage["input_tokens"].as_i64();
    let output = usage["output_tokens"].as_i64();
    let cached = usage
        .pointer("/input_tokens_details/cached_tokens")
        .and_then(Value::as_i64);
    let cache_write = usage
        .pointer("/input_tokens_details/cache_write_tokens")
        .and_then(Value::as_i64);
    let reasoning = usage
        .pointer("/output_tokens_details/reasoning_tokens")
        .and_then(Value::as_i64);

    push_i64(attributes, "gen_ai.usage.input_tokens", input);
    push_i64(attributes, "gen_ai.usage.output_tokens", output);
    push_i64(attributes, "gen_ai.usage.cache_read_input_tokens", cached);
    push_i64(
        attributes,
        "gen_ai.usage.cache_creation_input_tokens",
        cache_write,
    );
    push_i64(attributes, "gen_ai.usage.reasoning_tokens", reasoning);

    let total = usage["total_tokens"].as_i64().or_else(|| {
        if input.is_none() && output.is_none() {
            return None;
        }
        [input, output]
            .into_iter()
            .flatten()
            .try_fold(0_i64, i64::checked_add)
    });
    push_i64(attributes, "gen_ai.usage.total_tokens", total);
}

fn push_i64(attributes: &mut Vec<KeyValue>, key: &'static str, value: Option<i64>) {
    if let Some(value) = value {
        attributes.push(KeyValue::new(key, value));
    }
}

fn wall_time(created_at_ms: u64) -> SystemTime {
    if created_at_ms > 0 {
        UNIX_EPOCH + Duration::from_millis(created_at_ms)
    } else {
        SystemTime::now()
    }
}

fn clean_optional(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn bounded_span_value(value: &str) -> String {
    if value.len() <= MAX_SPAN_IO_BYTES {
        return value.to_owned();
    }
    let keep = MAX_SPAN_IO_BYTES.saturating_sub(TRUNCATION_SUFFIX.len());
    let mut end = keep.min(value.len());
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{TRUNCATION_SUFFIX}", &value[..end])
}

fn legacy_chat_message_json(role: &str, content: &str) -> String {
    serde_json::to_string(&json!([{ "role": role, "content": content }]))
        .unwrap_or_else(|_| "[]".to_owned())
}

#[cfg(test)]
mod tests {
    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SpanData};

    use super::*;

    fn test_tracer(
        capture_transcripts: bool,
    ) -> (InMemorySpanExporter, SdkTracerProvider, ThreadTracer) {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let tracer = provider.tracer("centaur-brain-test");
        let thread = ThreadTracer::with_transcript_capture(
            tracer,
            "slack:T1:C1:1.2",
            "sess_1",
            "gpt-5.4",
            "codex",
            "low",
            capture_transcripts,
        );
        (exporter, provider, thread)
    }

    fn attr(span: &SpanData, key: &str) -> Option<String> {
        span.attributes
            .iter()
            .find(|kv| kv.key.as_str() == key)
            .map(|kv| kv.value.as_str().into_owned())
    }

    #[test]
    fn emits_turn_llm_and_tool_spans_with_laminar_attributes() {
        let (exporter, _provider, tracer) = test_tracer(false);
        let parent_tp = "00-0123456789abcdef0123456789abcdef-1111111111111111-01";
        tracer.register_submission("req_1", Some(parent_tp), "check status");

        // Before running, traceparent falls back to the submitted parent.
        assert_eq!(
            tracer.traceparent("req_1", None).as_deref(),
            Some(parent_tp)
        );

        tracer.observe_event(
            Some("req_1"),
            1_700_000_000_000,
            &json!({"type": "running"}),
        );
        let turn_tp = tracer
            .traceparent("req_1", None)
            .expect("active turn traceparent");
        assert!(turn_tp.starts_with("00-0123456789abcdef0123456789abcdef-"));
        assert_ne!(turn_tp, parent_tp);

        tracer.observe_event(
            Some("req_1"),
            1_700_000_002_000,
            &json!({
                "source": "agent",
                "event": {
                    "type": "model.call.completed",
                    "payload": {
                        "call_index": 0,
                        "model": "gpt-5.4",
                        "status": "completed",
                        "attempt": 1,
                        "duration_ns": 1_500_000_000_u64,
                        "time_to_first_event_ns": 400_000_000_u64,
                        "tool_calls": 1,
                        "usage": {
                            "input_tokens": 1200,
                            "input_tokens_details": {
                                "cached_tokens": 800,
                                "cache_write_tokens": 100
                            },
                            "output_tokens": 250,
                            "output_tokens_details": {
                                "reasoning_tokens": 50
                            }
                        }
                    }
                }
            }),
        );

        tracer.observe_event(
            Some("req_1"),
            1_700_000_002_100,
            &json!({
                "source": "agent",
                "event": {
                    "type": "tool.call",
                    "payload": {
                        "call_id": "call_1",
                        "tool": "centaur_execute",
                        "arguments": {"code": "return 1"}
                    }
                }
            }),
        );
        let tool_tp = tracer
            .traceparent("req_1", Some("call_1"))
            .expect("active tool traceparent");
        assert!(tool_tp.starts_with("00-0123456789abcdef0123456789abcdef-"));
        assert_ne!(tool_tp, turn_tp);

        tracer.observe_event(
            Some("req_1"),
            1_700_000_003_100,
            &json!({
                "source": "agent",
                "event": {
                    "type": "tool.result",
                    "payload": {
                        "call_id": "call_1",
                        "tool": "centaur_execute",
                        "status": "completed",
                        "duration_ns": 1_000_000_000_u64
                    }
                }
            }),
        );

        // Steered cancellation must not end the turn span.
        tracer.observe_event(
            Some("req_1"),
            1_700_000_003_500,
            &json!({"type": "result", "status": "cancelled", "steered": true}),
        );
        assert!(tracer.traceparent("req_1", None).is_some());

        tracer.observe_event(
            Some("req_1"),
            1_700_000_005_000,
            &json!({"type": "result", "status": "completed", "ok": {"message": "all good"}}),
        );
        assert!(tracer.traceparent("req_1", None).is_none());

        let spans = exporter.get_finished_spans().expect("finished spans");
        assert_eq!(spans.len(), 3);

        let turn = spans
            .iter()
            .find(|s| s.name == "centaur.brain.turn")
            .expect("turn span");
        let llm = spans
            .iter()
            .find(|s| s.name == "nanocode.model.call")
            .expect("llm span");
        let tool = spans
            .iter()
            .find(|s| s.name == "nanocode.tool.centaur_execute")
            .expect("tool span");

        // All share the incoming trace id; llm and tool are children of turn.
        assert_eq!(
            turn.span_context.trace_id().to_string(),
            "0123456789abcdef0123456789abcdef"
        );
        assert_eq!(turn.parent_span_id.to_string(), "1111111111111111");
        assert_eq!(llm.parent_span_id, turn.span_context.span_id());
        assert_eq!(tool.parent_span_id, turn.span_context.span_id());

        assert_eq!(attr(turn, "lmnr.span.type").as_deref(), Some("DEFAULT"));
        assert_eq!(
            attr(turn, "lmnr.association.properties.session_id").as_deref(),
            Some("slack:T1:C1:1.2")
        );
        assert_eq!(
            attr(turn, "lmnr.association.properties.metadata.execution_id").as_deref(),
            Some("req_1")
        );
        assert_eq!(
            attr(turn, "centaur.turn_status").as_deref(),
            Some("completed")
        );
        // Transcript capture is off: no prompt/answer text exported.
        assert!(attr(turn, "lmnr.span.input").is_none());
        assert_eq!(
            attr(turn, "lmnr.span.output").as_deref(),
            Some(r#"{"status":"completed"}"#)
        );

        assert_eq!(attr(llm, "lmnr.span.type").as_deref(), Some("LLM"));
        assert_eq!(attr(llm, "gen_ai.system").as_deref(), Some("openai"));
        assert_eq!(
            attr(llm, "gen_ai.request.model").as_deref(),
            Some("gpt-5.4")
        );
        assert_eq!(
            attr(llm, "gen_ai.usage.input_tokens").as_deref(),
            Some("1200")
        );
        assert_eq!(
            attr(llm, "gen_ai.usage.output_tokens").as_deref(),
            Some("250")
        );
        assert_eq!(
            attr(llm, "gen_ai.usage.cache_read_input_tokens").as_deref(),
            Some("800")
        );
        assert_eq!(
            attr(llm, "gen_ai.usage.cache_creation_input_tokens").as_deref(),
            Some("100")
        );
        assert_eq!(
            attr(llm, "gen_ai.usage.reasoning_tokens").as_deref(),
            Some("50")
        );
        assert_eq!(
            attr(llm, "gen_ai.usage.total_tokens").as_deref(),
            Some("1450")
        );

        assert_eq!(attr(tool, "lmnr.span.type").as_deref(), Some("TOOL"));
        assert_eq!(attr(tool, "tool.kind").as_deref(), Some("codemode"));
        assert_eq!(attr(tool, "tool.name").as_deref(), Some("centaur_execute"));
        assert_eq!(attr(tool, "tool.status").as_deref(), Some("completed"));
    }

    #[test]
    fn captures_transcripts_only_when_enabled_and_marks_failures() {
        let (exporter, _provider, tracer) = test_tracer(true);
        tracer.register_submission("req_2", None, "hello brain");
        tracer.observe_event(
            Some("req_2"),
            1_700_000_000_000,
            &json!({"type": "running"}),
        );
        tracer.observe_event(
            Some("req_2"),
            1_700_000_001_000,
            &json!({
                "source": "agent",
                "event": {
                    "type": "tool.call",
                    "payload": {"call_id": "c_dangling", "tool": "hand_exec"}
                }
            }),
        );
        tracer.observe_event(
            Some("req_2"),
            1_700_000_002_000,
            &json!({
                "source": "agent",
                "event": {
                    "type": "model.call.failed",
                    "payload": {
                        "call_index": 0,
                        "model": "claude-sonnet-4-6",
                        "duration_ns": 500_000_000_u64,
                        "error": "rate limited"
                    }
                }
            }),
        );
        tracer.observe_event(
            Some("req_2"),
            1_700_000_003_000,
            &json!({"type": "result", "status": "failed", "error": "rate limited"}),
        );

        let spans = exporter.get_finished_spans().expect("finished spans");
        assert_eq!(spans.len(), 3);

        let turn = spans
            .iter()
            .find(|s| s.name == "centaur.brain.turn")
            .expect("turn span");
        assert!(matches!(turn.status, Status::Error { .. }));
        assert_eq!(attr(turn, "input.value").as_deref(), Some("hello brain"));
        assert!(
            attr(turn, "lmnr.span.input")
                .unwrap()
                .contains("hello brain")
        );

        let llm = spans
            .iter()
            .find(|s| s.name == "nanocode.model.call")
            .expect("llm span");
        assert!(matches!(llm.status, Status::Error { .. }));
        assert_eq!(attr(llm, "gen_ai.system").as_deref(), Some("anthropic"));

        let tool = spans
            .iter()
            .find(|s| s.name == "nanocode.tool.hand_exec")
            .expect("dangling tool span closed on turn failure");
        assert_eq!(attr(tool, "tool.kind").as_deref(), Some("hand"));
        assert_eq!(attr(tool, "tool.status").as_deref(), Some("failed"));
        assert!(matches!(tool.status, Status::Error { .. }));
    }

    #[test]
    fn needs_event_skips_high_frequency_deltas() {
        assert!(!needs_event(
            r#"{"source":"agent","event":{"type":"assistant.delta","payload":{"text":"hi"}}}"#
        ));
        assert!(!needs_event(
            r#"{"source":"agent","event":{"type":"reasoning.summary.delta","payload":{"text":"..."}}}"#
        ));
        assert!(needs_event(r#"{"type":"running"}"#));
        assert!(needs_event(r#"{"type":"result","status":"completed"}"#));
        assert!(needs_event(
            r#"{"source":"agent","event":{"type":"model.call.completed","payload":{}}}"#
        ));
        assert!(needs_event(
            r#"{"source":"agent","event":{"type":"tool.call","payload":{}}}"#
        ));
        assert!(needs_event(
            r#"{"source":"agent","event":{"type":"tool.result","payload":{}}}"#
        ));
    }

    #[test]
    fn steered_results_and_capacity_bounds_prevent_pending_leaks() {
        let (_exporter, _provider, tracer) = test_tracer(true);
        let tp = "00-0123456789abcdef0123456789abcdef-1111111111111111-01";
        assert!(tracer.register_submission("steer_1", Some(tp), "follow up"));
        // Duplicate registration for the same request id is ignored.
        assert!(!tracer.register_submission("steer_1", None, "different"));
        assert_eq!(tracer.traceparent("steer_1", None).as_deref(), Some(tp));

        // Steered cancellation drops pending metadata.
        tracer.observe_event(
            Some("steer_1"),
            1_700_000_000_000,
            &json!({"type": "result", "status": "cancelled", "steered": true}),
        );
        assert!(tracer.traceparent("steer_1", None).is_none());

        // Cancel removes rejected submissions.
        assert!(tracer.register_submission("rejected_1", Some(tp), "nope"));
        tracer.cancel_submission("rejected_1");
        assert!(tracer.traceparent("rejected_1", None).is_none());

        // Pending map is bounded at MAX_PENDING_TURNS (FIFO eviction).
        for idx in 0..=(MAX_PENDING_TURNS + 5) {
            tracer.register_submission(&format!("q_{idx}"), Some(tp), "queued");
        }
        assert!(tracer.traceparent("q_0", None).is_none());
        assert_eq!(
            tracer
                .traceparent(&format!("q_{}", MAX_PENDING_TURNS + 5), None)
                .as_deref(),
            Some(tp)
        );
    }
}
