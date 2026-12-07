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
    collections::HashMap,
    env,
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use centaur_telemetry::{format_traceparent, parse_traceparent};
use opentelemetry::{
    Context, KeyValue,
    trace::{Span as _, SpanBuilder, SpanKind, Status, TraceContextExt as _},
};
use opentelemetry_sdk::trace::{SdkTracer, Span as SdkSpan};
use serde_json::{Value, json};

use crate::worker::ModelTelemetry;

const LAMINAR_METADATA_PREFIX: &str = "lmnr.association.properties.metadata.";
const TRANSCRIPT_CAPTURE_ENV: &str = "CENTAUR_TELEMETRY_CAPTURE_TRANSCRIPTS";
const MAX_SPAN_IO_BYTES: usize = 60 * 1024;
const TRUNCATION_SUFFIX: &str = "…[truncated]";

/// Reads `CENTAUR_TELEMETRY_CAPTURE_TRANSCRIPTS` once at startup.
pub(crate) fn capture_transcripts_from_env() -> bool {
    env::var(TRANSCRIPT_CAPTURE_ENV).ok().is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Maps a nanocode model backend name to its `gen_ai.system` identifier.
pub(crate) fn gen_ai_system(backend: &str) -> &'static str {
    match backend.trim().to_ascii_lowercase().as_str() {
        "claude" => "anthropic",
        "antigravity" => "gemini",
        "codex" | "openai" => "openai",
        _ => "unknown",
    }
}

