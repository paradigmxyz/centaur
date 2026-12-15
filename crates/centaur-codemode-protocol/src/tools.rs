//! The three Code Mode tools an agent sees, and how their results render.
//!
//! api-rs serves them over MCP and the brain registers them as native
//! nanocode tools; both use these definitions and renderers so the model sees
//! the same contract either way.

use serde_json::{Value, json};

pub const SEARCH: &str = "centaur_catalog_search";
pub const LOAD: &str = "centaur_catalog_load";
pub const EXECUTE: &str = "centaur_execute";

/// Default output token budget for rendered Code Mode tool results, matching
/// nanocode's `DEFAULT_MAX_OUTPUT_TOKENS`.
pub const MAX_OUTPUT_TOKENS: usize = 10_000;
const APPROX_BYTES_PER_TOKEN: usize = 4;

/// Guidance for the model, given as MCP server instructions or as developer
/// instructions in the brain.
pub const INSTRUCTIONS: &str = concat!(
    "Centaur Code Mode exposes a large, dynamic connector catalog through a few tools. ",
    "Whenever a task involves an external service, private or current data, an external ",
    "action, or a service URL, first call `centaur_catalog_search` with the relevant ",
    "service names, URLs, domains and action; results include each function's ",
    "signature. Load a connector's full TypeScript declarations with ",
    "`centaur_catalog_load` when the one-line signature is not enough. Then call ",
    "connectors by writing JavaScript for `centaur_execute`: `code` is the body of an ",
    "async function, call connectors as ",
    "`await tools.<connector>.<function>(args)`, run independent calls together with ",
    "`Promise.all` or `Promise.allSettled` in one cell instead of several tool calls, ",
    "and `return` the JSON-serializable value you want back. `console.log` output is ",
    "returned with the result. Large outputs are truncated to ~10,000 tokens, so filter ",
    "and project data in JavaScript before returning. A cell has no `fetch`, no module ",
    "imports, no file access and no state between calls, and is limited to 10 minutes, ",
    "1000 calls and 8 concurrent calls."
);

/// Extra guidance included on named-bot DM threads where `centaur_execute`
/// can run with either the user's or the bot's credentials.
pub const CREDENTIALS_INSTRUCTIONS: &str = concat!(
    "[Credentials]\n",
    "In this direct message, `centaur_execute` accepts an optional `credentials` argument: ",
    "`\"user\"` (default: the DM user's credentials with the bot's credentials as fallback) ",
    "or `\"bot\"` (the bot's own shared credentials only). Use `credentials: \"bot\"` when ",
    "you need the bot's shared account rather than the user's personal credentials—for ",
    "example when both accounts target the same service (such as Google Calendar) and the ",
    "user's personal credential shadows or lacks access compared to the bot's shared one. ",
    "Cells run with `credentials: \"bot\"` do not attach a checked-out hand (`tools.hand`); ",
    "use default `\"user\"` credentials for hand work."
);

/// One tool: its name, description and JSON Schema for its arguments.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
}

impl ToolSpec {
    /// As an MCP `tools/list` entry.
    #[must_use]
    pub fn mcp(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "inputSchema": self.input_schema,
        })
    }
}

/// The search, load and execute tools, in that order.
#[must_use]
pub fn specs() -> Vec<ToolSpec> {
    specs_for(false)
}

