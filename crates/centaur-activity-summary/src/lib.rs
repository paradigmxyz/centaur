//! Shared live activity-summary and chat progress-update logic used by both
//! `centaur-api-server` (for sandbox sessions) and `centaur-brain` (for
//! `nanocode` sessions).

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use reqwest::StatusCode;
use serde_json::{Value, json};
use thiserror::Error;

pub const SESSION_ACTIVITY_SUMMARY_EVENT: &str = "session.activity_summary";
pub const SESSION_PROGRESS_UPDATE_EVENT: &str = "session.progress_update";

/// How often running executions are checked for a due progress update, so an
/// update still lands while a long tool call produces no new events.
pub const PROGRESS_UPDATE_TICK: Duration = Duration::from_secs(15);
/// Progress model calls run off the event loop; this bounds how many run at once.
pub const PROGRESS_UPDATE_CONCURRENCY: usize = 4;
pub const PROGRESS_UPDATE_MAX_OUTPUT_TOKENS: u16 = 512;
const PROGRESS_UPDATE_MAX_CHARS: usize = 500;

pub const PROGRESS_UPDATE_PROMPT: &str = "\
You write a short progress update that a software agent posts in a chat thread while it \
is still working on a long request. Use only the supplied event facts. Write one or two \
first-person sentences, at most 280 characters in total, as if you are the agent. The \
reader asked for the work and cares about substance, not mechanics: say what you have \
learned or found so far about their request and which part of the problem you are \
working on now, naming concrete subjects (a service, PR, dataset, metric, partner, or \
finding). Never name or describe the tools, CLIs, scripts, linters, commands, files, or \
shell steps you used, and never narrate mechanics such as running, invoking, linting, \
installing, reading output, changing directories, or checking help. Bad: \"I ran \
prose-lint to check the extracted text.\" Good: \"About 360 requests since May are mostly \
code review and debugging; I'm sorting the rest by team.\" Do not repeat the previous \
update; if the facts add nothing new or only describe mechanics, output exactly SKIP. \
Do not promise a finish time. Do not mention paths, IDs, or flags. Never mention or tag \
a person, group, or channel. Do not refer to \"the agent\". No markdown headings, no \
quotes, no event IDs, and no speculation.";

pub const SYSTEM_PROMPT: &str = "\
You write live status text for a software agent. Use only the supplied event facts. \
Write one first-person present-tense sentence of at most 40 characters, including \
spaces, as if you are the agent. The hard limit is 45 characters: anything longer is \
thrown away, so when in doubt cut words and use the shortest name for things. \
Describe the current step or latest finding, not the overall session goal: say what \
you are doing or learned right now, like \"I'm computing TPS from blocks\", \
\"I found the chain config\", or \"I'm blocked on metrics access\". Take the newest \
facts labeled commentary, plan, or tool as the current step; earlier facts are only \
context. Name one specific thing from the facts (a chain, PR, partner, tool, or \
topic); avoid generic words like details, info, items, update, or summary, and avoid \
repeating the session goal word for word. Each status must say something new \
compared to the previous status sentence; if you cannot, output exactly SKIP. If the \
facts only show setup, help output, dependency installs, builds, command output, \
logs, tests, or other mechanics, output exactly SKIP. Do not mention commands, \
paths, IDs, or flags. Never mention or tag a person, group, or channel. Do not refer \
to \"the agent\". No markdown, no quotes, no event IDs, and no speculation.";

#[derive(Clone, Debug)]
pub struct ActivitySummaryConfig {
    pub base_url: String,
    pub api_key: String,
    pub max_facts: usize,
    pub max_output_tokens: u16,
    pub min_interval: Duration,
    pub model: String,
    /// `None` omits the parameter, for servers that reject an unknown field.
    pub reasoning_effort: Option<String>,
    pub timeout: Duration,
    /// `None` disables chat progress updates for long-running executions.
    pub progress: Option<ProgressUpdateConfig>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProgressUpdateConfig {
    /// Execution age before the first progress update.
    pub after: Duration,
    /// Minimum time between progress updates for one execution.
    pub interval: Duration,
}

#[derive(Debug)]
pub struct ExecutionActivity<K> {
    facts: VecDeque<ActivityFact>,
    goal: Option<String>,
    last_attempt_at: Option<Instant>,
    pub last_progress: Option<String>,
    last_progress_attempt_at: Option<Instant>,
    last_progress_signature: Option<String>,
    pub last_published_signature: Option<String>,
    pub last_summary: Option<String>,
    max_facts: usize,
    started_at: Instant,
    thread_key: K,
}

impl<K> ExecutionActivity<K> {
    pub fn new(thread_key: K, max_facts: usize, goal: Option<String>, started_at: Instant) -> Self {
        Self {
            facts: VecDeque::with_capacity(max_facts),
            goal,
            last_attempt_at: None,
            last_progress: None,
            last_progress_attempt_at: None,
            last_progress_signature: None,
            last_published_signature: None,
            last_summary: None,
            max_facts,
            started_at,
            thread_key,
        }
    }

    pub fn thread_key(&self) -> &K {
        &self.thread_key
    }

    pub fn set_goal_if_empty(&mut self, goal: Option<String>) {
        if self.goal.is_none() {
            self.goal = goal;
        }
    }

