//! The `claude-local` native-messages leg.
//!
//! Invoked only for `claude-local`-style providers (`localLeg: "native-messages"`) on
//! Anthropic-Messages ingress: `/v1/messages` and `/v1/messages/count_tokens`
//! (`ctx.route` tells them apart). Chat-completions ingress to the same provider never calls it.

use crate::config::{EffortKwargs, MaxOutputTokens, Provider};
use crate::relay::{ByteStream, Route};
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{json, Map, Value};
use std::sync::Arc;
use std::time::Duration;

/// Everything the leg may read about the request. Owned, so stream layers can keep it.
#[derive(Clone, Debug)]
pub struct LocalLegContext {
    /// The resolved provider; `effort_kwargs` / `max_output_tokens` are its typed config maps.
    pub provider: Arc<Provider>,
    /// The resolved bare upstream model id (already written into the body's `model`).
    pub model: String,
    pub route: Route,
    /// The client body's `stream == true`.
    pub streaming: bool,
}

/// The exact keepalive frame 0002 emits (`preStartSafeAnthropicPingFrame`).
pub const PING_FRAME: &[u8] = b"event: ping\ndata: {\"type\":\"ping\"}\n\n";
/// Byte silence after which a ping is injected (0002's interval).
pub const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);

/// The upstream body to send, given the client body with `model` already rewritten:
/// system-message merge, effort map (0007 + 0009) and, on `/v1/messages` only, the
/// max-tokens clamp (0010). `count_tokens` gets the merge and the effort map so it counts the
/// same render the turn sends.
pub fn transform_body(body: Value, ctx: &LocalLegContext) -> Value {
    transform_body_with(body, ctx, None).0
}

/// `transform_body` with an optional label effort (plan `inference-console-serving-views`
/// WP-3): `Some(level)` is the authoritative requested level, replacing the 0007/0009 derivation
/// (so a client `thinking: disabled` or `output_config.effort` never wins), and its row wins over
/// caller `chat_template_kwargs`. Returns the level whose row was actually merged (the level, or
/// `high` for `xhigh`/`max`), `None` when no row applied: telemetry's `effortDelivered`.
pub fn transform_body_with(
    mut body: Value,
    ctx: &LocalLegContext,
    forced: Option<&str>,
) -> (Value, Option<&'static str>) {
    if !body.is_object() {
        return (body, None);
    }
    merge_system_messages(&mut body);
    if ctx.provider.native_effort.contains(&ctx.model) {
        let delivered =
            apply_native_effort(&mut body, &ctx.provider.effort_kwargs, &ctx.model, forced);
        if ctx.route == Route::Messages {
            apply_max_tokens_clamp(&mut body, &ctx.provider.max_output_tokens, &ctx.model);
        }
        return (body, forced.and(delivered));
    }
    let delivered = match forced {
        None => {
            apply_effort_kwargs(&mut body, &ctx.provider.effort_kwargs, &ctx.model);
            None
        }
        Some(level) => {
            apply_label_effort(&mut body, &ctx.provider.effort_kwargs, &ctx.model, level)
        }
    };
    strip_output_config_effort(&mut body);
    if ctx.route == Route::Messages {
        apply_max_tokens_clamp(&mut body, &ctx.provider.max_output_tokens, &ctx.model);
    }
    (body, delivered)
}

/// Wraps the (telemetry-tapped) successful upstream body. The gateway always holds the client
/// response until the upstream head arrives, so upstream error statuses keep the normal 0003
/// verbatim relay; on streaming `/v1/messages` pings start once the head arrives and repeat on
/// every 15 s of silence. Everything else passes through unchanged.
pub fn wrap_stream(upstream: ByteStream, ctx: &LocalLegContext) -> ByteStream {
    if ctx.route != Route::Messages || !ctx.streaming {
        return upstream;
    }
    keepalive(upstream, KEEPALIVE_INTERVAL)
}