/// The search, load and execute tools, optionally exposing the `credentials`
/// selector (`"user"` | `"bot"`) on `centaur_execute`.
#[must_use]
pub fn specs_for(credential_selector: bool) -> Vec<ToolSpec> {
    let mut execute_properties = serde_json::Map::new();
    execute_properties.insert(
        "code".to_owned(),
        json!({
            "type": "string",
            "minLength": 1,
            "description": "Async function body; `return` value is the cell result.",
        }),
    );
    if credential_selector {
        execute_properties.insert(
            "credentials".to_owned(),
            json!({
                "type": "string",
                "enum": ["user", "bot"],
                "description": "Which credential set to use for this cell: \"user\" (default, user's credentials with bot fallback) or \"bot\" (the bot's own shared credentials).",
            }),
        );
    }
    vec![
        ToolSpec {
            name: SEARCH,
            description: concat!(
                "Search Centaur's live connector catalog. The catalog is large and dynamic, so ",
                "search whenever a task involves an external service, private or current data, an ",
                "external action, or a service URL; include service names, URLs, domains and the ",
                "requested action as terms. Results include each function's signature. Load a ",
                "connector's full TypeScript declarations with `centaur_catalog_load` when needed."
            ),
            input_schema: json!({
                "type": "object",
                "required": ["query"],
                "additionalProperties": false,
                "properties": {
                    "query": {"type": "string", "minLength": 1},
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 50,
                        "description": "Maximum number of results (default 8).",
                    },
                },
            }),
        },
        ToolSpec {
            name: LOAD,
            description: concat!(
                "Load a connector's full TypeScript declarations and JSDoc, for a connector found ",
                "with `centaur_catalog_search`. Use it when the one-line signature from search is ",
                "not enough to call the connector correctly."
            ),
            input_schema: json!({
                "type": "object",
                "required": ["tool"],
                "additionalProperties": false,
                "properties": {
                    "tool": {"type": "string", "minLength": 1},
                },
            }),
        },
        ToolSpec {
            name: EXECUTE,
            description: concat!(
                "Run one JavaScript cell against Centaur's connectors. `code` is the body of ",
                "an async function: call connectors as `await tools.<connector>.<function>(args)`, ",
                "run independent calls together with `Promise.all` or `Promise.allSettled` in the ",
                "same cell instead of several tool calls, and `return` a JSON-serializable value, ",
                "which becomes the result. `console.log` output is returned too. Large outputs are ",
                "truncated to ~10,000 tokens, so filter and project data in JavaScript before ",
                "returning. There is no `fetch`, no module imports, no file access and no state ",
                "between cells. A cell is limited to 10 minutes, 1000 calls and 8 concurrent calls."
            ),
            input_schema: json!({
                "type": "object",
                "required": ["code"],
                "additionalProperties": false,
                "properties": execute_properties,
            }),
        },
    ]
}

/// A rendered tool result: the text the model reads, whether it is an error,
/// and the structured value MCP clients may use.
#[derive(Clone, Debug, PartialEq)]
pub struct Rendered {
    pub text: String,
    pub is_error: bool,
    pub structured: Option<Value>,
}

impl Rendered {
    #[must_use]
    pub fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: true,
            structured: None,
        }
    }
}

/// Truncate `text` from the middle when it exceeds `max_tokens` (~4 bytes per
/// token), matching nanocode's tool-output truncation format.
///
/// Returns `(output, truncated)`.
#[must_use]
pub fn limit_output(text: String, max_tokens: usize) -> (String, bool) {
    let byte_budget = max_tokens.saturating_mul(APPROX_BYTES_PER_TOKEN);
    if text.len() <= byte_budget {
        return (text, false);
    }

    let original_token_count = approx_tokens(text.len());
    let total_lines = text.lines().count();
    let truncated = truncate_middle(&text, byte_budget);
    (
        format!(
            "Warning: truncated output (original token count: {original_token_count})\n\
             Total output lines: {total_lines}\n\n\
             {truncated}"
        ),
        true,
    )
}

fn truncate_middle(text: &str, byte_budget: usize) -> String {
    if text.is_empty() {
        return String::new();
    }
    if byte_budget == 0 {
        return truncation_marker(text.len());
    }
    if text.len() <= byte_budget {
        return text.to_owned();
    }
    let left_budget = byte_budget / 2;
    let right_budget = byte_budget.saturating_sub(left_budget);
    let prefix_end = text.floor_char_boundary(left_budget);
    let suffix_start = text
        .ceil_char_boundary(text.len().saturating_sub(right_budget))
        .max(prefix_end);
    let marker = truncation_marker(suffix_start.saturating_sub(prefix_end));
    format!("{}{marker}{}", &text[..prefix_end], &text[suffix_start..])
}

