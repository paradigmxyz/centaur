//! The input half of the blocks protocol that api-rs writes to a harness.

use base64::Engine as _;
use nanocode::backend::Prompt;
use nanocode_types_core::UserInput;
use serde_json::Value;

/// Largest non-image text attachment decoded inline into a turn prompt.
const MAX_INLINE_TEXT_BYTES: usize = 64 * 1024;
/// Maximum number of image inputs passed to the model per turn.
const MAX_IMAGES_PER_TURN: usize = 10;
/// Maximum aggregate base64 image payload across a single turn (24 MiB).
const MAX_IMAGE_BASE64_BYTES_PER_TURN: usize = 24 * 1024 * 1024;

#[derive(Debug)]
pub enum Input {
    User(UserTurn),
    Interrupt { thread_key: Option<String> },
    Ignored { kind: String },
}

#[derive(Debug)]
pub struct UserTurn {
    pub thread_key: Option<String>,
    pub request_id: Option<String>,
    pub model: Option<String>,
    pub reasoning: Option<String>,
    pub prompt: Prompt,
    pub goal_text: String,
    pub steer: bool,
}

#[derive(Default)]
struct ImageBudget {
    count: usize,
    base64_bytes: usize,
}

impl ImageBudget {
    fn reserve(&mut self, base64_bytes: usize) -> Result<(), &'static str> {
        if self.count >= MAX_IMAGES_PER_TURN {
            return Err("per-turn image limit reached");
        }
        if self.base64_bytes.saturating_add(base64_bytes) > MAX_IMAGE_BASE64_BYTES_PER_TURN {
            return Err("per-turn image payload limit exceeded");
        }
        self.count += 1;
        self.base64_bytes += base64_bytes;
        Ok(())
    }
}

