//! Parsing `claude -p --output-format stream-json --verbose`.
//!
//! Claude Code prints one JSON object per line as the session runs:
//!
//! ```text
//! {"type":"system","subtype":"init","model":"...",...}
//! {"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash",...}]}}
//! {"type":"user","message":{"content":[{"type":"tool_result","content":"hi",...}]}}
//! {"type":"result","subtype":"success","total_cost_usd":0.01,"structured_output":{...}}
//! ```
//!
//! We turn each line into zero or more `Entry` values: the flattened,
//! display-ready form the TUI renders.

use serde::Deserialize;
use serde_json::Value;

/// One displayable item in a run's transcript.
#[derive(Clone, Debug)]
pub enum Entry {
    Init {
        model: String,
    },
    Text(String),
    Thinking(String),
    /// `summary` is a one-line description of the input (the command, the
    /// file path...); `detail` the full input, shown when expanded.
    ToolUse {
        name: String,
        summary: String,
        detail: String,
    },
    ToolResult {
        text: String,
        is_error: bool,
    },
    /// Text the harness injected as a "user" turn.
    Note(String),
    Finished {
        turns: Option<u32>,
        cost: Option<f64>,
        is_error: bool,
    },
    Stderr(String),
    /// A line we couldn't parse; shown as-is rather than dropped.
    Raw(String),
}

// ---- Wire format ----------------------------------------------------------
//
// `#[serde(tag = "type")]` makes this an *internally tagged* enum: serde
// reads the "type" field to choose the variant, then fills that variant's
// fields from the same object. `#[serde(other)]` catches every type we don't
// model (rate_limit_event, ...), so new event types never break parsing.

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Line {
    System {
        subtype: String,
        #[serde(default)]
        model: Option<String>,
    },
    Assistant {
        message: Message,
    },
    User {
        message: Message,
    },
    Result(ResultEvent),
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct Message {
    content: Content,
}

/// `#[serde(untagged)]`: no tag field, so serde tries each variant in order.
/// A message's content is either a plain string or a list of blocks.
#[derive(Deserialize)]
#[serde(untagged)]
enum Content {
    Text(String),
    Blocks(Vec<Block>),
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Block {
    Text {
        text: String,
    },
    Thinking {
        #[serde(default)]
        thinking: String,
    },
    ToolUse {
        name: String,
        input: Value,
    },
    ToolResult {
        #[serde(default)]
        content: Value,
        #[serde(default)]
        is_error: Option<bool>,
    },
    #[serde(other)]
    Other,
}

/// The final line of a session. `pub` because the runner needs the cost and
/// the structured verdict from it.
#[derive(Clone, Debug, Deserialize)]
pub struct ResultEvent {
    #[serde(default)]
    pub is_error: bool,
    pub total_cost_usd: Option<f64>,
    pub num_turns: Option<u32>,
    /// What `--json-schema` asked for, already parsed.
    pub structured_output: Option<Value>,
}

/// Parse one stdout line. Returns the entries to show and, for the final
/// line, the result event.
pub fn parse_line(line: &str) -> (Vec<Entry>, Option<ResultEvent>) {
    let line = line.trim();
    if line.is_empty() {
        return (vec![], None);
    }
    let Ok(parsed) = serde_json::from_str::<Line>(line) else {
        return (vec![Entry::Raw(line.to_string())], None);
    };
    match parsed {
        Line::System { subtype, model } if subtype == "init" => (
            vec![Entry::Init {
                model: model.unwrap_or_default(),
            }],
            None,
        ),
        Line::Assistant { message } => (blocks(message, false), None),
        Line::User { message } => (blocks(message, true), None),
        Line::Result(result) => (
            vec![Entry::Finished {
                turns: result.num_turns,
                cost: result.total_cost_usd,
                is_error: result.is_error,
            }],
            Some(result),
        ),
        Line::System { .. } | Line::Other => (vec![], None),
    }
}

fn blocks(message: Message, from_user: bool) -> Vec<Entry> {
    let text_entry = |text: String| {
        if from_user {
            Entry::Note(text)
        } else {
            Entry::Text(text)
        }
    };
    match message.content {
        Content::Text(text) => vec![text_entry(text)],
        Content::Blocks(blocks) => blocks
            .into_iter()
            .filter_map(|block| match block {
                Block::Text { text } if !text.trim().is_empty() => Some(text_entry(text)),
                Block::Thinking { thinking } if !thinking.trim().is_empty() => {
                    Some(Entry::Thinking(thinking))
                }
                Block::ToolUse { name, input } => Some(Entry::ToolUse {
                    summary: summarize_input(&input),
                    detail: serde_json::to_string_pretty(&input).unwrap_or_default(),
                    name,
                }),
                Block::ToolResult { content, is_error } => Some(Entry::ToolResult {
                    text: result_text(&content),
                    is_error: is_error.unwrap_or(false),
                }),
                _ => None,
            })
            .collect(),
    }
}

/// Pick the most telling field of a tool's input for its one-line summary.
fn summarize_input(input: &Value) -> String {
    const KEYS: [&str; 8] = [
        "command",
        "file_path",
        "path",
        "pattern",
        "url",
        "query",
        "description",
        "prompt",
    ];
    KEYS.iter()
        .find_map(|key| input.get(key).and_then(Value::as_str))
        .map(|s| s.lines().next().unwrap_or("").to_string())
        .unwrap_or_else(|| {
            let compact = input.to_string();
            compact.chars().take(120).collect()
        })
}

/// A tool result's content is a string, or a list of `{"type":"text",...}`
/// blocks (plus images, which we can't show).
fn result_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .map(|item| match item.get("text").and_then(Value::as_str) {
                Some(text) => text.to_string(),
                None => "[non-text content]".to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Trimmed from a real `claude -p --output-format stream-json` session.
    const SAMPLE: &str = r#"{"type":"system","subtype":"init","cwd":"/tmp","model":"claude-haiku-5-5","tools":["Bash"]}
{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"echo hi","description":"Print hi"}}]}}
{"type":"rate_limit_event","rate_limit_info":{"status":"allowed"}}
{"type":"user","message":{"role":"user","content":[{"tool_use_id":"t1","type":"tool_result","content":"hi","is_error":false}]}}
{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Done."}]}}
{"type":"result","subtype":"success","is_error":false,"num_turns":4,"total_cost_usd":0.0066,"structured_output":{"outcome":"done"}}"#;

    #[test]
    fn parses_a_session() {
        let mut entries = vec![];
        let mut result = None;
        for line in SAMPLE.lines() {
            let (e, r) = parse_line(line);
            entries.extend(e);
            result = r.or(result);
        }
        assert!(matches!(&entries[0], Entry::Init { model } if model == "claude-haiku-5-5"));
        assert!(
            matches!(&entries[1], Entry::ToolUse { name, summary, .. } if name == "Bash" && summary == "echo hi")
        );
        assert!(matches!(&entries[2], Entry::ToolResult { text, is_error: false } if text == "hi"));
        assert!(matches!(&entries[3], Entry::Text(t) if t == "Done."));
        assert!(matches!(
            &entries[4],
            Entry::Finished { turns: Some(4), .. }
        ));
        assert_eq!(entries.len(), 5, "rate_limit_event should be ignored");

        let result = result.unwrap();
        assert_eq!(result.structured_output.unwrap()["outcome"], "done");
    }

    #[test]
    fn garbage_is_kept_raw() {
        let (entries, result) = parse_line("not json");
        assert!(matches!(&entries[0], Entry::Raw(s) if s == "not json"));
        assert!(result.is_none());
    }
}