/// Bounds a transcript value to `MAX_SPAN_IO_BYTES` on a UTF-8 char boundary.
pub(crate) fn bounded_span_value(value: &str) -> String {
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

/// Fast substring pre-filter on raw nanocode log JSON so high-frequency token
/// delta events are not parsed when only OTLP tracing needs them.
pub(crate) fn needs_event(raw: &str) -> bool {
    raw.contains("\"running\"")
        || raw.contains("\"result\"")
        || raw.contains("\"model.call.")
        || raw.contains("\"tool.call\"")
        || raw.contains("\"tool.result\"")
}

/// Per-thread OTLP span recorder shared between `Host::publish` and Code Mode
/// tool calls.
pub(crate) struct ThreadTracer {
    tracer: SdkTracer,
    thread_key: String,
    session_id: String,
    default_model: String,
    gen_ai_system: &'static str,
    thinking: String,
    capture_transcripts: bool,
    active: Mutex<HashMap<String, ActiveTurn>>,
}

struct ActiveTurn {
    span: SdkSpan,
    tools: HashMap<String, SdkSpan>,
}

impl ThreadTracer {
    pub(crate) fn new(
        tracer: SdkTracer,
        thread_key: impl Into<String>,
        session_id: impl Into<String>,
        default_model: impl Into<String>,
        backend: &str,
        thinking: impl Into<String>,
        capture_transcripts: bool,
    ) -> Self {
        Self {
            tracer,
            thread_key: thread_key.into(),
            session_id: session_id.into(),
            default_model: default_model.into(),
            gen_ai_system: gen_ai_system(backend),
            thinking: thinking.into(),
            capture_transcripts,
            active: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn capture_transcripts(&self) -> bool {
        self.capture_transcripts
    }

    /// Returns the W3C `traceparent` for the running turn, for propagation to
    /// `codemode-executor`.
    pub(crate) fn traceparent(&self, request_id: &str) -> Option<String> {
        let active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let turn = active.get(request_id)?;
        format_traceparent(turn.span.span_context())
    }

    /// Starts the turn span on `running` (no-op if already active, e.g. on
    /// resume).
    pub(crate) fn start_turn(
        &self,
        request_id: &str,
        created_at_ms: u64,
        traceparent: Option<&str>,
        input: Option<&str>,
    ) {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if active.contains_key(request_id) {
            return;
        }
        let parent_context = traceparent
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
        if self.capture_transcripts
            && let Some(input) = clean_optional(input)
        {
            let bounded = bounded_span_value(&input);
            attributes.push(KeyValue::new("input.value", bounded.clone()));
            attributes.push(KeyValue::new(
                "lmnr.span.input",
                legacy_chat_message_json("user", &bounded),
            ));
        }
        let span = SpanBuilder::from_name("centaur.brain.turn")
            .with_kind(SpanKind::Internal)
            .with_start_time(wall_time(created_at_ms))
            .with_attributes(attributes)
            .start_with_context(&self.tracer, &parent_context);
        active.insert(
            request_id.to_owned(),
            ActiveTurn {
                span,
                tools: HashMap::new(),
            },
        );
    }

    /// Observes a non-`running` nanocode log event for an active turn. Events
    /// for turns that are not active are ignored.
    pub(crate) fn observe_event(
        &self,
        request_id: &str,
        created_at_ms: u64,
        body: &Value,
        model_telemetry: Option<&ModelTelemetry<'_>>,
    ) {
        let at = wall_time(created_at_ms);
        if body["type"] == "result" {
            let status = body["status"].as_str().unwrap_or_default();
            if status == "cancelled" && body["steered"] == true {
                return;
            }
            self.finish_turn(request_id, status, body, at);
            return;
        }
        if let Some(telemetry) = model_telemetry {
            self.record_model_call(request_id, telemetry, at);
            return;
        }
        if body["source"] != "agent" {
            return;
        }
        let event = &body["event"];
        let payload = &event["payload"];
        match event["type"].as_str() {
            Some("tool.call") => self.start_tool(request_id, payload, at),
            Some("tool.result") => self.finish_tool(request_id, payload, at),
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

    fn finish_turn(&self, request_id: &str, status: &str, body: &Value, at: SystemTime) {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(mut turn) = active.remove(request_id) else {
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
        for (_, mut span) in turn.tools.drain() {
            finish_tool_span(&mut span, dangling_status, at);
        }
        turn.span.set_attribute(KeyValue::new(
            "centaur.turn_status",
            normalized_status.to_owned(),
        ));
        if self.capture_transcripts
            && let Some(answer) =
                clean_optional(body.pointer("/ok/message").and_then(Value::as_str))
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

    fn record_model_call(&self, request_id: &str, telemetry: &ModelTelemetry<'_>, end: SystemTime) {
        let (call_index, model, duration_ns) = match telemetry {
            ModelTelemetry::CallCompleted {
                call_index,
                model,
                duration_ns,
                ..
            }
            | ModelTelemetry::CallFailed {
                call_index,
                model,
                duration_ns,
                ..
            } => (*call_index, *model, *duration_ns),
            ModelTelemetry::AttemptRetrying { .. } | ModelTelemetry::AttemptFailed { .. } => {
                return;
            }
        };
        let parent = {
            let active = self
                .active
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(turn) = active.get(request_id) else {
                return;
            };
            Context::new().with_remote_span_context(turn.span.span_context().clone())
        };
        let start = duration_ns
            .and_then(|ns| end.checked_sub(Duration::from_nanos(ns)))
            .unwrap_or(end);
        let model = model
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&self.default_model);
        let mut attributes = self.common_attributes(request_id);
        attributes.extend([
            KeyValue::new("lmnr.span.type", "LLM"),
            KeyValue::new("gen_ai.operation.name", "chat"),
            KeyValue::new("gen_ai.system", self.gen_ai_system),
            KeyValue::new("gen_ai.request.model", model.to_owned()),
            KeyValue::new("gen_ai.response.model", model.to_owned()),
            KeyValue::new("centaur.harness", "nanocode"),
            KeyValue::new("centaur.turn_id", request_id.to_owned()),
        ]);
        push_u64(&mut attributes, "centaur.model.call_index", call_index);

        let span_status = match telemetry {
            ModelTelemetry::CallCompleted {
                status,
                attempt,
                ttft_ms,
                ttfo_ms,
                tool_calls,
                input_tokens,
                cached_tokens,
                cache_write_tokens,
                output_tokens,
                reasoning_tokens,
                ..
            } => {
                push_u64(&mut attributes, "centaur.model.attempt", *attempt);
                push_u64(&mut attributes, "centaur.model.ttft_ms", *ttft_ms);
                push_u64(&mut attributes, "centaur.model.ttfo_ms", *ttfo_ms);
                push_u64(&mut attributes, "centaur.model.tool_calls", *tool_calls);
                if let Some(status) = status {
                    attributes.push(KeyValue::new("centaur.model.status", (*status).to_owned()));
                }
                add_usage_attributes(
                    &mut attributes,
                    *input_tokens,
                    *output_tokens,
                    *cached_tokens,
                    *cache_write_tokens,
                    *reasoning_tokens,
                );
                Status::Ok
            }
            ModelTelemetry::CallFailed { error, .. } => {
                attributes.push(KeyValue::new("centaur.model.status", "failed"));
                let message = error
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("model call failed");
                Status::error(message.to_owned())
            }
            ModelTelemetry::AttemptRetrying { .. } | ModelTelemetry::AttemptFailed { .. } => {
                unreachable!()
            }
        };

        let mut span = SpanBuilder::from_name("nanocode.model.call")
            .with_kind(SpanKind::Internal)
            .with_start_time(start)
            .with_attributes(attributes)
            .start_with_context(&self.tracer, &parent);
        span.set_status(span_status);
        span.end_with_timestamp(end);
    }

    fn start_tool(&self, request_id: &str, payload: &Value, at: SystemTime) {
        let Some(call_id) = payload["call_id"].as_str() else {
            return;
        };
        let tool_name = payload["tool"].as_str().unwrap_or("tool");
        let common = self.common_attributes(request_id);
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(turn) = active.get_mut(request_id) else {
            return;
        };
        if turn.tools.contains_key(call_id) {
            return;
        }
        let parent = Context::new().with_remote_span_context(turn.span.span_context().clone());
        let span = self.build_tool_span(&parent, common, tool_name, call_id, at);
        turn.tools.insert(call_id.to_owned(), span);
    }

    fn finish_tool(&self, request_id: &str, payload: &Value, at: SystemTime) {
        let Some(call_id) = payload["call_id"].as_str() else {
            return;
        };
        let status = if payload["status"] == "completed" {
            "completed"
        } else {
            "failed"
        };
        let common = self.common_attributes(request_id);
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(turn) = active.get_mut(request_id) else {
            return;
        };
        if let Some(mut span) = turn.tools.remove(call_id) {
            finish_tool_span(&mut span, status, at);
            return;
        }
        let tool_name = payload["tool"].as_str().unwrap_or("tool");
        let start = payload["duration_ns"]
            .as_u64()
            .and_then(|ns| at.checked_sub(Duration::from_nanos(ns)))
            .unwrap_or(at);
        let parent = Context::new().with_remote_span_context(turn.span.span_context().clone());
        let mut span = self.build_tool_span(&parent, common, tool_name, call_id, start);
        finish_tool_span(&mut span, status, at);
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

fn finish_tool_span(span: &mut SdkSpan, status: &str, at: SystemTime) {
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
    span.end_with_timestamp(at);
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

fn add_usage_attributes(
    attributes: &mut Vec<KeyValue>,
    input: Option<u64>,
    output: Option<u64>,
    cached: Option<u64>,
    cache_write: Option<u64>,
    reasoning: Option<u64>,
) {
    push_u64(attributes, "gen_ai.usage.input_tokens", input);
    push_u64(attributes, "gen_ai.usage.output_tokens", output);
    push_u64(attributes, "gen_ai.usage.cache_read_input_tokens", cached);
    push_u64(
        attributes,
        "gen_ai.usage.cache_creation_input_tokens",
        cache_write,
    );
    push_u64(attributes, "gen_ai.usage.reasoning_tokens", reasoning);

    let counts = [input, output, cache_write, cached, reasoning];
    if counts.iter().any(Option::is_some)
        && let Some(total) = counts
            .into_iter()
            .flatten()
            .try_fold(0_u64, u64::checked_add)
    {
        push_u64(attributes, "gen_ai.usage.total_tokens", Some(total));
    }
}

fn push_u64(attributes: &mut Vec<KeyValue>, key: &'static str, value: Option<u64>) {
    if let Some(value) = value
        && let Ok(value) = i64::try_from(value)
    {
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

fn legacy_chat_message_json(role: &str, content: &str) -> String {
    serde_json::to_string(&json!([{ "role": role, "content": content }]))
        .unwrap_or_else(|_| "[]".to_owned())
}

#[cfg(test)]
mod tests {
    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SpanData};

    use super::*;
    use crate::worker::parse_model_telemetry;

    fn test_tracer(
        backend: &str,
        capture_transcripts: bool,
    ) -> (InMemorySpanExporter, SdkTracerProvider, ThreadTracer) {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let tracer = provider.tracer("centaur-brain-test");
        let thread = ThreadTracer::new(
            tracer,
            "slack:T1:C1:1.2",
            "sess_1",
            "gpt-5.4",
            backend,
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
        let (exporter, _provider, tracer) = test_tracer("codex", false);
        let parent_tp = "00-0123456789abcdef0123456789abcdef-1111111111111111-01";
        tracer.start_turn(
            "req_1",
            1_700_000_000_000,
            Some(parent_tp),
            Some("check status"),
        );
        let turn_tp = tracer
            .traceparent("req_1")
            .expect("active turn traceparent");
        assert!(turn_tp.starts_with("00-0123456789abcdef0123456789abcdef-"));
        assert!(turn_tp.ends_with("-01"));
        assert_ne!(turn_tp, parent_tp);

        let model_body = json!({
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
        });
        let parsed = parse_model_telemetry(&model_body);
        tracer.observe_event("req_1", 1_700_000_002_000, &model_body, parsed.as_ref());

        tracer.observe_event(
            "req_1",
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
            None,
        );
        tracer.observe_event(
            "req_1",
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
            None,
        );

        // Steered cancellation must not end the turn span.
        tracer.observe_event(
            "req_1",
            1_700_000_003_500,
            &json!({"type": "result", "status": "cancelled", "steered": true}),
            None,
        );
        assert!(tracer.traceparent("req_1").is_some());

        tracer.observe_event(
            "req_1",
            1_700_000_005_000,
            &json!({"type": "result", "status": "completed", "ok": {"message": "all good"}}),
            None,
        );
        assert!(tracer.traceparent("req_1").is_none());

        // Late events after result are ignored and never open a stray turn span.
        tracer.observe_event("req_1", 1_700_000_006_000, &model_body, parsed.as_ref());
        assert!(tracer.traceparent("req_1").is_none());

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
            Some("2400")
        );

        assert_eq!(attr(tool, "lmnr.span.type").as_deref(), Some("TOOL"));
        assert_eq!(attr(tool, "tool.kind").as_deref(), Some("codemode"));
        assert_eq!(attr(tool, "tool.name").as_deref(), Some("centaur_execute"));
        assert_eq!(attr(tool, "tool.status").as_deref(), Some("completed"));
    }

    #[test]
    fn captures_transcripts_only_when_enabled_and_marks_failures() {
        let (exporter, _provider, tracer) = test_tracer("claude", true);
        tracer.start_turn("req_2", 1_700_000_000_000, None, Some("hello brain"));
        tracer.observe_event(
            "req_2",
            1_700_000_001_000,
            &json!({
                "source": "agent",
                "event": {
                    "type": "tool.call",
                    "payload": {"call_id": "c_dangling", "tool": "hand_exec"}
                }
            }),
            None,
        );
        let failed_body = json!({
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
        });
        let parsed = parse_model_telemetry(&failed_body);
        tracer.observe_event("req_2", 1_700_000_002_000, &failed_body, parsed.as_ref());
        tracer.observe_event(
            "req_2",
            1_700_000_003_000,
            &json!({"type": "result", "status": "failed", "error": "rate limited"}),
            None,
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
}
