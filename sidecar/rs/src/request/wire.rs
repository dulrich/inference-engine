//! The request body as typed wire structs: `Request::parse` and the content-block model.

use crate::errors::SidecarError;
use crate::protocol;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{json, Map, Value};

// ---------------------------------------------------------- the request ----

/// A present field read as-is, an explicit `null` kept as `Some(Null)`: the typed view then
/// serializes back to exactly the JSON it was read from (digest identity).
fn keep<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(d).map(Some)
}

/// A field whose wrong-typed value reads as its default instead of failing the parse.
fn lenient<'de, D: Deserializer<'de>, T: DeserializeOwned + Default>(d: D) -> Result<T, D::Error> {
    Ok(serde_json::from_value(Value::deserialize(d)?).unwrap_or_default())
}

fn keep_content<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Content>, D::Error> {
    Value::deserialize(d).map(|v| Some(Content::from_value(v)))
}

/// `stream`: a boolean; any other JSON value is read by truthiness (null, 0 and "" are false).
fn flag<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    Ok(match Value::deserialize(d)? {
        Value::Null => false,
        Value::Bool(b) => b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    })
}

fn messages_or_empty<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Message>, D::Error> {
    Ok(Option::<Vec<Message>>::deserialize(d)?.unwrap_or_default())
}

/// The Anthropic Messages request body, as this sidecar reads it.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Request {
    /// Kept as sent (a non-string id still names itself in the 400 and the digest).
    #[serde(default, deserialize_with = "keep")]
    pub model: Option<Value>,
    #[serde(default, deserialize_with = "lenient")]
    pub system: Option<System>,
    #[serde(default, deserialize_with = "messages_or_empty")]
    pub messages: Vec<Message>,
    /// Kept as sent: tools digest whole; only an array lists any (see [`Request::tool_list`]).
    #[serde(default, deserialize_with = "keep")]
    pub tools: Option<Value>,
    #[serde(default, deserialize_with = "flag")]
    pub stream: bool,
    #[serde(default, deserialize_with = "lenient")]
    pub metadata: Metadata,
    #[serde(default, deserialize_with = "lenient")]
    pub output_config: OutputConfig,
    #[serde(default, deserialize_with = "lenient")]
    pub thinking: Thinking,
}

/// `system`: a string, or an array of blocks (strings or `{text}` objects).
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum System {
    Text(String),
    Blocks(Vec<Value>),
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Metadata {
    /// A JSON-encoded string or an object carrying `session_id`.
    #[serde(default)]
    pub user_id: Option<Value>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct OutputConfig {
    #[serde(default, deserialize_with = "lenient")]
    pub effort: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Thinking {
    #[serde(default, rename = "type", deserialize_with = "lenient")]
    pub kind: Option<String>,
}

/// One `messages[]` entry. `extra` carries every key the sidecar does not read, so the
/// message digests whole.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct Message {
    #[serde(
        default,
        deserialize_with = "keep",
        skip_serializing_if = "Option::is_none"
    )]
    pub role: Option<Value>,
    #[serde(
        default,
        deserialize_with = "keep_content",
        skip_serializing_if = "Option::is_none"
    )]
    pub content: Option<Content>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Message {
    pub fn role(&self) -> Option<&str> {
        self.role.as_ref().and_then(Value::as_str)
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// The content's blocks: the array's blocks; a string content is one text block.
    pub fn blocks(&self) -> Vec<ContentBlock> {
        self.content
            .as_ref()
            .map(Content::blocks)
            .unwrap_or_default()
    }
}

/// A message's (or a `tool_result`'s) `content`.
#[derive(Debug, Clone, PartialEq)]
pub enum Content {
    Text(String),
    Blocks(Vec<ContentBlock>),
    /// Any other JSON value (`null`, a number, an object), kept for the digest.
    Other(Value),
}

impl Content {
    pub fn from_value(v: Value) -> Self {
        match v {
            Value::String(s) => Self::Text(s),
            Value::Array(a) => Self::Blocks(a.into_iter().map(ContentBlock::from_value).collect()),
            other => Self::Other(other),
        }
    }

    pub fn to_value(&self) -> Value {
        match self {
            Self::Text(s) => Value::from(s.as_str()),
            Self::Blocks(b) => Value::Array(b.iter().map(ContentBlock::to_value).collect()),
            Self::Other(v) => v.clone(),
        }
    }

    pub fn blocks(&self) -> Vec<ContentBlock> {
        match self {
            Self::Text(s) => vec![ContentBlock::Text(TextBlock {
                text: s.clone(),
                extra: Map::new(),
            })],
            Self::Blocks(b) => b.clone(),
            Self::Other(_) => Vec::new(),
        }
    }
}

impl Serialize for Content {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.to_value().serialize(s)
    }
}