    /// Returns the progress prompt and execution age once the execution has
    /// run past `after`, at most once per `interval`, and only when new
    /// activity arrived since the previous attempt.
    pub fn prepare_progress(
        &mut self,
        now: Instant,
        config: ProgressUpdateConfig,
    ) -> Option<(String, Duration)> {
        let elapsed = now.saturating_duration_since(self.started_at);
        if elapsed < config.after {
            return None;
        }
        if self
            .last_progress_attempt_at
            .is_some_and(|last| now.saturating_duration_since(last) < config.interval)
        {
            return None;
        }
        if !self.facts.iter().any(ActivityFact::is_substantive) {
            return None;
        }
        let signature = self.progress_signature();
        if self.last_progress_signature.as_ref() == Some(&signature) {
            return None;
        }
        self.last_progress_attempt_at = Some(now);
        self.last_progress_signature = Some(signature);
        Some((self.progress_prompt(elapsed), elapsed))
    }

    pub fn progress_prompt(&self, elapsed: Duration) -> String {
        let minutes = (elapsed.as_secs() / 60).max(1);
        let mut lines = vec![format!("Time spent so far: about {minutes} minutes")];
        if let Some(update) = self.last_progress.as_deref() {
            lines.push(format!("Previous progress update: {update}"));
        }
        if let Some(goal) = self.goal.as_deref() {
            lines.push(format!("Session goal: {goal}"));
        }
        lines.push("Recent activity facts, oldest to newest:".to_owned());
        for fact in self.facts.iter().filter(|fact| fact.is_substantive()) {
            lines.push(format!("- {}: {}", fact.kind, fact.text));
        }
        lines.join("\n")
    }

