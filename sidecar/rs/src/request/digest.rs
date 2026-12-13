//! Request identity digests and the per-request `Token`.

use super::*;
use crate::protocol::{self, Effort};
use serde_json::{json, Map, Value};

// --------------------------------------------------------------- digests ----

/// Canonical form: object keys sorted, arrays kept, numbers compared by value (`1.0` is `1`, `-0` is `0`, integers past 2^53 round).
pub fn canon(v: &Value) -> Value {
    match v {
        Value::Array(a) => Value::Array(a.iter().map(canon).collect()),
        Value::Object(m) => {
            let mut ks: Vec<&String> = m.keys().collect();
            ks.sort();
            Value::Object(ks.into_iter().map(|k| (k.clone(), canon(&m[k]))).collect())
        }
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() < 9.2e18 => Value::from(f as i64),
            Some(f) => serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number),
            None => Value::Null,
        },
        other => other.clone(),
    }
}

fn canon_digest(v: &Value) -> String {
    protocol::sha256_hex(&canon(v).to_string())
}

/// Drop `cache_control` from an object block.
fn undecorate_block(mut b: Value) -> Value {
    if let Value::Object(m) = &mut b {
        m.shift_remove("cache_control");
    }
    b
}

/// Drop `cache_control`, and `text` blocks after a `tool_result` in a
/// user message.
fn undecorate_message(m: &Message) -> Value {
    let mut v = m.to_value();
    let (Some(Content::Blocks(content)), Value::Object(obj)) = (&m.content, &mut v) else {
        return v;
    };
    let user = m.role() == Some("user");
    let mut after_result = false;
    let mut out = Vec::new();
    for b in content {
        if user && after_result && b.kind() == Some("text") {
            continue;
        }
        if b.kind() == Some("tool_result") {
            after_result = true;
        }
        out.push(undecorate_block(b.to_value()));
    }
    obj.insert("content".into(), Value::Array(out));
    v
}

/// The request digest's input; `None` fields are omitted from the JSON.
#[derive(Debug, Default, Clone)]
pub struct DigestFields<'a> {
    pub model: Option<&'a Value>,
    pub effort: Option<Value>,
    pub system: Option<&'a str>,
    pub tools: Option<&'a Value>,
    pub messages: Option<&'a [Message]>,
}

/// SHA-256 hex of the canonical, undecorated fields.
pub fn request_digest(f: &DigestFields<'_>) -> String {
    let mut m = Map::new();
    if let Some(v) = f.model {
        m.insert("model".into(), v.clone());
    }
    if let Some(v) = &f.effort {
        m.insert("effort".into(), v.clone());
    }
    if let Some(v) = f.system {
        m.insert("system".into(), Value::from(v));
    }
    if let Some(v) = f.tools {
        let t = match v {
            Value::Array(a) => Value::Array(a.iter().cloned().map(undecorate_block).collect()),
            other => other.clone(),
        };
        m.insert("tools".into(), t);
    }
    if let Some(ms) = f.messages {
        m.insert(
            "messages".into(),
            Value::Array(ms.iter().map(undecorate_message).collect()),
        );
    }
    canon_digest(&Value::Object(m))
}

/// Per-message digests of the undecorated conversation.
pub fn message_digests(msgs: &[Message]) -> Vec<String> {
    msgs.iter()
        .map(|m| canon_digest(&undecorate_message(m)))
        .collect()
}

/// The first 12 hex chars.
pub fn short_digest(d: &str) -> String {
    d.chars().take(12).collect()
}

/// One request's identity and diagnostics.
#[derive(Debug, Clone)]
pub struct Token {
    pub req_id: String,
    pub mode: Mode,
    pub n_messages: usize,
    /// The usable `tool_use_id`s (as `delivered` keys), sorted.
    pub tool_result_ids: Vec<String>,
    pub digest: String,
    /// `{model, effort, system, tools, messages}` short digests (logged on supersede).
    pub parts: Value,
    /// Per-message structural summary (never content), as the log row writes it.
    pub msg_shape: Value,
}

fn effort_value(e: &Effort) -> Value {
    e.effort.as_deref().map_or(Value::Null, Value::from)
}