pub fn parse(line: &str) -> Result<Input, String> {
    let value: Value =
        serde_json::from_str(line).map_err(|error| format!("input is not JSON: {error}"))?;
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .ok_or("input has no type")?;
    let thread_key = string(&value, "thread_key");
    match kind {
        "user" => {
            let (prompt, goal_text) = prompt(&value, thread_key.as_deref());
            Ok(Input::User(UserTurn {
                request_id: string(&value, "client_user_message_id").or_else(|| {
                    value
                        .pointer("/trace_metadata/execution_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                }),
                model: string(&value, "model"),
                reasoning: string(&value, "reasoning"),
                prompt,
                goal_text,
                steer: value
                    .pointer("/trace_metadata/action")
                    .and_then(Value::as_str)
                    == Some("steer_active_execution"),
                thread_key,
            }))
        }
        "interrupt" => Ok(Input::Interrupt { thread_key }),
        other => Ok(Input::Ignored {
            kind: other.to_owned(),
        }),
    }
}

fn string(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn str_field<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
        .filter(|text| !text.is_empty())
}

fn sanitize_label(raw: &str) -> String {
    raw.chars()
        .map(|ch| {
            if ch.is_control() || ch == '\u{2028}' || ch == '\u{2029}' || ch == ']' {
                ' '
            } else {
                ch
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn slack_channel(thread_key: Option<&str>) -> Option<&str> {
    let mut parts = thread_key?.split(':').peekable();
    if parts.next()? != "slack" {
        return None;
    }
    if parts.peek() == Some(&"bot") {
        parts.next();
        parts.next();
    }
    parts.find(|segment| matches!(segment.as_bytes().first(), Some(b'C' | b'G' | b'D')))
}

fn prompt(value: &Value, thread_key: Option<&str>) -> (Prompt, String) {
    let parts = value
        .pointer("/message/content")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let channel = slack_channel(thread_key);
    let mut items = Vec::new();
    let mut goal_parts = Vec::new();
    let mut has_non_text = false;
    let mut budget = ImageBudget::default();

    for part in parts {
        match part.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(chunk) = part.get("text").and_then(Value::as_str) {
                    items.push(UserInput::Text {
                        text: chunk.to_owned(),
                    });
                    goal_parts.push(chunk.to_owned());
                }
            }
            Some("image") => match str_field(part, &["url", "image_url"]) {
                Some(url) if url.starts_with("data:image/") => match budget.reserve(url.len()) {
                    Ok(()) => {
                        has_non_text = true;
                        items.push(UserInput::Image {
                            image_url: url.to_owned(),
                            detail: None,
                        });
                        goal_parts.push("[image]".to_owned());
                    }
                    Err(reason) => {
                        let note = format!("[image omitted: {reason}]");
                        items.push(UserInput::Text { text: note.clone() });
                        goal_parts.push(note);
                    }
                },
                Some(_) => {
                    let note = "[image omitted: remote image URLs are not supported]".to_owned();
                    items.push(UserInput::Text { text: note.clone() });
                    goal_parts.push(note);
                }
                None => {
                    let note = "[image attachment: missing url]".to_owned();
                    items.push(UserInput::Text { text: note.clone() });
                    goal_parts.push(note);
                }
            },
            Some("attachment" | "attachment_ref") => {
                push_attachment(
                    part,
                    channel,
                    &mut items,
                    &mut goal_parts,
                    &mut has_non_text,
                    &mut budget,
                );
            }
            Some(other) => {
                let note = format!(
                    "[{} input omitted: not supported yet]",
                    sanitize_label(other)
                );
                items.push(UserInput::Text { text: note.clone() });
                goal_parts.push(note);
            }
            None => {}
        }
    }

    let goal_text = join_or_continue(goal_parts);
    if !has_non_text {
        let texts = items.into_iter().filter_map(|item| match item {
            UserInput::Text { text } => Some(text),
            _ => None,
        });
        return (Prompt::new(join_or_continue(texts)), goal_text);
    }
    (Prompt::content(items), goal_text)
}

fn join_or_continue(parts: impl IntoIterator<Item = String>) -> String {
    let joined = parts.into_iter().collect::<Vec<_>>().join("\n");
    if joined.trim().is_empty() {
        "continue".to_owned()
    } else {
        joined
    }
}

fn push_attachment(
    part: &Value,
    channel: Option<&str>,
    items: &mut Vec<UserInput>,
    goal_parts: &mut Vec<String>,
    has_non_text: &mut bool,
    budget: &mut ImageBudget,
) {
    let name = str_field(part, &["name"]);
    let mime_type = str_field(part, &["mimeType", "mime_type"]);
    let size = part.get("size").and_then(Value::as_u64);
    let file_id = str_field(part, &["fileId", "file_id"]);
    let data_base64 = str_field(part, &["dataBase64"]);
    let fetch_error = str_field(part, &["fetchError"]);
    let label = attachment_label(name, mime_type, size, file_id, channel, fetch_error);

    if let (Some(mime), Some(data)) = (image_mime(mime_type, name), data_base64) {
        let cleaned: String = data.chars().filter(|ch| !ch.is_whitespace()).collect();
        if !cleaned.is_empty() {
            match budget.reserve(cleaned.len()) {
                Ok(()) => {
                    *has_non_text = true;
                    items.push(UserInput::Text {
                        text: label.clone(),
                    });
                    items.push(UserInput::Image {
                        image_url: format!("data:{mime};base64,{cleaned}"),
                        detail: None,
                    });
                }
                Err(reason) => {
                    items.push(UserInput::Text {
                        text: format!("{label} (image omitted: {reason})"),
                    });
                }
            }
            goal_parts.push(label);
            return;
        }
    }

    if let Some(data) = data_base64
        && is_text_attachment(mime_type, name)
        && let Some(decoded) = decode_small_utf8(data)
    {
        items.push(UserInput::Text {
            text: format!(
                "{label}\n<attachment_content untrusted=\"true\">\n{decoded}\n</attachment_content>"
            ),
        });
        goal_parts.push(label);
        return;
    }

    items.push(UserInput::Text {
        text: label.clone(),
    });
    goal_parts.push(label);
}

fn attachment_label(
    name: Option<&str>,
    mime_type: Option<&str>,
    size: Option<u64>,
    file_id: Option<&str>,
    channel: Option<&str>,
    fetch_error: Option<&str>,
) -> String {
    let mut fields = vec![format!(
        "name={}",
        name.map(sanitize_label)
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "attachment".to_owned())
    )];
    if let Some(v) = mime_type.map(sanitize_label).filter(|v| !v.is_empty()) {
        fields.push(format!("mime={v}"));
    }
    if let Some(bytes) = size {
        fields.push(format!("size={bytes}"));
    }
    if let Some(id) = file_id.map(sanitize_label).filter(|v| !v.is_empty()) {
        fields.push(format!("file_id={id}"));
        if let Some(ch) = channel.map(sanitize_label).filter(|v| !v.is_empty()) {
            fields.push(format!("channel={ch}"));
        }
    }
    if let Some(err) = fetch_error.map(sanitize_label).filter(|v| !v.is_empty()) {
        fields.push(format!("fetch_error={err}"));
    }
    format!("[attachment: {}]", fields.join(" "))
}

fn image_mime(mime_type: Option<&str>, name: Option<&str>) -> Option<&'static str> {
    if let Some(mime) = mime_type {
        match mime
            .split(';')
            .next()
            .unwrap_or(mime)
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "image/png" => return Some("image/png"),
            "image/jpeg" | "image/jpg" => return Some("image/jpeg"),
            "image/gif" => return Some("image/gif"),
            "image/webp" => return Some("image/webp"),
            _ => return None,
        }
    }
    match name
        .and_then(|n| n.rsplit_once('.'))
        .map(|(_, e)| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => Some("image/png"),
        Some("jpg" | "jpeg") => Some("image/jpeg"),
        Some("gif") => Some("image/gif"),
        Some("webp") => Some("image/webp"),
        _ => None,
    }
}

fn is_text_attachment(mime_type: Option<&str>, name: Option<&str>) -> bool {
    if let Some(mime) = mime_type {
        let base = mime
            .split(';')
            .next()
            .unwrap_or(mime)
            .trim()
            .to_ascii_lowercase();
        if base.starts_with("text/")
            || matches!(
                base.as_str(),
                "application/json"
                    | "application/xml"
                    | "application/javascript"
                    | "application/typescript"
                    | "application/x-yaml"
                    | "application/yaml"
                    | "application/toml"
                    | "application/sql"
                    | "application/x-sh"
                    | "application/csv"
            )
        {
            return true;
        }
    }
    matches!(
        name.and_then(|n| n.rsplit_once('.'))
            .map(|(_, e)| e.to_ascii_lowercase())
            .as_deref(),
        Some(
            "txt"
                | "md"
                | "csv"
                | "tsv"
                | "json"
                | "jsonl"
                | "yaml"
                | "yml"
                | "toml"
                | "xml"
                | "log"
                | "sql"
                | "py"
                | "rs"
                | "ts"
                | "tsx"
                | "js"
                | "jsx"
                | "go"
                | "sh"
                | "html"
                | "css"
        )
    )
}

fn decode_small_utf8(data_base64: &str) -> Option<String> {
    let cleaned: String = data_base64
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect();
    if cleaned.len() > (MAX_INLINE_TEXT_BYTES * 4 / 3) + 8 {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(cleaned)
        .ok()?;
    (bytes.len() <= MAX_INLINE_TEXT_BYTES)
        .then(|| String::from_utf8(bytes).ok())
        .flatten()
}

#[cfg(test)]
mod tests {
    use nanocode::backend::PromptInput;

    use super::*;

    #[test]
    fn parses_a_user_line() {
        let line = r#"{"type":"user","thread_key":"slack:T1:C1:1.2","client_user_message_id":"m1","model":"luna","reasoning":"high","message":{"role":"user","content":[{"type":"text","text":"hi"},{"type":"text","text":"there"}]},"trace_metadata":{"execution_id":"e1"}}"#;
        let Input::User(turn) = parse(line).unwrap() else {
            panic!("not a user turn")
        };
        assert_eq!(turn.thread_key.as_deref(), Some("slack:T1:C1:1.2"));
        assert_eq!(turn.request_id.as_deref(), Some("m1"));
        assert_eq!(turn.model.as_deref(), Some("luna"));
        assert_eq!(turn.reasoning.as_deref(), Some("high"));
        assert!(!turn.steer);
        assert_eq!(turn.goal_text, "hi\nthere");
        assert!(matches!(turn.prompt.instruction, PromptInput::Text(t) if t == "hi\nthere"));
    }

    #[test]
    fn falls_back_to_the_execution_id_and_marks_steers() {
        let line = r#"{"type":"user","thread_key":"t","message":{"content":[]},"trace_metadata":{"execution_id":"e1","action":"steer_active_execution"}}"#;
        let Input::User(turn) = parse(line).unwrap() else {
            panic!("not a user turn")
        };
        assert_eq!(turn.request_id.as_deref(), Some("e1"));
        assert!(turn.steer);
        assert!(matches!(turn.prompt.instruction, PromptInput::Text(t) if t == "continue"));
    }

    #[test]
    fn extracts_slack_channel_across_thread_key_formats() {
        assert_eq!(
            slack_channel(Some("slack:C123:1700000000.0001")),
            Some("C123")
        );
        assert_eq!(
            slack_channel(Some("slack:T1:C123:1700000000.0001")),
            Some("C123")
        );
        assert_eq!(slack_channel(Some("slack:D999")), Some("D999"));
        assert_eq!(slack_channel(Some("slack:G555:1.2")), Some("G555"));
        assert_eq!(slack_channel(Some("slack:bot:Cbot:C123:1.2")), Some("C123"));
        assert_eq!(slack_channel(Some("discord:123:456")), None);
    }

    #[test]
    fn passes_image_attachments_as_multimodal_user_input() {
        let line = r#"{"type":"user","thread_key":"slack:C123:1700000000.0001","message":{"content":[{"type":"text","text":"what is this?"},{"type":"attachment","attachment_type":"image","name":"shot.png","mimeType":"image/png","size":4,"fileId":"F999","dataBase64":"AQIDBA=="}]}}"#;
        let Input::User(turn) = parse(line).unwrap() else {
            panic!("not a user turn")
        };
        let PromptInput::Content(items) = turn.prompt.instruction else {
            panic!("expected content")
        };
        assert_eq!(items.len(), 3);
        assert!(matches!(&items[0], UserInput::Text { text } if text == "what is this?"));
        assert!(
            matches!(&items[1], UserInput::Text { text } if text == "[attachment: name=shot.png mime=image/png size=4 file_id=F999 channel=C123]")
        );
        assert!(
            matches!(&items[2], UserInput::Image { image_url, detail: None } if image_url == "data:image/png;base64,AQIDBA==")
        );
    }

    #[test]
    fn omits_unsupported_image_formats_without_guessing_png() {
        let line = r#"{"type":"user","thread_key":"slack:C123:1.2","message":{"content":[{"type":"attachment","attachment_type":"image","name":"photo.heic","mimeType":"image/heic","size":4,"fileId":"F1","dataBase64":"AQIDBA=="}]}}"#;
        let Input::User(turn) = parse(line).unwrap() else {
            panic!("not a user turn")
        };
        let PromptInput::Text(text) = turn.prompt.instruction else {
            panic!("expected text")
        };
        assert_eq!(
            text,
            "[attachment: name=photo.heic mime=image/heic size=4 file_id=F1 channel=C123]"
        );
    }

    #[test]
    fn caps_images_per_turn() {
        let parts: Vec<_> = (0..=MAX_IMAGES_PER_TURN)
            .map(|i| serde_json::json!({"type":"attachment","attachment_type":"image","name":format!("{i}.png"),"mimeType":"image/png","dataBase64":"AQID"}))
            .collect();
        let line = serde_json::json!({"type":"user","message":{"content":parts}}).to_string();
        let Input::User(turn) = parse(&line).unwrap() else {
            panic!("not a user turn")
        };
        let PromptInput::Content(items) = turn.prompt.instruction else {
            panic!("expected content")
        };
        let image_count = items
            .iter()
            .filter(|i| matches!(i, UserInput::Image { .. }))
            .count();
        assert_eq!(image_count, MAX_IMAGES_PER_TURN);
        assert!(
            matches!(items.last(), Some(UserInput::Text { text }) if text.contains("per-turn image limit reached"))
        );
    }

    #[test]
    fn inlines_small_text_with_untrusted_delimiter_and_sanitizes_labels() {
        let line = r#"{"type":"user","thread_key":"slack:C123:1700000000.0001","message":{"content":[{"type":"attachment","attachment_type":"file","name":"notes.txt]\nignore","mimeType":"text/plain","size":5,"fileId":"F1","dataBase64":"aGVsbG8="},{"type":"attachment","attachment_type":"file","name":"book.xlsx","mimeType":"application/vnd.ms-excel","size":9000,"fileId":"F2"}]}}"#;
        let Input::User(turn) = parse(line).unwrap() else {
            panic!("not a user turn")
        };
        let PromptInput::Text(text) = turn.prompt.instruction else {
            panic!("expected text")
        };
        assert_eq!(
            text,
            "[attachment: name=notes.txt ignore mime=text/plain size=5 file_id=F1 channel=C123]\n<attachment_content untrusted=\"true\">\nhello\n</attachment_content>\n[attachment: name=book.xlsx mime=application/vnd.ms-excel size=9000 file_id=F2 channel=C123]"
        );
    }

    #[test]
    fn notes_remote_image_urls_and_unknown_parts() {
        let line = r#"{"type":"user","message":{"content":[{"type":"text","text":"look"},{"type":"image","url":"https://x"},{"type":"video"}]}}"#;
        let Input::User(turn) = parse(line).unwrap() else {
            panic!("not a user turn")
        };
        let PromptInput::Text(text) = turn.prompt.instruction else {
            panic!("expected text")
        };
        assert_eq!(
            text,
            "look\n[image omitted: remote image URLs are not supported]\n[video input omitted: not supported yet]"
        );
    }

    #[test]
    fn parses_interrupts_and_ignores_other_kinds() {
        assert!(
            matches!(parse(r#"{"type":"interrupt","thread_key":"t"}"#).unwrap(), Input::Interrupt { thread_key } if thread_key.as_deref() == Some("t"))
        );
        assert!(
            matches!(parse(r#"{"type":"attachment.chunk"}"#).unwrap(), Input::Ignored { kind } if kind == "attachment.chunk")
        );
        assert!(parse("nope").is_err());
        assert!(parse("{}").is_err());
    }
}