    /// Progress updates only track substantive facts, so tool churn alone
    /// never triggers a new chat message.
    fn progress_signature(&self) -> String {
        self.facts
            .iter()
            .filter(|fact| fact.is_substantive())
            .map(|fact| format!("{}={}", fact.kind, fact.text))
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn push(&mut self, fact: ActivityFact) {
        if !fact.is_publishable() {
            return;
        }
        if self
            .facts
            .iter()
            .any(|existing| existing.kind == fact.kind && existing.text == fact.text)
        {
            return;
        }
        self.facts.push_back(fact);
        while self.facts.len() > self.max_facts {
            self.facts.pop_front();
        }
    }

    pub fn prepare_publish(&mut self, now: Instant, min_interval: Duration) -> Option<String> {
        if self.facts.is_empty() {
            return None;
        }
        if !self.facts.iter().any(ActivityFact::is_publishable) {
            return None;
        }
        if self
            .last_attempt_at
            .is_some_and(|last| now.saturating_duration_since(last) < min_interval)
        {
            return None;
        }
        let signature = self.signature();
        if self
            .last_published_signature
            .as_ref()
            .is_some_and(|last| last == &signature)
        {
            return None;
        }
        self.last_attempt_at = Some(now);
        Some(self.prompt())
    }

    pub fn prompt(&self) -> String {
        let mut lines = Vec::new();
        if let Some(summary) = self.last_summary.as_deref() {
            lines.push(format!("Previous status sentence: {summary}"));
        }
        if let Some(goal) = self.goal.as_deref() {
            lines.push(format!("Session goal: {goal}"));
        }
        lines.push("Recent activity facts, oldest to newest:".to_owned());
        for fact in self.facts.iter().filter(|fact| fact.is_publishable()) {
            lines.push(format!("- {}: {}", fact.kind, fact.text));
        }
        lines.join("\n")
    }

    pub fn signature(&self) -> String {
        let goal = self.goal.as_deref().unwrap_or_default();
        std::iter::once(format!("goal={goal}"))
            .chain(
                self.facts
                    .iter()
                    .filter(|fact| fact.is_publishable())
                    .map(|fact| format!("{}={}", fact.kind, fact.text)),
            )
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActivitySignal {
    High,
    Low,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActivityFact {
    kind: &'static str,
    signal: ActivitySignal,
    text: String,
}

impl ActivityFact {
    // Facts and the goal feed the model prompt, so mentions are stripped
    // before the model can see and repeat them.
    pub fn high(kind: &'static str, text: impl Into<String>) -> Self {
        Self {
            kind,
            signal: ActivitySignal::High,
            text: strip_mentions(&text.into()),
        }
    }

    pub fn low(kind: &'static str, text: impl Into<String>) -> Self {
        Self {
            kind,
            signal: ActivitySignal::Low,
            text: strip_mentions(&text.into()),
        }
    }

    pub fn is_publishable(&self) -> bool {
        self.signal == ActivitySignal::High
    }

    /// Facts that describe what the agent is learning or deciding, as opposed
    /// to which tool, command, or file it touched. Chat progress updates use
    /// only these so they report substance instead of mechanics.
    pub fn is_substantive(&self) -> bool {
        self.is_publishable() && matches!(self.kind, "commentary" | "plan" | "thinking")
    }
}

pub fn clean_goal_text(value: &str) -> Option<String> {
    let text = one_line(&strip_mentions(value), 160);
    let lower = text.to_ascii_lowercase();
    if lower.is_empty()
        || matches!(
            lower.as_str(),
            "continue" | "go on" | "ok" | "okay" | "yes" | "yep" | "sure"
        )
    {
        return None;
    }
    Some(text)
}

pub fn activity_fact_from_line(line: &str) -> Option<ActivityFact> {
    let value = serde_json::from_str::<Value>(line).ok()?;
    activity_fact_from_value(&value)
}

pub fn activity_fact_from_value(value: &Value) -> Option<ActivityFact> {
    let event_type = event_type(value)?;
    let normalized = event_type.replace('/', ".");
    match normalized.as_str() {
        "turn.plan.updated" => plan_fact(value),
        "item.plan.delta" => string_field(value, &["delta", "text"])
            .map(|text| ActivityFact::high("plan", format!("planning {}", one_line(&text, 180)))),
        "item.reasoning.summaryTextDelta" | "item.reasoning.textDelta" => {
            string_field(value, &["delta", "text"])
                .map(|text| ActivityFact::high("thinking", one_line(&text, 220)))
        }
        "item.commandExecution.outputDelta" => None,
        "item.mcpToolCall.progress" => Some(ActivityFact::high("tool", progress_fact_text(value))),
        "item.started" | "item.updated" | "item.completed" => item_fact(value, &normalized),
        "assistant" => assistant_tool_fact(value),
        "tool" | "user" => tool_result_fact(value),
        _ => None,
    }
}

/// Filters filler commentary phrases that carry no substance.
pub fn is_low_signal_commentary(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    lower.is_empty()
        || lower == "i'll take a look."
        || lower == "i\u{2019}ll take a look."
        || lower == "i'll check."
        || lower == "i\u{2019}ll check."
        || lower == "i'm working on it."
        || lower == "i\u{2019}m working on it."
}

pub fn one_line(value: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut count = 0usize;
    let mut truncated = false;
    let mut in_space = true;
    for ch in value.chars() {
        if ch.is_whitespace() {
            in_space = true;
            continue;
        }
        if in_space && !out.is_empty() {
            if count == max_chars {
                truncated = true;
                break;
            }
            out.push(' ');
            count += 1;
        }
        in_space = false;
        if count == max_chars {
            truncated = true;
            break;
        }
        out.push(ch);
        count += 1;
    }
    if !truncated {
        return out;
    }
    let keep = max_chars.saturating_sub(3);
    let mut clipped: String = out.chars().take(keep).collect();
    clipped.push_str("...");
    clipped
}

pub fn sanitize_summary(summary: &str) -> Option<String> {
    let summary = strip_mentions(summary);
    let summary = summary
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim()
        .trim_end_matches('.')
        .to_owned();
    if summary.eq_ignore_ascii_case("skip") || summary.chars().count() > 45 {
        return None;
    }
    if is_generic_summary(&summary) {
        return None;
    }
    (!summary.is_empty()).then_some(summary)
}

pub fn sanitize_progress_update(text: &str) -> Option<String> {
    let text = strip_mentions(text);
    let text = text.trim().trim_matches('"').trim();
    if text.is_empty()
        || text.eq_ignore_ascii_case("skip")
        || text.chars().count() > PROGRESS_UPDATE_MAX_CHARS
    {
        return None;
    }
    Some(text.to_owned())
}

/// Removes chat mention syntax so status text can never notify anyone. Slack
/// and Discord tokens such as `<@U123>`, `<!here>`, and `<#C123>` are dropped,
/// and the `@` is removed from handles such as `@channel` or `@octocat`.
/// An `@` inside a word, as in an email address, is kept.
pub fn strip_mentions(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut previous: Option<char> = None;
    while let Some(ch) = chars.next() {
        if ch == '<' && matches!(chars.peek(), Some('@' | '!' | '#')) {
            chars.by_ref().find(|&next| next == '>');
            out.push(' ');
            previous = Some(' ');
            continue;
        }
        if ch == '@' && !previous.is_some_and(char::is_alphanumeric) {
            continue;
        }
        out.push(ch);
        previous = Some(ch);
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn summaries_are_similar(previous: &str, candidate: &str) -> bool {
    let previous = summary_keywords(previous);
    let candidate = summary_keywords(candidate);
    if previous.is_empty() || candidate.is_empty() {
        return false;
    }
    let shared = candidate
        .iter()
        .filter(|word| previous.contains(*word))
        .count();
    let smaller = previous.len().min(candidate.len());
    shared * 4 >= smaller * 3
}

pub fn string_at(value: &Value, path: &[&str]) -> Option<String> {
    let mut current = value;
    for key in path {
        current = current.get(*key)?;
    }
    current
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn event_type(value: &Value) -> Option<String> {
    string_at(value, &["method"]).or_else(|| string_at(value, &["type"]))
}

fn plan_fact(value: &Value) -> Option<ActivityFact> {
    let plan = value
        .get("plan")
        .or_else(|| value.get("params").and_then(|params| params.get("plan")))?;
    let items = plan.as_array()?;
    let current = items
        .iter()
        .find(|item| {
            let status = string_at(item, &["status"])
                .unwrap_or_default()
                .to_ascii_lowercase();
            matches!(
                status.as_str(),
                "inprogress" | "in_progress" | "running" | "pending" | ""
            )
        })
        .or_else(|| items.last())?;
    let step = string_at(current, &["step"])
        .or_else(|| string_at(current, &["title"]))
        .or_else(|| string_at(current, &["text"]))?;
    Some(ActivityFact::high(
        "plan",
        format!("working on {}", one_line(&strip_plan_marker(&step), 180)),
    ))
}

fn item_fact(value: &Value, normalized_event_type: &str) -> Option<ActivityFact> {
    let item = protocol_item(value)?;
    let item_type = string_at(item, &["type"]).unwrap_or_default();
    let completed = normalized_event_type == "item.completed";
    match item_type.as_str() {
        "commandExecution" | "command_execution" => {
            let command = string_at(item, &["command"]).unwrap_or_else(|| "command".to_owned());
            command_fact(&command, completed)
        }
        "fileChange" | "file_change" => Some(ActivityFact::high(
            "files",
            file_change_text(item, completed),
        )),
        "reasoning" => reasoning_item_fact(item, completed),
        "mcpToolCall" | "mcp_tool_call" | "dynamicToolCall" | "dynamic_tool_call" => {
            let name = tool_name(item);
            let action = if completed { "finished using" } else { "using" };
            Some(ActivityFact::high("tool", format!("{action} {name}")))
        }
        "agentMessage" | "agent_message" => agent_message_fact(item, completed),
        "plan" => string_at(item, &["text"]).map(|text| {
            ActivityFact::high("plan", format!("updated plan {}", one_line(&text, 180)))
        }),
        _ => None,
    }
}

fn command_fact(command: &str, completed: bool) -> Option<ActivityFact> {
    let command = unwrap_shell_command(command);
    if is_low_signal_command(&command) {
        return Some(ActivityFact::low(
            "command",
            low_signal_command_label(&command),
        ));
    }
    let tool = command_tool_name(&command)?;
    let action = if completed { "finished using" } else { "using" };
    Some(ActivityFact::high("tool", format!("{action} {tool}")))
}

fn agent_message_fact(item: &Value, completed: bool) -> Option<ActivityFact> {
    if !completed {
        return None;
    }
    let phase = string_at(item, &["phase"]).unwrap_or_default();
    if phase != "commentary" {
        return None;
    }
    let text = string_at(item, &["text"])?;
    if is_low_signal_commentary(&text) {
        return None;
    }
    Some(ActivityFact::high("commentary", one_line(&text, 220)))
}

fn protocol_item(value: &Value) -> Option<&Value> {
    value
        .get("item")
        .or_else(|| value.get("params").and_then(|params| params.get("item")))
}

fn reasoning_item_fact(item: &Value, completed: bool) -> Option<ActivityFact> {
    let text = string_at(item, &["text"])
        .or_else(|| array_text(item.get("summary")))
        .or_else(|| array_text(item.get("content")))?;
    Some(ActivityFact::high(
        "thinking",
        if completed {
            format!("finished thinking about {}", one_line(&text, 180))
        } else {
            one_line(&text, 220)
        },
    ))
}

fn file_change_text(item: &Value, completed: bool) -> String {
    let action = if completed {
        "finished editing"
    } else {
        "editing"
    };
    let paths = item
        .get("changes")
        .and_then(Value::as_array)
        .map(|changes| {
            changes
                .iter()
                .filter_map(|change| string_at(change, &["path"]))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if paths.is_empty() {
        return format!("{action} files");
    }
    let unique = paths
        .into_iter()
        .fold(Vec::<String>::new(), |mut out, path| {
            if !out.contains(&path) {
                out.push(path);
            }
            out
        });
    format!("{action} {}", one_line(&unique.join(", "), 180))
}

fn progress_fact_text(value: &Value) -> String {
    let name = string_at(value, &["name"])
        .or_else(|| string_at(value, &["toolName"]))
        .or_else(|| string_at(value, &["params", "name"]))
        .or_else(|| string_at(value, &["params", "toolName"]))
        .unwrap_or_else(|| "tool".to_owned());
    format!("waiting on {}", one_line(&name, 80))
}

fn assistant_tool_fact(value: &Value) -> Option<ActivityFact> {
    let content = value.get("content").and_then(Value::as_array)?;
    let tool = content
        .iter()
        .find(|item| string_at(item, &["type"]).as_deref() == Some("tool_use"))?;
    Some(ActivityFact::high(
        "tool",
        format!("using {}", tool_name(tool)),
    ))
}

fn tool_result_fact(value: &Value) -> Option<ActivityFact> {
    let content = value.get("content").and_then(Value::as_array)?;
    if content.iter().any(|item| {
        string_at(item, &["type"]).as_deref() == Some("tool_result")
            || string_at(item, &["tool_use_id"]).is_some()
    }) {
        return Some(ActivityFact::low("tool", "reading tool results"));
    }
    None
}

fn tool_name(item: &Value) -> String {
    let name = string_at(item, &["name"])
        .or_else(|| string_at(item, &["toolName"]))
        .or_else(|| string_at(item, &["tool_name"]))
        .or_else(|| string_at(item, &["tool"]))
        .or_else(|| string_at(item, &["serverLabel"]))
        .or_else(|| string_at(item, &["server_label"]))
        .unwrap_or_else(|| "tool".to_owned());
    one_line(&name, 80)
}

fn command_tool_name(command: &str) -> Option<String> {
    // `cd repo && tool ...` names the tool, not `cd`.
    let command = command.split("&&").map(str::trim).find(|segment| {
        let first = segment.split_whitespace().next().unwrap_or_default();
        !matches!(first, "cd" | "pushd" | "export" | "source" | "." | "set")
    })?;
    let first = command
        .split_whitespace()
        .next()?
        .trim_matches(|ch| ch == '"' || ch == '\'');
    let name = first.rsplit('/').next().unwrap_or(first);
    if name.is_empty() || is_shell_or_package_command(name) {
        return None;
    }
    Some(one_line(name, 80))
}

fn is_low_signal_command(command: &str) -> bool {
    let lower = command.to_ascii_lowercase();
    let first = lower.split_whitespace().next().unwrap_or_default();
    lower.is_empty()
        || lower == "command"
        || lower.contains(" --help")
        || lower.ends_with(" --help")
        || lower.contains(" -h")
        || lower.contains("centaur-tools list")
        || lower.contains("centaur-tools refresh")
        || lower.contains("uv sync")
        || lower.contains("uv pip install")
        || lower.contains("pip install")
        || lower.contains("pnpm install")
        || lower.contains("npm install")
        || lower.contains("cargo build")
        || lower.contains("cargo check")
        || lower.contains("cargo test")
        || lower.contains("cargo fmt")
        || lower.contains("ruff ")
        || lower.contains("pytest")
        || lower.contains("helm template")
        || lower.contains("helm lint")
        || matches!(
            first,
            "rg" | "grep"
                | "sed"
                | "awk"
                | "cat"
                | "ls"
                | "find"
                | "git"
                | "kubectl"
                | "jq"
                | "curl"
                | "python"
                | "python3"
                | "node"
                | "sh"
                | "bash"
        )
}

fn low_signal_command_label(command: &str) -> String {
    let lower = command.to_ascii_lowercase();
    if lower.contains(" --help") || lower.ends_with(" --help") || lower.contains(" -h") {
        "checking tool help".to_owned()
    } else if lower.contains("install") || lower.contains("build") {
        "setup work".to_owned()
    } else {
        "mechanical command".to_owned()
    }
}

fn is_shell_or_package_command(name: &str) -> bool {
    matches!(
        name,
        "bash"
            | "sh"
            | "zsh"
            | "python"
            | "python3"
            | "node"
            | "bun"
            | "uv"
            | "pip"
            | "pnpm"
            | "npm"
            | "cargo"
            | "git"
            | "kubectl"
            | "rg"
            | "grep"
            | "sed"
            | "awk"
            | "cat"
            | "ls"
            | "find"
            | "jq"
            | "curl"
            | "cd"
            | "pushd"
            | "export"
            | "source"
            | "env"
            | "echo"
            | "printf"
            | "head"
            | "tail"
            | "wc"
            | "sort"
            | "mkdir"
            | "cp"
            | "mv"
            | "rm"
            | "touch"
            | "tee"
            | "xargs"
            | "timeout"
            | "sleep"
            | "which"
    )
}

fn array_text(value: Option<&Value>) -> Option<String> {
    let texts = value?
        .as_array()?
        .iter()
        .filter_map(|item| {
            if let Some(text) = item.as_str() {
                return Some(text.to_owned());
            }
            string_at(item, &["text"])
        })
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>();
    (!texts.is_empty()).then(|| texts.join(" "))
}

fn string_field(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| string_at(value, &[*key]))
}

fn strip_plan_marker(value: &str) -> String {
    let mut text = value.trim();
    if let Some(rest) = text.strip_prefix("- ") {
        text = rest;
    } else if let Some(rest) = text.strip_prefix("* ") {
        text = rest;
    }
    for marker in ["[ ] ", "[x] ", "[X] "] {
        if let Some(rest) = text.strip_prefix(marker) {
            text = rest;
        }
    }
    text.trim().to_owned()
}

fn unwrap_shell_command(command: &str) -> String {
    let trimmed = command.trim();
    let Some(rest) = trimmed.strip_prefix("/bin/bash -lc ") else {
        return trimmed.to_owned();
    };
    rest.trim()
        .trim_matches(|ch| ch == '"' || ch == '\'')
        .trim()
        .to_owned()
}

fn is_generic_summary(summary: &str) -> bool {
    let normalized = normalize_summary(summary);
    normalized.is_empty()
        || normalized.contains("gathering details")
        || normalized.contains("gathering info")
        || (normalized.contains("gathering") && normalized.contains("info"))
        || normalized.contains("listing available")
        || normalized.contains("available items")
        || normalized.contains("preparing your update")
        || normalized.contains("preparing your summary")
        || (normalized.contains("preparing your") && normalized.contains("summary"))
        || normalized.contains("checking the request")
        || normalized.contains("working on it")
        || normalized.contains("making progress")
        || normalized.contains("handling the task")
}

fn summary_keywords(summary: &str) -> Vec<String> {
    normalize_summary(summary)
        .split_whitespace()
        .filter(|word| {
            !matches!(
                *word,
                "i" | "m"
                    | "im"
                    | "i'm"
                    | "am"
                    | "the"
                    | "a"
                    | "an"
                    | "for"
                    | "to"
                    | "on"
                    | "your"
                    | "my"
                    | "this"
                    | "that"
            )
        })
        .map(ToOwned::to_owned)
        .collect()
}

fn normalize_summary(summary: &str) -> String {
    summary
        .to_ascii_lowercase()
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Clone)]
pub struct ActivitySummaryClient {
    api_key: String,
    client: reqwest::Client,
    model: String,
    reasoning_effort: Option<String>,
    responses_url: String,
}

impl ActivitySummaryClient {
    pub fn new(config: &ActivitySummaryConfig) -> Result<Self, ClientError> {
        let client = reqwest::Client::builder()
            .timeout(config.timeout)
            .build()
            .map_err(ClientError::Http)?;
        let responses_url = format!("{}/responses", config.base_url.trim_end_matches('/'));
        Ok(Self {
            api_key: config.api_key.clone(),
            client,
            model: config.model.clone(),
            reasoning_effort: config.reasoning_effort.clone(),
            responses_url,
        })
    }

    /// The summary budget is small, so a server that resolves an absent effort
    /// to its highest level spends the whole budget reasoning and returns an
    /// `incomplete` response with no message. Sending an explicit effort avoids
    /// depending on the server's default; `None` omits it for servers that
    /// reject the field.
    pub fn request_body(&self, instructions: &str, prompt: &str, max_output_tokens: u16) -> Value {
        let mut body = json!({
            "model": self.model.as_str(),
            "instructions": instructions,
            "input": prompt,
            "max_output_tokens": max_output_tokens,
            "store": false,
        });
        if let Some(effort) = &self.reasoning_effort
            && let Some(object) = body.as_object_mut()
        {
            object.insert("reasoning".to_owned(), json!({ "effort": effort }));
        }
        body
    }

    pub async fn respond(
        &self,
        instructions: &str,
        prompt: &str,
        max_output_tokens: u16,
    ) -> Result<String, ClientError> {
        let response = self
            .client
            .post(&self.responses_url)
            .bearer_auth(&self.api_key)
            .json(&self.request_body(instructions, prompt, max_output_tokens))
            .send()
            .await?;
        let status = response.status();
        let body = response.text().await?;
        if !status.is_success() {
            return Err(ClientError::OpenAiStatus {
                body: redact_openai_error_body(&body),
                status,
            });
        }
        let value = serde_json::from_str::<Value>(&body)?;
        if let Some(reason) = string_at(&value, &["incomplete_details", "reason"]) {
            return Err(ClientError::Incomplete { reason });
        }
        extract_response_text(&value).ok_or(ClientError::MissingOutputText)
    }
}

fn extract_response_text(value: &Value) -> Option<String> {
    if let Some(text) = string_at(value, &["output_text"]) {
        return Some(text);
    }
    let output = value.get("output")?.as_array()?;
    let mut parts = Vec::new();
    for item in output {
        let Some(content) = item.get("content").and_then(Value::as_array) else {
            continue;
        };
        for content_item in content {
            if let Some(text) = string_at(content_item, &["text"]) {
                parts.push(text);
            }
        }
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

fn redact_openai_error_body(body: &str) -> String {
    let body = one_line(body, 300);
    let marker = "Incorrect API key provided:";
    let Some(marker_index) = body.find(marker) else {
        return body;
    };
    let value_start = marker_index + marker.len();
    let value_end = body[value_start..]
        .find('.')
        .map(|offset| value_start + offset)
        .unwrap_or(body.len());
    format!(
        "{} [redacted]{}",
        body[..value_start].trim_end(),
        &body[value_end..]
    )
}

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("activity summary HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("activity summary OpenAI request failed with {status}: {body}")]
    OpenAiStatus { status: StatusCode, body: String },
    #[error("activity summary OpenAI response incomplete: {reason}")]
    Incomplete { reason: String },
    #[error("activity summary OpenAI response did not include output text")]
    MissingOutputText,
    #[error("activity summary JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_plan_update_into_activity_fact() {
        let fact = activity_fact_from_value(&json!({
            "type": "turn.plan.updated",
            "plan": [
                {"step": "Inspect App Server events", "status": "completed"},
                {"step": "Add activity summary worker", "status": "in_progress"}
            ]
        }))
        .unwrap();

        assert_eq!(
            fact,
            ActivityFact::high("plan", "working on Add activity summary worker")
        );
    }

    #[test]
    fn drops_low_signal_command_events() {
        let fact = activity_fact_from_value(&json!({
            "method": "item/started",
            "params": {
                "item": {
                    "id": "cmd-1",
                    "type": "commandExecution",
                    "command": "/bin/bash -lc 'centaur-tools list'"
                }
            }
        }))
        .unwrap();

        assert_eq!(fact, ActivityFact::low("command", "mechanical command"));
    }

    #[test]
    fn projects_tool_command_by_tool_name() {
        let fact = activity_fact_from_value(&json!({
            "method": "item/started",
            "params": {
                "item": {
                    "id": "cmd-1",
                    "type": "commandExecution",
                    "command": "/bin/bash -lc 'websearch search --query usdG yield'"
                }
            }
        }))
        .unwrap();

        assert_eq!(fact, ActivityFact::high("tool", "using websearch"));
    }

    #[test]
    fn captures_completed_agent_commentary_as_activity() {
        let fact = activity_fact_from_value(&json!({
            "method": "item/completed",
            "params": {
                "item": {
                    "id": "msg-1",
                    "phase": "commentary",
                    "text": "I'll trace the USDG vault yield source.",
                    "type": "agentMessage"
                }
            }
        }))
        .unwrap();

        assert_eq!(
            fact,
            ActivityFact::high("commentary", "I'll trace the USDG vault yield source.")
        );
    }

    #[test]
    fn extracts_output_text_from_responses_body() {
        let text = extract_response_text(&json!({
            "output": [
                {
                    "type": "message",
                    "content": [
                        {"type": "output_text", "text": "I'm inspecting events."}
                    ]
                }
            ]
        }))
        .unwrap();

        assert_eq!(text, "I'm inspecting events.");
    }

    #[test]
    fn detects_incomplete_responses_body() {
        let reason = string_at(
            &json!({
                "status": "incomplete",
                "incomplete_details": {"reason": "max_output_tokens"},
                "output": [
                    {"type": "reasoning", "content": [], "summary": []}
                ]
            }),
            &["incomplete_details", "reason"],
        )
        .unwrap();

        assert_eq!(reason, "max_output_tokens");
    }

    #[test]
    fn redacts_openai_invalid_key_errors() {
        let redacted = redact_openai_error_body(
            r#"{"error":{"message":"Incorrect API key provided: sk-svc-secret. You can find your API key at https://platform.openai.com/account/api-keys."}}"#,
        );

        assert!(redacted.contains("Incorrect API key provided: [redacted]"));
        assert!(!redacted.contains("sk-svc-secret"));
    }

    fn activity(started_at: Instant) -> ExecutionActivity<String> {
        ExecutionActivity::new(
            "test:thread".to_owned(),
            4,
            Some("Investigate USDG vault yield".to_owned()),
            started_at,
        )
    }

    const PROGRESS: ProgressUpdateConfig = ProgressUpdateConfig {
        after: Duration::from_secs(120),
        interval: Duration::from_secs(300),
    };

    #[test]
    fn progress_waits_for_threshold_then_new_activity_and_interval() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let mut state = activity(start);
        state.push(ActivityFact::high("tool", "using websearch"));
        assert!(state.prepare_progress(at(120), PROGRESS).is_none());
        state.push(ActivityFact::high(
            "commentary",
            "I'm searching for USDG yield sources.",
        ));

        assert!(state.prepare_progress(at(119), PROGRESS).is_none());
        let (prompt, elapsed) = state.prepare_progress(at(120), PROGRESS).unwrap();
        assert_eq!(elapsed, Duration::from_secs(120));
        assert!(prompt.contains("Time spent so far: about 2 minutes"));
        assert!(prompt.contains("- commentary: I'm searching for USDG yield sources."));
        assert!(!prompt.contains("websearch"));
        state.last_progress = Some("I'm searching for USDG yield sources.".to_owned());

        assert!(state.prepare_progress(at(420), PROGRESS).is_none());
        // Tool churn alone never warrants a new progress update.
        state.push(ActivityFact::high("tool", "using prose-lint"));
        assert!(state.prepare_progress(at(720), PROGRESS).is_none());
        state.push(ActivityFact::high(
            "commentary",
            "The vault routes yield via Morpho.",
        ));
        assert!(state.prepare_progress(at(400), PROGRESS).is_none());
        let (prompt, _) = state.prepare_progress(at(420), PROGRESS).unwrap();
        assert!(!prompt.contains("prose-lint"));
        assert!(prompt.contains("Previous progress update: I'm searching for USDG yield sources."));
    }

    #[test]
    fn strips_mentions_from_status_text() {
        assert_eq!(
            strip_mentions("<!here> I asked <@U123|alice> in <#C456|ops> and @channel, cc @@bob"),
            "I asked in and channel, cc bob"
        );
        assert_eq!(
            strip_mentions("I emailed ops@example.com about <@&789> and <!subteam^S1>"),
            "I emailed ops@example.com about and"
        );
        assert_eq!(
            sanitize_summary("I'm pinging @here on the deploy"),
            Some("I'm pinging here on the deploy".to_owned())
        );
        assert_eq!(
            sanitize_progress_update("I found the bug; <!channel> @octocat should review."),
            Some("I found the bug; octocat should review.".to_owned())
        );
    }

    #[test]
    fn progress_prompt_has_no_mentions() {
        let mut state = ExecutionActivity::new(
            "test:thread".to_owned(),
            4,
            clean_goal_text("<@U123> audit billing with @alice"),
            Instant::now(),
        );
        state.push(
            activity_fact_from_value(&json!({
                "method": "item/completed",
                "params": {
                    "item": {
                        "id": "msg-1",
                        "phase": "commentary",
                        "text": "I'll ask <!here> and @bob about billing.",
                        "type": "agentMessage"
                    }
                }
            }))
            .unwrap(),
        );

        let prompt = state.progress_prompt(Duration::from_secs(180));

        assert!(prompt.contains("Session goal: audit billing with alice"));
        assert!(prompt.contains("- commentary: I'll ask and bob about billing."));
        assert!(!prompt.contains('@'));
        assert!(!prompt.contains("<!"));
    }

    #[test]
    fn sanitizes_progress_updates() {
        assert_eq!(sanitize_progress_update(" SKIP "), None);
        assert_eq!(sanitize_progress_update(&"a".repeat(501)), None);
        assert_eq!(
            sanitize_progress_update("\"I found the vault contract; now tracing its yield.\""),
            Some("I found the vault contract; now tracing its yield.".to_owned())
        );
    }

    #[test]
    fn command_tool_name_skips_directory_changes() {
        assert_eq!(
            command_tool_name("cd /work/repo && prose-lint draft.md").as_deref(),
            Some("prose-lint")
        );
        assert_eq!(command_tool_name("cd /work/repo"), None);
        assert_eq!(command_tool_name("head -n 5 out.txt"), None);
    }

    #[test]
    fn throttles_unchanged_activity() {
        let mut state = activity(Instant::now());
        let now = Instant::now();
        state.push(ActivityFact::high("tool", "using websearch"));
        assert!(state.prepare_publish(now, Duration::from_secs(8)).is_some());
        state.last_published_signature = Some(state.signature());
        assert!(
            state
                .prepare_publish(now + Duration::from_secs(9), Duration::from_secs(8))
                .is_none()
        );
    }

    #[test]
    fn skips_low_signal_only_activity() {
        let mut state = activity(Instant::now());
        let now = Instant::now();
        state.push(ActivityFact::low("command", "checking tool help"));

        assert!(state.prepare_publish(now, Duration::from_secs(8)).is_none());
    }

    #[test]
    fn prompt_includes_session_goal() {
        let mut state = activity(Instant::now());
        state.push(ActivityFact::high("tool", "using websearch"));

        let prompt = state.prompt();

        assert!(prompt.contains("Session goal: Investigate USDG vault yield"));
        assert!(prompt.contains("- tool: using websearch"));
    }

    #[test]
    fn sanitizes_useless_summaries() {
        assert_eq!(sanitize_summary("SKIP"), None);
        assert_eq!(
            sanitize_summary("I'm gathering details for the USDG info."),
            None
        );
        assert_eq!(
            sanitize_summary("I'm preparing your USDG vault update summary"),
            None
        );
        assert_eq!(
            sanitize_summary("I'm checking USDG yield sources."),
            Some("I'm checking USDG yield sources".to_owned())
        );
        assert_eq!(
            sanitize_summary("I'm checking a summary that is far too long for Slack status text"),
            None
        );
    }

    #[test]
    fn detects_redundant_summary_phrasing() {
        assert!(summaries_are_similar(
            "I'm checking USDG yield sources",
            "I'm checking USDG yield source"
        ));
        assert!(!summaries_are_similar(
            "I'm checking USDG yield sources",
            "I'm comparing vault contract events"
        ));
    }

    fn client_with_effort(effort: Option<&str>) -> ActivitySummaryClient {
        ActivitySummaryClient::new(&ActivitySummaryConfig {
            base_url: "http://localhost/v1".to_owned(),
            api_key: "key".to_owned(),
            max_facts: 10,
            max_output_tokens: 128,
            min_interval: Duration::from_secs(1),
            model: "gpt-5.4-nano".to_owned(),
            reasoning_effort: effort.map(str::to_owned),
            timeout: Duration::from_secs(5),
            progress: None,
        })
        .expect("client")
    }

    #[test]
    fn summary_request_carries_the_reasoning_effort() {
        let body = client_with_effort(Some("low")).request_body(SYSTEM_PROMPT, "prompt", 128);
        assert_eq!(body["reasoning"]["effort"], "low");
        assert_eq!(body["max_output_tokens"], 128);
    }

    /// A server that rejects an unknown field needs the parameter gone, not
    /// set to something it also does not understand.
    #[test]
    fn summary_request_omits_the_effort_when_unset() {
        let body = client_with_effort(None).request_body(SYSTEM_PROMPT, "prompt", 128);
        assert!(body.get("reasoning").is_none());
    }

    #[test]
    fn one_line_caps_output_and_normalizes_whitespace() {
        assert_eq!(one_line("  hello\n\tworld  ", 20), "hello world");
        assert_eq!(one_line("hello   ", 5), "hello");
        assert_eq!(one_line("hello   world", 5), "he...");
        let huge = "word ".repeat(50_000);
        let clipped = one_line(&huge, 20);
        assert_eq!(clipped.chars().count(), 20);
        assert!(clipped.ends_with("..."));
    }

    #[test]
    fn tool_names_are_truncated_in_facts() {
        let long_name = "t".repeat(200);
        let fact = activity_fact_from_value(&json!({
            "method": "item/started",
            "params": {
                "item": {
                    "id": "call-1",
                    "type": "mcpToolCall",
                    "tool": long_name
                }
            }
        }))
        .unwrap();
        assert!(fact.text.chars().count() <= "using ".len() + 80);
        assert!(fact.text.ends_with("..."));
    }
}