/// Injects `PING_FRAME` after every `interval` of byte silence, until the upstream ends.
/// Upstream bytes pass through unchanged and in order.
pub fn keepalive(upstream: ByteStream, interval: Duration) -> ByteStream {
    Box::pin(futures_util::stream::unfold(
        Some(upstream),
        move |state| async move {
            let mut inner = state?;
            let sleep = tokio::time::sleep(interval);
            tokio::pin!(sleep);
            tokio::select! {
                item = inner.next() => item.map(|i| (i, Some(inner))),
                _ = &mut sleep => Some((Ok(Bytes::from_static(PING_FRAME)), Some(inner))),
            }
        },
    ))
}

// ---- context overflow -> prompt-too-long (named exception to 0003) ----------------------

/// llama-server's overflow error `type` (`server-task.cpp`); the only thing ever matched on.
const OVERFLOW_TYPE: &str = "exceed_context_size_error";

/// A recognised llama context overflow: the Claude Code shape and the original upstream text.
#[derive(Debug, PartialEq)]
pub struct Overflow {
    /// `prompt is too long: N tokens > M maximum` (N >= M+1), or, when the error carries no
    /// counts, `prompt is too long: <original message>`.
    pub message: String,
    /// The upstream error message, kept for the telemetry request row.
    pub upstream: String,
}

impl Overflow {
    /// The Anthropic-shape error body (`invalid_request_error`).
    pub fn body(&self) -> Value {
        json!({"type": "error", "error": {"type": "invalid_request_error", "message": self.message}})
    }
}

/// The number written right after `marker` in `text` (`request (240018 tokens)`).
fn number_after(text: &str, marker: &str) -> Option<u64> {
    let rest = &text[text.find(marker)? + marker.len()..];
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

/// Classify one error object by its `type` field alone. N and M come from the structured
/// `n_prompt_tokens`/`n_ctx` when present, else from the message; N is floored at M+1 because
/// llama rejects at equality. With no usable counts the message is kept behind the prefix.
pub fn overflow_from_error(obj: &Value) -> Option<Overflow> {
    if obj.get("type").and_then(Value::as_str) != Some(OVERFLOW_TYPE) {
        return None;
    }
    let text = obj
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let n = obj
        .get("n_prompt_tokens")
        .and_then(Value::as_u64)
        .or_else(|| number_after(text, "request ("));
    let m = obj
        .get("n_ctx")
        .and_then(Value::as_u64)
        .or_else(|| number_after(text, "context size ("));
    let message = match (n, m) {
        (n, Some(m)) => {
            let n = n.unwrap_or(0).max(m.saturating_add(1));
            format!("prompt is too long: {n} tokens > {m} maximum")
        }
        _ => format!("prompt is too long: {text}"),
    };
    Some(Overflow {
        message,
        upstream: text.to_string(),
    })
}

/// A whole upstream body: the error object sits at `error`.
pub fn overflow_from_body(raw: &[u8]) -> Option<Overflow> {
    let v: Value = serde_json::from_slice(raw).ok()?;
    overflow_from_error(v.get("error")?)
}

/// One SSE frame (up to and including its blank line): `event: error` with the error object
/// itself as the `data:` payload. Returns the overflow and the Claude Code replacement frame.
pub fn overflow_from_frame(frame: &[u8]) -> Option<(Overflow, Vec<u8>)> {
    let text = std::str::from_utf8(frame).ok()?;
    let mut lines = text.split('\n');
    if lines.next()?.trim_end() != "event: error" {
        return None;
    }
    let data = lines.find_map(|l| l.strip_prefix("data:"))?;
    let o = overflow_from_error(&serde_json::from_str::<Value>(data.trim()).ok()?)?;
    let out = format!("event: error\ndata: {}\n\n", o.body()).into_bytes();
    Some((o, out))
}

const ERR_FRAME_HEAD: &[u8] = b"event: error\n";
/// A held candidate frame larger than this is flushed untouched (an overflow frame is tiny).
const HELD_CAP: usize = 64 * 1024;

/// Frame-granular rewriter for a local-leg SSE stream. Bytes that cannot be an `event: error`
/// frame pass through the moment they arrive; only a frame whose start could still be
/// `event: error\n` is held until its blank line. Everything else is unchanged.
#[derive(Default)]
pub struct FrameGate {
    held: Vec<u8>,
    mid_frame: bool,
    newlines: u8,
}

impl FrameGate {
    /// Feed one chunk; returns the bytes to relay now and the overflow when a frame was rewritten.
    pub fn feed(&mut self, chunk: &[u8]) -> (Vec<u8>, Option<Overflow>) {
        let mut data = std::mem::take(&mut self.held);
        data.extend_from_slice(chunk);
        let (mut out, mut found, mut pos) = (Vec::new(), None, 0);
        while pos < data.len() {
            if self.mid_frame {
                let mut end = data.len();
                for (i, b) in data[pos..].iter().enumerate() {
                    self.newlines = if *b == b'\n' { self.newlines + 1 } else { 0 };
                    if self.newlines == 2 {
                        self.newlines = 0;
                        self.mid_frame = false;
                        end = pos + i + 1;
                        break;
                    }
                }
                out.extend_from_slice(&data[pos..end]);
                pos = end;
                continue;
            }
            let rest = &data[pos..];
            let candidate = if rest.len() >= ERR_FRAME_HEAD.len() {
                rest.starts_with(ERR_FRAME_HEAD)
            } else {
                ERR_FRAME_HEAD.starts_with(rest)
            };
            if !candidate {
                self.mid_frame = true;
                self.newlines = 0;
                continue;
            }
            match rest.windows(2).position(|w| w == b"\n\n") {
                Some(e) => {
                    let frame = &rest[..e + 2];
                    match overflow_from_frame(frame) {
                        Some((o, replacement)) => {
                            out.extend_from_slice(&replacement);
                            found = Some(o);
                        }
                        None => out.extend_from_slice(frame),
                    }
                    pos += e + 2;
                }
                None if rest.len() > HELD_CAP => {
                    self.mid_frame = true;
                    self.newlines = 0;
                }
                None => {
                    self.held = rest.to_vec();
                    break;
                }
            }
        }
        (out, found)
    }

    /// The bytes held for a frame the stream ended inside: relayed untouched.
    pub fn flush(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.held)
    }
}