fn truncation_marker(removed_bytes: usize) -> String {
    format!("…{} tokens truncated…", approx_tokens(removed_bytes))
}

const fn approx_tokens(bytes: usize) -> usize {
    bytes.div_ceil(APPROX_BYTES_PER_TOKEN)
}

/// A search response (`{results, catalog_revision}`), shown as pretty JSON.
#[must_use]
pub fn render_search(body: Value) -> Rendered {
    let raw = serde_json::to_string_pretty(&body).unwrap_or_else(|_| body.to_string());
    let (text, truncated) = limit_output(raw, MAX_OUTPUT_TOKENS);
    Rendered {
        text,
        is_error: false,
        structured: (!truncated).then_some(body),
    }
}

/// A load response (`{tool, description, brief}`): the description, then the
/// declarations.
#[must_use]
pub fn render_load(body: &Value) -> Rendered {
    let raw = ["description", "brief"]
        .iter()
        .filter_map(|field| body.get(field).and_then(Value::as_str).map(str::trim))
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let (text, _) = limit_output(raw, MAX_OUTPUT_TOKENS);
    Rendered {
        text,
        is_error: false,
        structured: None,
    }
}

/// The error for a connector a load could not find.
#[must_use]
pub fn render_unknown_tool(tool: &str) -> Rendered {
    Rendered::error(format!(
        "Unknown or unavailable tool {tool}. Use centaur_catalog_search to discover available tools."
    ))
}

/// A cell response (`{ok, result?, error?, logs}`). A failed cell is an error
/// result carrying its message, the failing tool, its stack and the logs.
pub fn render_exec(body: Value) -> Result<Rendered, serde_json::Error> {
    let response: ExecOutcome = serde_json::from_value(body)?;
    if response.ok {
        let mut raw = match response.result.as_ref() {
            Some(result) => serde_json::to_string_pretty(result)?,
            None => "null".to_owned(),
        };
        append_logs(&mut raw, &response.logs);
        let (text, truncated) = limit_output(raw, MAX_OUTPUT_TOKENS);
        return Ok(Rendered {
            text,
            is_error: false,
            structured: (!truncated).then(|| {
                json!({
                    "result": response.result,
                    "logs": response.logs,
                })
            }),
        });
    }
    let failure = response.error.unwrap_or_default();
    let mut raw = if failure.message.is_empty() {
        "Code Mode cell failed".to_owned()
    } else {
        failure.message
    };
    for extra in [
        failure.tool.map(|tool| format!("tool: {tool}")),
        failure.stack,
    ]
    .into_iter()
    .flatten()
    {
        raw.push_str(&format!("\n\n{extra}"));
    }
    append_logs(&mut raw, &response.logs);
    let (text, _) = limit_output(raw, MAX_OUTPUT_TOKENS);
    Ok(Rendered::error(text))
}

fn append_logs(text: &mut String, logs: &[String]) {
    if logs.is_empty() {
        return;
    }
    text.push_str("\n\nlogs:\n");
    text.push_str(&logs.join("\n"));
}

#[derive(serde::Deserialize)]
struct ExecOutcome {
    ok: bool,
    result: Option<Value>,
    error: Option<ExecFailure>,
    #[serde(default)]
    logs: Vec<String>,
}

#[derive(Default, serde::Deserialize)]
struct ExecFailure {
    #[serde(default)]
    message: String,
    #[serde(default)]
    stack: Option<String>,
    #[serde(default)]
    tool: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specs_are_search_load_execute() {
        let names: Vec<_> = specs().iter().map(|spec| spec.name).collect();
        assert_eq!(names, [SEARCH, LOAD, EXECUTE]);
        assert_eq!(specs()[2].mcp()["inputSchema"]["required"], json!(["code"]));
    }

