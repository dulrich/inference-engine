//! Turn-input text: the transcript and current-turn rendering codex receives.

use crate::protocol;
use crate::request::*;
use serde_json::{json, Value};

// ------------------------------------------------------------- turn input ----

/// Whether the turn renders a transcript: a new thread opening mid-conversation.
pub fn renders_transcript(mode: Mode, msgs: &[Message]) -> bool {
    mode.is_new_thread() && msgs.iter().any(|m| m.role() == Some("assistant"))
}

/// A label value as text: a string as-is, a missing or `null` value as `?`.
fn or_q(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "?".into(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

fn render_block(b: &ContentBlock, prior: bool) -> String {
    match b {
        ContentBlock::Text(t) => t.text.clone(),
        ContentBlock::ToolUse(t) => {
            let input = t
                .input
                .as_ref()
                .filter(|v| !v.is_null())
                .cloned()
                .unwrap_or_else(|| json!({}));
            format!(
                "[tool_use {} id={}] {input}",
                or_q(t.name.as_ref()),
                or_q(t.id.as_ref()),
            )
        }
        ContentBlock::ToolResult(t) => {
            let err = if t.is_error() { " is_error" } else { "" };
            let mut body = t.text();
            if prior {
                for b in t.content.as_ref().map(Content::blocks).unwrap_or_default() {
                    if let ContentBlock::Image(i) = b {
                        if !body.is_empty() {
                            body.push('\n');
                        }
                        body.push_str(&i.source.placeholder());
                    }
                }
            }
            format!(
                "[tool_result id={}{err}]\n{body}",
                or_q(t.tool_use_id.as_ref()),
            )
        }
        ContentBlock::Image(i) if prior => i.source.placeholder(),
        ContentBlock::Image(_) | ContentBlock::Other(_) => String::new(),
    }
}

/// A resolved image source: the URL codex receives and what the placeholder shows.
fn render_blocks(m: Option<&Message>, prior: bool) -> String {
    m.map(Message::blocks)
        .unwrap_or_default()
        .iter()
        .map(|b| render_block(b, prior))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn chars(s: &str) -> usize {
    s.chars().count()
}

/// Upper bound on [`render_transcript`] output, in chars (conservative against codex's
/// 1 MiB limit), wrapper and elision marker included.
pub const TRANSCRIPT_MAX_CHARS: usize = 240_000;

/// The elision line that opens `<prior-conversation>` when earlier messages were dropped.
pub fn elision_marker(omitted: usize) -> String {
    format!("[{omitted} earlier message(s) omitted: transcript capped at {TRANSCRIPT_MAX_CHARS} characters]")
}

/// The conversation, role-labeled, bounded by
/// [`TRANSCRIPT_MAX_CHARS`] chars. Under budget the output is the whole
/// transcript, unchanged. Over budget the wrapper, the elision marker and the final message
/// are reserved first, then prior messages are admitted newest-first into what remains (so
/// they drop oldest-first and keep their order), and the marker states how many were omitted.
/// The final message is never cut: if it alone exceeds the budget, every prior message is
/// elided and the overflow error mapping covers codex's rejection.
pub fn render_transcript(msgs: &[Message]) -> String {
    let prior: Vec<String> = msgs
        .iter()
        .take(msgs.len().saturating_sub(1))
        .map(|m| {
            format!(
                "### {}\n{}",
                m.role().unwrap_or("undefined"),
                render_blocks(Some(m), true)
            )
        })
        .collect();
    let fin = render_blocks(msgs.last(), false);
    let wrap = |body: &str| {
        format!(
            "<prior-conversation>\nThis thread was (re)started mid-conversation. The transcript so far:\n\n{body}\n</prior-conversation>\n\n{fin}"
        )
    };
    let full = wrap(&prior.join("\n\n"));
    if chars(&full) <= TRANSCRIPT_MAX_CHARS {
        return full;
    }
    // framing + final + the widest marker this request could need
    let reserved = chars(&wrap("")) + chars(&elision_marker(prior.len()));
    let mut room = TRANSCRIPT_MAX_CHARS.saturating_sub(reserved);
    let mut keep = 0;
    for p in prior.iter().rev() {
        let cost = chars(p) + 2; // "\n\n" separator
        if cost > room {
            break;
        }
        room -= cost;
        keep += 1;
    }
    let mut body = vec![elision_marker(prior.len() - keep)];
    body.extend(prior[prior.len() - keep..].iter().cloned());
    wrap(&body.join("\n\n"))
}

/// The text one turn carries.
pub fn turn_input_text(mode: Mode, msgs: &[Message]) -> String {
    let text = if renders_transcript(mode, msgs) {
        render_transcript(msgs)
    } else if mode.is_new_thread() {
        msgs.iter()
            .filter(|m| m.role() == Some("user"))
            .map(|m| protocol::text_of(m.content.as_ref()))
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    } else {
        let last = msgs.last();
        let t = protocol::text_of(last.and_then(|l| l.content.as_ref()));
        if t.trim().is_empty() {
            last.map(Message::blocks)
                .unwrap_or_default()
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolResult(t) => Some(t.text()),
                    _ => None,
                })
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n")
        } else {
            t
        }
    };
    if text.trim().is_empty() {
        "(empty user message)".into()
    } else {
        text
    }
}