// ---- system-message merge ---------------------------------------------------------------

fn text_blocks(content: &Value) -> Vec<Value> {
    match content {
        Value::String(s) => vec![json!({"type": "text", "text": s})],
        Value::Array(a) => a.clone(),
        Value::Null => Vec::new(),
        other => vec![json!({"type": "text", "text": other.to_string()})],
    }
}

fn role_is(m: &Value, role: &str) -> bool {
    m.get("role").and_then(Value::as_str) == Some(role)
}

/// Folds every `role:"system"` entry of `messages` out of system position, keeping all text and
/// order. Rules:
/// 1. Leading system messages (before any other turn) append to the top-level `system`
///    (string + string joins with `"\n\n"`; otherwise both become text-block arrays).
/// 2. A system message whose adjacent preceding turn is `user` appends its blocks to that turn
///    (string content becomes a text-block array). Consecutive system messages therefore all
///    land, in order, on the same turn.
/// 3. A system message after a non-user turn (no adjacent preceding user turn) is held and
///    prepended to the next `user` turn; if the next turn is not `user` (or there is none),
///    the held blocks become a new `user` turn in that position.
///
/// A body with no system message inside `messages` is untouched.
pub fn merge_system_messages(body: &mut Value) {
    let Some(msgs) = body.get("messages").and_then(Value::as_array) else {
        return;
    };
    if !msgs.iter().any(|m| role_is(m, "system")) {
        return;
    }
    let msgs = msgs.clone();
    let mut out: Vec<Value> = Vec::with_capacity(msgs.len());
    let mut top: Vec<Value> = Vec::new();
    let mut held: Vec<Value> = Vec::new();
    for mut m in msgs {
        let content = m.get("content").cloned().unwrap_or(Value::Null);
        if role_is(&m, "system") {
            match out.last_mut() {
                None => top.push(content),
                Some(last) if held.is_empty() && role_is(last, "user") => {
                    let mut blocks = text_blocks(&last["content"]);
                    blocks.extend(text_blocks(&content));
                    last["content"] = Value::Array(blocks);
                }
                Some(_) => held.extend(text_blocks(&content)),
            }
            continue;
        }
        if !held.is_empty() {
            let mut blocks = std::mem::take(&mut held);
            if role_is(&m, "user") {
                blocks.extend(text_blocks(&content));
                m["content"] = Value::Array(blocks);
            } else {
                out.push(json!({"role": "user", "content": blocks}));
            }
        }
        out.push(m);
    }
    if !held.is_empty() {
        out.push(json!({"role": "user", "content": held}));
    }
    for content in top {
        let sys = body.get("system").cloned().unwrap_or(Value::Null);
        let next = match (&sys, &content) {
            (Value::Null, _) => content,
            (Value::String(a), Value::String(b)) => Value::String(format!("{a}\n\n{b}")),
            _ => {
                let mut blocks = text_blocks(&sys);
                blocks.extend(text_blocks(&content));
                Value::Array(blocks)
            }
        };
        body["system"] = next;
    }
    body["messages"] = Value::Array(out);
}