/// One block's `{type, keys, len}` summary (`keys` is `""` for a non-object block).
fn block_shape(b: &Value) -> Value {
    let mut m = Map::new();
    let mut keys = String::new();
    if let Value::Object(o) = b {
        if let Some(t) = o.get("type") {
            m.insert("type".into(), t.clone());
        }
        let mut ks: Vec<&str> = o.keys().map(String::as_str).collect();
        ks.sort();
        keys = ks.join(",");
    }
    m.insert("keys".into(), Value::from(keys));
    let len = match (b.get("text"), b.get("content")) {
        (Some(Value::String(t)), _) => Value::from(t.chars().count()),
        (_, Some(Value::String(c))) => Value::from(c.chars().count()),
        (_, Some(Value::Array(c))) => Value::from(c.len()),
        _ => Value::Null,
    };
    m.insert("len".into(), len);
    Value::Object(m)
}

/// Builds the request's token.
pub fn request_token(req_id: String, mode: Mode, norm: &Normalized, ident: &Identity) -> Token {
    let model = norm.req.model.as_ref();
    let empty = Value::Array(Vec::new());
    let tools = norm
        .req
        .tools
        .as_ref()
        .filter(|t| !t.is_null())
        .unwrap_or(&empty);
    let effort = effort_value(&ident.eff);
    let mut ids: Vec<String> = norm
        .tool_results()
        .iter()
        .filter_map(|tr| crate::session::usable_id(tr.tool_use_id.as_ref()))
        .collect();
    ids.sort();
    let digest = request_digest(&DigestFields {
        model,
        effort: Some(effort.clone()),
        system: Some(&norm.system_text),
        tools: Some(tools),
        messages: Some(&norm.msgs),
    });
    let part = |f: DigestFields<'_>| Value::from(short_digest(&request_digest(&f)));
    let parts = json!({
        "model": part(DigestFields { model, ..Default::default() }),
        "effort": part(DigestFields { effort: Some(effort.clone()), ..Default::default() }),
        "system": part(DigestFields { system: Some(&norm.system_text), ..Default::default() }),
        "tools": part(DigestFields { tools: Some(tools), ..Default::default() }),
        "messages": part(DigestFields { messages: Some(&norm.msgs), ..Default::default() }),
    });
    let mut shape = Vec::new();
    for m in &norm.msgs {
        let d = short_digest(&canon_digest(&m.to_value()));
        let blocks: Vec<Value> = match &m.content {
            Some(Content::Blocks(a)) => a.iter().map(|b| block_shape(&b.to_value())).collect(),
            other => {
                let text = match other {
                    Some(Content::Text(s)) => s.clone(),
                    Some(Content::Other(v)) if !v.is_null() => v.to_string(),
                    _ => String::new(),
                };
                vec![block_shape(&json!({ "type": "text", "text": text }))]
            }
        };
        let mut row = Map::new();
        row.insert("d".into(), Value::from(d));
        if let Some(r) = &m.role {
            row.insert("role".into(), r.clone());
        }
        row.insert("blocks".into(), Value::Array(blocks));
        shape.push(Value::Object(row));
    }
    Token {
        req_id,
        mode,
        n_messages: norm.msgs.len(),
        tool_result_ids: ids,
        digest,
        parts,
        msg_shape: Value::Array(shape),
    }
}

/// Up to four indices where two `msg_shape` summaries differ.
pub fn msg_diff(a: Option<&Value>, b: Option<&Value>) -> Option<Value> {
    let a = a?.as_array()?;
    let bv = b.filter(|v| !v.is_null())?.as_array();
    let out: Vec<Value> = a
        .iter()
        .enumerate()
        .filter_map(|(i, x)| {
            let y = bv.and_then(|v| v.get(i));
            let differs = y.is_none_or(|y| x.get("d") != y.get("d"));
            differs.then(|| {
                let mut m = Map::new();
                m.insert("i".into(), Value::from(i));
                if let Some(r) = x.get("role") {
                    m.insert("role".into(), r.clone());
                }
                if let Some(r) = x.get("blocks") {
                    m.insert("req".into(), r.clone());
                }
                let owner = y
                    .and_then(|y| y.get("blocks"))
                    .cloned()
                    .unwrap_or(Value::Null);
                m.insert("owner".into(), owner);
                Value::Object(m)
            })
        })
        .take(4)
        .collect();
    Some(Value::Array(out))
}