/// One content block. A known `type` whose fields do not fit its variant (e.g. a non-string
/// `text`) is `Other`, so every block re-serializes to exactly what was sent.
#[derive(Debug, Clone, PartialEq)]
pub enum ContentBlock {
    Text(TextBlock),
    ToolUse(ToolUse),
    ToolResult(ToolResult),
    /// Its source parsed once; serializes as sent.
    Image(crate::images::ImageBlock),
    Other(Value),
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct TextBlock {
    pub text: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct ToolUse {
    #[serde(
        default,
        deserialize_with = "keep",
        skip_serializing_if = "Option::is_none"
    )]
    pub id: Option<Value>,
    #[serde(
        default,
        deserialize_with = "keep",
        skip_serializing_if = "Option::is_none"
    )]
    pub name: Option<Value>,
    #[serde(
        default,
        deserialize_with = "keep",
        skip_serializing_if = "Option::is_none"
    )]
    pub input: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct ToolResult {
    #[serde(
        default,
        deserialize_with = "keep",
        skip_serializing_if = "Option::is_none"
    )]
    pub tool_use_id: Option<Value>,
    #[serde(
        default,
        deserialize_with = "keep_content",
        skip_serializing_if = "Option::is_none"
    )]
    pub content: Option<Content>,
    #[serde(
        default,
        deserialize_with = "keep",
        skip_serializing_if = "Option::is_none"
    )]
    pub is_error: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl ToolResult {
    /// The result's text: a string content as-is, else its text blocks.
    pub fn text(&self) -> String {
        match &self.content {
            Some(Content::Text(s)) => s.clone(),
            other => protocol::text_of(other.as_ref()),
        }
    }

    pub fn is_error(&self) -> bool {
        crate::session::is_set(self.is_error.as_ref())
    }
}

fn typed<T: DeserializeOwned>(m: &Map<String, Value>) -> Option<T> {
    let mut m = m.clone();
    m.shift_remove("type");
    serde_json::from_value(Value::Object(m)).ok()
}

fn tagged<T: Serialize>(kind: &str, b: &T) -> Value {
    let mut v = serde_json::to_value(b).unwrap_or_else(|_| json!({}));
    if let Value::Object(m) = &mut v {
        m.insert("type".into(), Value::from(kind));
    }
    v
}

impl ContentBlock {
    pub fn from_value(v: Value) -> Self {
        let Value::Object(m) = &v else {
            return Self::Other(v);
        };
        let b = match m.get("type").and_then(Value::as_str) {
            Some("text") => typed(m).map(Self::Text),
            Some("tool_use") => typed(m).map(Self::ToolUse),
            Some("tool_result") => typed(m).map(Self::ToolResult),
            Some("image") => {
                let mut m = m.clone();
                m.shift_remove("type");
                Some(Self::Image(crate::images::ImageBlock::from_map(m)))
            }
            _ => None,
        };
        match b {
            Some(b) if b.to_value() == v => b,
            _ => Self::Other(v),
        }
    }

    pub fn to_value(&self) -> Value {
        match self {
            Self::Text(b) => tagged("text", b),
            Self::ToolUse(b) => tagged("tool_use", b),
            Self::ToolResult(b) => tagged("tool_result", b),
            Self::Image(b) => tagged("image", b.raw()),
            Self::Other(v) => v.clone(),
        }
    }

    /// The block's `type` string, whichever variant carries it.
    pub fn kind(&self) -> Option<&str> {
        match self {
            Self::Text(_) => Some("text"),
            Self::ToolUse(_) => Some("tool_use"),
            Self::ToolResult(_) => Some("tool_result"),
            Self::Image(_) => Some("image"),
            Self::Other(v) => v.get("type").and_then(Value::as_str),
        }
    }
}

impl Request {
    /// The one parse: `messages`, when present, is an array of objects, and every element of
    /// an array `content` is an object; anything else is a 400 before any session effect.
    pub fn parse(body: Value) -> Result<Self, SidecarError> {
        let bad = |m: String| SidecarError::new(400, "invalid_request_error", m);
        match body.get("messages") {
            None | Some(Value::Null) => {}
            Some(Value::Array(msgs)) => {
                for (i, m) in msgs.iter().enumerate() {
                    let Value::Object(o) = m else {
                        return Err(bad(format!("messages[{i}] must be an object")));
                    };
                    if let Some(Value::Array(blocks)) = o.get("content") {
                        if let Some(j) = blocks.iter().position(|b| !b.is_object()) {
                            return Err(bad(format!(
                                "messages[{i}].content[{j}] must be an object"
                            )));
                        }
                    }
                }
            }
            Some(_) => return Err(bad("messages must be an array".into())),
        }
        if !body.is_object() {
            return Ok(Self::default());
        }
        serde_json::from_value(body).map_err(|e| bad(format!("invalid request body: {e}")))
    }

    /// `String(body.model ?? "")`.
    pub fn model_text(&self) -> String {
        match &self.model {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
        }
    }

    /// The `tools` array's entries (a non-array `tools` lists none).
    pub fn tool_list(&self) -> &[Value] {
        self.tools
            .as_ref()
            .and_then(Value::as_array)
            .map_or(&[], Vec::as_slice)
    }
}