    #[test]
    fn renders_cells() {
        let ok = render_exec(json!({"ok": true, "result": {"a": 1}, "logs": ["hi"]})).unwrap();
        assert!(!ok.is_error);
        assert_eq!(ok.text, "{\n  \"a\": 1\n}\n\nlogs:\nhi");

        let failed = render_exec(json!({
            "ok": false,
            "error": {"message": "boom", "tool": "slack.channels"},
            "logs": [],
        }))
        .unwrap();
        assert!(failed.is_error);
        assert_eq!(failed.text, "boom\n\ntool: slack.channels");
    }

    #[test]
    fn renders_loads() {
        let rendered = render_load(&json!({"description": "Slack", "brief": "declare ..."}));
        assert_eq!(rendered.text, "Slack\n\ndeclare ...");
    }

    #[test]
    fn limit_output_leaves_within_budget_untouched() {
        let exact = "a".repeat(10 * APPROX_BYTES_PER_TOKEN);
        let (out, truncated) = limit_output(exact.clone(), 10);
        assert!(!truncated);
        assert_eq!(out, exact);
    }

    #[test]
    fn limit_output_truncates_middle_with_nanocode_format() {
        let input = format!("HEAD\n{}\nTAIL", "x".repeat(400));
        let (out, truncated) = limit_output(input.clone(), 10);
        assert!(truncated);
        assert!(out.starts_with("Warning: truncated output (original token count: 103)\n"));
        assert!(out.contains("Total output lines: 3\n\n"));
        assert!(out.contains("HEAD\n"));
        assert!(out.contains("…93 tokens truncated…"));
        assert!(out.ends_with("\nTAIL"));
    }

    #[test]
    fn limit_output_respects_utf8_boundaries() {
        let input = "🦀".repeat(50); // 200 bytes
        let (out, truncated) = limit_output(input, 5); // 20-byte budget
        assert!(truncated);
        assert!(out.contains("tokens truncated…"));
        assert!(out.ends_with("🦀🦀"));
    }

    #[test]
    fn render_exec_truncates_huge_output_and_drops_structured() {
        let huge = "a".repeat(MAX_OUTPUT_TOKENS * APPROX_BYTES_PER_TOKEN + 4_000);
        let rendered = render_exec(json!({
            "ok": true,
            "result": huge,
            "logs": ["tail-log"],
        }))
        .unwrap();
        assert!(!rendered.is_error);
        assert!(rendered.structured.is_none());
        assert!(
            rendered
                .text
                .starts_with("Warning: truncated output (original token count: ")
        );
        assert!(rendered.text.contains("tokens truncated…"));
        assert!(rendered.text.ends_with("tail-log"));
    }

    #[test]
    fn render_exec_truncates_huge_error_output() {
        let huge = "e".repeat(MAX_OUTPUT_TOKENS * APPROX_BYTES_PER_TOKEN + 4_000);
        let rendered = render_exec(json!({
            "ok": false,
            "error": {"message": huge},
            "logs": ["end-marker"],
        }))
        .unwrap();
        assert!(rendered.is_error);
        assert!(rendered.structured.is_none());
        assert!(
            rendered
                .text
                .starts_with("Warning: truncated output (original token count: ")
        );
        assert!(rendered.text.ends_with("end-marker"));
    }

    #[test]
    fn render_search_and_load_truncate_huge_output() {
        let huge = "s".repeat(MAX_OUTPUT_TOKENS * APPROX_BYTES_PER_TOKEN + 4_000);
        let search = render_search(json!({"results": [huge], "catalog_revision": 1}));
        assert!(search.structured.is_none());
        assert!(
            search
                .text
                .starts_with("Warning: truncated output (original token count: ")
        );

        let load = render_load(&json!({"description": "Desc", "brief": huge}));
        assert!(
            load.text
                .starts_with("Warning: truncated output (original token count: ")
        );
    }
}
