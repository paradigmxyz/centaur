//! The input half of the blocks protocol that api-rs writes to a harness.

use base64::Engine as _;
use nanocode::backend::Prompt;
use nanocode_types_core::UserInput;
use serde_json::Value;

/// Largest non-image text attachment decoded inline into a turn prompt.
/// Larger text files (and binary files) appear as metadata so the model can
/// fetch them on demand through a connector (for example `slack.read_file` or
/// `slack.download_file`).
const MAX_INLINE_TEXT_BYTES: usize = 64 * 1024;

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

fn slack_channel_from_thread_key(thread_key: Option<&str>) -> Option<&str> {
    let mut parts = thread_key?.split(':');
    if parts.next()? != "slack" {
        return None;
    }
    let _team = parts.next().filter(|part| !part.is_empty())?;
    parts.next().filter(|part| !part.is_empty())
}

fn prompt(value: &Value, thread_key: Option<&str>) -> (Prompt, String) {
    let parts = value
        .pointer("/message/content")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let slack_channel = slack_channel_from_thread_key(thread_key);
    let mut items = Vec::new();
    let mut goal_parts = Vec::new();
    let mut has_non_text = false;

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
            Some("image") => {
                if let Some(url) = str_field(part, &["url", "image_url"]) {
                    has_non_text = true;
                    items.push(UserInput::Image {
                        image_url: url.to_owned(),
                        detail: None,
                    });
                    goal_parts.push("[image]".to_owned());
                } else {
                    let note = "[image attachment: missing url]".to_owned();
                    items.push(UserInput::Text { text: note.clone() });
                    goal_parts.push(note);
                }
            }
            Some("attachment" | "attachment_ref") => {
                push_attachment(
                    part,
                    slack_channel,
                    &mut items,
                    &mut goal_parts,
                    &mut has_non_text,
                );
            }
            Some(other) => {
                let note = format!("[{other} input omitted: not supported yet]");
                items.push(UserInput::Text { text: note.clone() });
                goal_parts.push(note);
            }
            None => {}
        }
    }

    let goal_text = {
        let joined = goal_parts.join("\n");
        if joined.trim().is_empty() {
            "continue".to_owned()
        } else {
            joined
        }
    };

    if !has_non_text {
        let joined = items
            .into_iter()
            .filter_map(|item| match item {
                UserInput::Text { text } => Some(text),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let text = if joined.trim().is_empty() {
            "continue".to_owned()
        } else {
            joined
        };
        return (Prompt::new(text), goal_text);
    }

    (Prompt::content(items), goal_text)
}

fn push_attachment(
    part: &Value,
    slack_channel: Option<&str>,
    items: &mut Vec<UserInput>,
    goal_parts: &mut Vec<String>,
    has_non_text: &mut bool,
) {
    let name = str_field(part, &["name"]);
    let mime_type = str_field(part, &["mimeType", "mime_type"]);
    let attachment_type = str_field(part, &["attachment_type"]);
    let size = part.get("size").and_then(Value::as_u64);
    let file_id = str_field(
        part,
        &["fileId", "file_id", "attachment_id", "attachmentId", "id"],
    );
    let data_base64 = str_field(part, &["dataBase64"]);
    let fetch_error = str_field(part, &["fetchError"]);

    let label = attachment_label(name, mime_type, size, file_id, slack_channel, fetch_error);

    if let (Some(mime), Some(data)) = (image_mime(mime_type, attachment_type, name), data_base64) {
        let cleaned: String = data.chars().filter(|ch| !ch.is_whitespace()).collect();
        if !cleaned.is_empty() {
            *has_non_text = true;
            items.push(UserInput::Text {
                text: label.clone(),
            });
            items.push(UserInput::Image {
                image_url: format!("data:{mime};base64,{cleaned}"),
                detail: None,
            });
            goal_parts.push(label);
            return;
        }
    }

    if let Some(data) = data_base64
        && is_text_attachment(mime_type, name)
        && let Some(decoded) = decode_small_utf8(data)
    {
        items.push(UserInput::Text {
            text: format!("{label}\n{decoded}"),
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
    slack_channel: Option<&str>,
    fetch_error: Option<&str>,
) -> String {
    let mut fields = Vec::new();
    fields.push(format!("name={}", name.unwrap_or("attachment")));
    if let Some(mime) = mime_type {
        fields.push(format!("mime={mime}"));
    }
    if let Some(bytes) = size {
        fields.push(format!("size={bytes}"));
    }
    if let Some(id) = file_id {
        fields.push(format!("file_id={id}"));
        if let Some(channel) = slack_channel {
            fields.push(format!("channel={channel}"));
        }
    }
    if let Some(error) = fetch_error {
        fields.push(format!("fetch_error={error}"));
    }
    format!("[attachment: {}]", fields.join(" "))
}

fn image_mime(
    mime_type: Option<&str>,
    attachment_type: Option<&str>,
    name: Option<&str>,
) -> Option<&'static str> {
    if let Some(mime) = mime_type {
        let base = mime.split(';').next().unwrap_or(mime).trim().to_ascii_lowercase();
        match base.as_str() {
            "image/png" => return Some("image/png"),
            "image/jpeg" | "image/jpg" => return Some("image/jpeg"),
            "image/gif" => return Some("image/gif"),
            "image/webp" => return Some("image/webp"),
            _ => {}
        }
    }
    let ext = name
        .and_then(|n| n.rsplit_once('.').map(|(_, ext)| ext.to_ascii_lowercase()))
        .unwrap_or_default();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ if attachment_type == Some("image") => Some("image/png"),
        _ => None,
    }
}

fn is_text_attachment(mime_type: Option<&str>, name: Option<&str>) -> bool {
    if let Some(mime) = mime_type {
        let base = mime.split(';').next().unwrap_or(mime).trim().to_ascii_lowercase();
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
    let Some(ext) = name.and_then(|n| n.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()))
    else {
        return false;
    };
    matches!(
        ext.as_str(),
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
}

fn decode_small_utf8(data_base64: &str) -> Option<String> {
    let cleaned: String = data_base64
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect();
    // Base64 expands 3 bytes to 4 chars; avoid decoding oversized payloads.
    if cleaned.len() > (MAX_INLINE_TEXT_BYTES * 4 / 3) + 8 {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(cleaned)
        .ok()?;
    if bytes.len() > MAX_INLINE_TEXT_BYTES {
        return None;
    }
    String::from_utf8(bytes).ok()
}

#[cfg(test)]
mod tests {
    use nanocode::backend::PromptInput;

    use super::*;

    #[test]
    fn parses_a_user_line() {
        let line = r#"{"type":"user","thread_key":"slack:T1:C1:1.2","client_user_message_id":"m1","model":"luna","reasoning":"high","message":{"role":"user","content":[{"type":"text","text":"hi"},{"type":"text","text":"there"}]},"trace_metadata":{"execution_id":"e1"}}"#;
        let Input::User(turn) = parse(line).unwrap() else {
            panic!("not a user turn");
        };
        assert_eq!(turn.thread_key.as_deref(), Some("slack:T1:C1:1.2"));
        assert_eq!(turn.request_id.as_deref(), Some("m1"));
        assert_eq!(turn.model.as_deref(), Some("luna"));
        assert_eq!(turn.reasoning.as_deref(), Some("high"));
        assert!(!turn.steer);
        assert_eq!(turn.goal_text, "hi\nthere");
        match turn.prompt.instruction {
            PromptInput::Text(text) => assert_eq!(text, "hi\nthere"),
            other => panic!("expected text prompt, got {other:?}"),
        }
    }

    #[test]
    fn falls_back_to_the_execution_id_and_marks_steers() {
        let line = r#"{"type":"user","thread_key":"t","message":{"content":[]},"trace_metadata":{"execution_id":"e1","action":"steer_active_execution"}}"#;
        let Input::User(turn) = parse(line).unwrap() else {
            panic!("not a user turn");
        };
        assert_eq!(turn.request_id.as_deref(), Some("e1"));
        assert!(turn.steer);
        assert_eq!(turn.goal_text, "continue");
        match turn.prompt.instruction {
            PromptInput::Text(text) => assert_eq!(text, "continue"),
            other => panic!("expected text prompt, got {other:?}"),
        }
    }

    #[test]
    fn passes_image_attachments_as_multimodal_user_input() {
        let line = r#"{"type":"user","thread_key":"slack:T1:C123:1.2","message":{"content":[{"type":"text","text":"what is this?"},{"type":"attachment","attachment_type":"image","name":"shot.png","mimeType":"image/png","size":4,"fileId":"F999","dataBase64":"AQIDBA=="}]}}"#;
        let Input::User(turn) = parse(line).unwrap() else {
            panic!("not a user turn");
        };
        assert_eq!(
            turn.goal_text,
            "what is this?\n[attachment: name=shot.png mime=image/png size=4 file_id=F999 channel=C123]"
        );
        let PromptInput::Content(items) = turn.prompt.instruction else {
            panic!("expected multimodal content prompt");
        };
        assert_eq!(items.len(), 3);
        assert!(matches!(&items[0], UserInput::Text { text } if text == "what is this?"));
        assert!(matches!(
            &items[1],
            UserInput::Text { text } if text == "[attachment: name=shot.png mime=image/png size=4 file_id=F999 channel=C123]"
        ));
        assert!(matches!(
            &items[2],
            UserInput::Image { image_url, detail: None } if image_url == "data:image/png;base64,AQIDBA=="
        ));
    }

    #[test]
    fn inlines_small_text_attachments_and_keeps_metadata_for_binary_files() {
        let line = r#"{"type":"user","thread_key":"slack:T1:C123:1.2","message":{"content":[{"type":"attachment","attachment_type":"file","name":"notes.txt","mimeType":"text/plain","size":5,"fileId":"F1","dataBase64":"aGVsbG8="},{"type":"attachment","attachment_type":"file","name":"book.xlsx","mimeType":"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet","size":9000,"fileId":"F2"}]}}"#;
        let Input::User(turn) = parse(line).unwrap() else {
            panic!("not a user turn");
        };
        let PromptInput::Text(text) = turn.prompt.instruction else {
            panic!("expected text prompt");
        };
        assert_eq!(
            text,
            "[attachment: name=notes.txt mime=text/plain size=5 file_id=F1 channel=C123]\nhello\n[attachment: name=book.xlsx mime=application/vnd.openxmlformats-officedocument.spreadsheetml.sheet size=9000 file_id=F2 channel=C123]"
        );
    }

    #[test]
    fn passes_image_url_parts_and_notes_unknown_parts() {
        let line = r#"{"type":"user","message":{"content":[{"type":"text","text":"look"},{"type":"image","url":"https://x"},{"type":"video"}]}}"#;
        let Input::User(turn) = parse(line).unwrap() else {
            panic!("not a user turn");
        };
        let PromptInput::Content(items) = turn.prompt.instruction else {
            panic!("expected multimodal content prompt");
        };
        assert_eq!(items.len(), 3);
        assert!(matches!(&items[0], UserInput::Text { text } if text == "look"));
        assert!(matches!(&items[1], UserInput::Image { image_url, .. } if image_url == "https://x"));
        assert!(matches!(&items[2], UserInput::Text { text } if text == "[video input omitted: not supported yet]"));
    }

    #[test]
    fn parses_interrupts_and_ignores_other_kinds() {
        assert!(matches!(
            parse(r#"{"type":"interrupt","thread_key":"t"}"#).unwrap(),
            Input::Interrupt { thread_key } if thread_key.as_deref() == Some("t")
        ));
        assert!(matches!(
            parse(r#"{"type":"attachment.chunk"}"#).unwrap(),
            Input::Ignored { kind } if kind == "attachment.chunk"
        ));
        assert!(parse("nope").is_err());
        assert!(parse("{}").is_err());
    }
}