// ---- effort map (0007 + 0009) -----------------------------------------------------------

fn norm(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(|s| s.trim().to_lowercase())
}

/// 0007/0009 level derivation: `thinking.type == disabled`, else `output_config.effort`
/// (each of the five levels onto itself), else an `enabled` numeric `budget_tokens`
/// (`< 2048` low, `< 8192` medium, else high), else none.
pub fn derive_effort_level(body: &Value) -> Option<&'static str> {
    let thinking = body.get("thinking").filter(|t| t.is_object());
    let ttype = norm(thinking.and_then(|t| t.get("type")));
    if ttype.as_deref() == Some("disabled") {
        return Some("disabled");
    }
    let effort = norm(
        body.get("output_config")
            .filter(|o| o.is_object())
            .and_then(|o| o.get("effort")),
    );
    if let Some(e) = effort {
        if let Some(l) = ["low", "medium", "high", "xhigh", "max"]
            .into_iter()
            .find(|l| *l == e)
        {
            return Some(l);
        }
    }
    if ttype.as_deref() == Some("enabled") {
        if let Some(b) = thinking
            .and_then(|t| t.get("budget_tokens"))
            .and_then(Value::as_f64)
        {
            return Some(if b < 2048.0 {
                "low"
            } else if b < 8192.0 {
                "medium"
            } else {
                "high"
            });
        }
    }
    None
}

/// Deep merge with keys already on `existing` winning.
fn merge_kwargs(configured: &Map<String, Value>, existing: Option<&Value>) -> Value {
    let Some(Value::Object(existing)) = existing else {
        return Value::Object(configured.clone());
    };
    let mut merged = configured.clone();
    for (k, v) in existing {
        let next = match (merged.get(k), v) {
            (Some(Value::Object(c)), Value::Object(_)) => merge_kwargs(c, Some(v)),
            _ => v.clone(),
        };
        merged.insert(k.clone(), next);
    }
    Value::Object(merged)
}

/// Merges the model's row for the derived level into `chat_template_kwargs`: the exact row,
/// else (`xhigh`/`max` only) the `high` row, else a no-op. Never emits an unmapped level.
pub fn apply_effort_kwargs(body: &mut Value, effort_kwargs: &EffortKwargs, model: &str) {
    let Some(levels) = effort_kwargs.get(model) else {
        return;
    };
    let Some(level) = derive_effort_level(body) else {
        return;
    };
    let row = levels.get(level).or_else(|| {
        if matches!(level, "xhigh" | "max") {
            levels.get("high")
        } else {
            None
        }
    });
    let Some(row) = row else {
        return;
    };
    let merged = merge_kwargs(row, body.get("chat_template_kwargs"));
    body["chat_template_kwargs"] = merged;
}

/// A label's authoritative level: the model's row for `level` (else `high` for `xhigh`/`max`)
/// merged with the row winning over caller `chat_template_kwargs`. Returns the row's level.
pub fn apply_label_effort(
    body: &mut Value,
    effort_kwargs: &EffortKwargs,
    model: &str,
    level: &str,
) -> Option<&'static str> {
    let levels = effort_kwargs.get(model)?;
    let level: &'static str = ["low", "medium", "high", "xhigh", "max"]
        .into_iter()
        .find(|l| *l == level)?;
    let (used, row) = match levels.get(level) {
        Some(r) => (level, r),
        None if matches!(level, "xhigh" | "max") => ("high", levels.get("high")?),
        None => return None,
    };
    // Row wins: the caller's kwargs are the base, the row merged over them.
    let caller = body
        .get("chat_template_kwargs")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    body["chat_template_kwargs"] = merge_kwargs(&caller, Some(&Value::Object(row.clone())));
    Some(used)
}

/// `effortDelivery: "output_config"`: the level (`forced`, else derived) row is delivered as
/// native Anthropic fields instead of `chat_template_kwargs`. `reasoning_effort: X` sets
/// `output_config.effort: X` and drops a caller `thinking: disabled`; `enable_thinking: false`
/// sets `thinking: {type: disabled}` and drops caller effort. `chat_template_kwargs` is never
/// written. With no row the caller's effort is stripped and a `thinking.budget_tokens` the
/// router did not derive a level from (non-numeric, or on a non-`enabled` type) is removed, so
/// no caller field selects a level the catalog did not; a budget beside a delivered row passes
/// through (the backend keeps it as a generation limit). Returns the row's level.
pub fn apply_native_effort(
    body: &mut Value,
    effort_kwargs: &EffortKwargs,
    model: &str,
    forced: Option<&str>,
) -> Option<&'static str> {
    let level = match forced {
        Some(l) => ["low", "medium", "high", "xhigh", "max"]
            .into_iter()
            .find(|x| *x == l),
        None => derive_effort_level(body),
    };
    let row = level.and_then(|l| {
        let levels = effort_kwargs.get(model)?;
        match levels.get(l) {
            Some(r) => Some((l, r)),
            None if matches!(l, "xhigh" | "max") => Some(("high", levels.get("high")?)),
            None => None,
        }
    });
    strip_output_config_effort(body);
    let Some((used, row)) = row else {
        if let Some(Value::Object(t)) = body.get_mut("thinking") {
            t.remove("budget_tokens");
        }
        return None;
    };
    if let Some(word) = row.get("reasoning_effort").and_then(Value::as_str) {
        if norm(body.get("thinking").and_then(|t| t.get("type"))).as_deref() == Some("disabled") {
            body.as_object_mut()?.remove("thinking");
        }
        match body.get_mut("output_config") {
            Some(Value::Object(oc)) => {
                oc.insert("effort".into(), Value::from(word));
            }
            _ => body["output_config"] = json!({"effort": word}),
        }
    } else if row.get("enable_thinking") == Some(&Value::Bool(false)) {
        body["thinking"] = json!({"type": "disabled"});
    }
    Some(used)
}

/// Removes `output_config.effort` from the relayed body, after the level was derived and the
/// row merged: the catalog's `effortKwargs` row is the only effort surface that reaches a local
/// model (b13002 and the HIP fork act on the raw field). An `output_config` left empty is
/// dropped; other keys and a non-object `output_config` are forwarded unchanged.
pub fn strip_output_config_effort(body: &mut Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    let emptied = match obj.get_mut("output_config") {
        Some(Value::Object(oc)) => {
            if oc.remove("effort").is_none() {
                return;
            }
            oc.is_empty()
        }
        _ => return,
    };
    if emptied {
        obj.remove("output_config");
    }
}

// ---- max-tokens clamp (0010) ------------------------------------------------------------

/// Downward only; absent/null → the cap; present but not a finite number → untouched. The cap
/// map is validated positive at load.
pub fn apply_max_tokens_clamp(body: &mut Value, max_output_tokens: &MaxOutputTokens, model: &str) {
    let Some(&cap) = max_output_tokens.get(model) else {
        return;
    };
    let clamp = match body.get("max_tokens") {
        None | Some(Value::Null) => true,
        Some(v) => v.as_f64().is_some_and(|n| n.is_finite() && n > cap as f64),
    };
    if clamp {
        body["max_tokens"] = Value::from(cap);
    }
}
