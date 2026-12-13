//! Image blocks: the typed source (parsed once at deserialization), placeholders, input
//! items, the request image check, and the two base64 length rules.

use crate::request::*;
use crate::turn_input::*;
use serde_json::{json, Map, Value};

/// An Anthropic `image` block: its source parsed once, beside the block exactly as sent
/// (minus its `type`) so it re-serializes byte-identically (digest and session-key identity).
#[derive(Debug, Clone, PartialEq)]
pub struct ImageBlock {
    pub source: ImageSource,
    raw: Map<String, Value>,
}

/// What an image block's `source` resolves to.
#[derive(Debug, Clone, PartialEq)]
pub enum ImageSource {
    Base64 {
        media: String,
        data: String,
    },
    /// `media` is the source's `media_type`, when given.
    Url {
        url: String,
        media: Option<String>,
    },
    /// Not forwardable: the specific error message naming what is unsupported.
    Unsupported(String),
}

impl ImageBlock {
    /// Parses the block (minus its `type`); never fails — an unusable source is `Unsupported`.
    pub fn from_map(raw: Map<String, Value>) -> Self {
        Self {
            source: ImageSource::parse(&raw),
            raw,
        }
    }

    /// The block as sent, minus its `type`.
    pub fn raw(&self) -> &Map<String, Value> {
        &self.raw
    }
}

impl ImageSource {
    fn parse(m: &Map<String, Value>) -> Self {
        let src = m.get("source").and_then(Value::as_object);
        let kind = src
            .and_then(|s| s.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("?");
        let field = |k: &str| {
            src.and_then(|s| s.get(k))
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
                .map(String::from)
        };
        let bad = |e: &str| Self::Unsupported(e.into());
        match kind {
            "base64" => {
                let Some(data) = field("data") else {
                    return bad("image source of type \"base64\" has no data");
                };
                match field("media_type").filter(|t| t.starts_with("image/")) {
                    Some(media) => Self::Base64 { media, data },
                    None => bad("image source of type \"base64\" needs an image/* media_type"),
                }
            }
            "url" => match field("url") {
                Some(url) => Self::Url {
                    url,
                    media: field("media_type"),
                },
                None => bad("image source of type \"url\" has no url"),
            },
            other => Self::Unsupported(format!(
                "unsupported image source type \"{other}\" (supported: base64, url)"
            )),
        }
    }

    /// The URL codex receives; `None` for an unsupported source.
    pub fn url(&self) -> Option<String> {
        match self {
            Self::Base64 { media, data } => Some(format!("data:{media};base64,{data}")),
            Self::Url { url, .. } => Some(url.clone()),
            Self::Unsupported(_) => None,
        }
    }

    /// `[image: <media type>, <bytes> bytes]`, `?` where unknown.
    pub fn placeholder(&self) -> String {
        match self {
            Self::Base64 { media, data } => {
                format!("[image: {media}, {} bytes]", b64_decoded_len(data))
            }
            Self::Url { media, .. } => {
                format!("[image: {}, ? bytes]", media.as_deref().unwrap_or("?"))
            }
            Self::Unsupported(_) => "[image: ?, ? bytes]".into(),
        }
    }
}

/// Exact decoded size of a base64 payload, whitespace skipped and up to two `=` of padding
/// subtracted. Used for input images (the transcript placeholder's byte count).
pub fn b64_decoded_len(data: &str) -> usize {
    let n = data.bytes().filter(|b| !b.is_ascii_whitespace()).count();
    let pad = data
        .trim_end()
        .bytes()
        .rev()
        .take_while(|b| *b == b'=')
        .count();
    (n / 4 * 3).saturating_sub(pad.min(2)) + (n % 4) * 3 / 4
}

/// Conservative upper bound on a base64 string's decoded size (`len*3/4`, padding and
/// whitespace counted), checked before any decode. Used by `imagegen` for its size caps and
/// logged byte counts.
pub fn b64_len_upper_bound(b64: &str) -> usize {
    b64.len() / 4 * 3 + (b64.len() % 4) * 3 / 4
}

/// The forwardable image sources directly in a content, in order (unsupported ones skipped).
fn image_urls(content: Option<&Content>) -> Vec<String> {
    content
        .map(Content::blocks)
        .unwrap_or_default()
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Image(i) => i.source.url(),
            _ => None,
        })
        .collect()
}

/// `inputImage` content items for the images inside a `tool_result`.
pub fn tool_result_image_items(content: Option<&Content>) -> Vec<Value> {
    image_urls(content)
        .into_iter()
        .map(|url| json!({ "type": "inputImage", "imageUrl": url }))
        .collect()
}

/// The `image` input items of the turn's current input: every user message of a thread's
/// first turn, else the last message (its own images and those inside its `tool_result`s).
pub fn turn_input_images(mode: Mode, msgs: &[Message]) -> Vec<Value> {
    let own = |m: &Message| {
        let mut v = image_urls(m.content.as_ref());
        for b in m.blocks() {
            if let ContentBlock::ToolResult(t) = b {
                v.extend(image_urls(t.content.as_ref()));
            }
        }
        v
    };
    let urls: Vec<String> = if mode.is_new_thread() && !renders_transcript(mode, msgs) {
        msgs.iter()
            .filter(|m| m.role() == Some("user"))
            .flat_map(own)
            .collect()
    } else {
        msgs.last().map(own).unwrap_or_default()
    };
    urls.into_iter()
        .map(|url| json!({ "type": "image", "url": url }))
        .collect()
}

/// The first reason a request's images cannot be forwarded, if any: an image in `system`, or
/// an `image` block (in a message or a `tool_result`) with an unsupported source.
pub fn image_problem<'a>(
    req: &Request,
    msgs: impl IntoIterator<Item = &'a Message>,
) -> Option<String> {
    if matches!(&req.system, Some(System::Blocks(a)) if a.iter().any(|b| b.get("type") == Some(&Value::from("image"))))
    {
        return Some(
            "images in system blocks are not supported by the codex app-server leg".into(),
        );
    }
    for m in msgs {
        for b in m.blocks() {
            let inner = match &b {
                ContentBlock::ToolResult(t) => t.content.as_ref().map(Content::blocks),
                _ => None,
            };
            for x in std::iter::once(b.clone()).chain(inner.into_iter().flatten()) {
                if let ContentBlock::Image(ImageBlock {
                    source: ImageSource::Unsupported(e),
                    ..
                }) = &x
                {
                    return Some(e.clone());
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod image_tests {
    use super::*;

    fn src(v: Value) -> ImageSource {
        ImageBlock::from_map(v.as_object().cloned().unwrap()).source
    }

    fn err(v: Value) -> String {
        match src(v) {
            ImageSource::Unsupported(e) => e,
            other => panic!("expected unsupported, got {other:?}"),
        }
    }

    #[test]
    fn base64_and_url_sources_resolve() {
        let s = src(
            json!({ "source": { "type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo=" } }),
        );
        assert_eq!(s.url().unwrap(), "data:image/png;base64,iVBORw0KGgo=");
        assert_eq!(s.placeholder(), "[image: image/png, 8 bytes]");
        assert_eq!(b64_decoded_len("YWJj"), 3);
        assert_eq!(b64_decoded_len("aGVsbG8="), 5);
        let s = src(json!({ "source": { "type": "url", "url": "https://x.test/a.png" } }));
        assert_eq!(s.url().unwrap(), "https://x.test/a.png");
        assert_eq!(s.placeholder(), "[image: ?, ? bytes]");
    }

    #[test]
    fn unsupported_sources_are_named() {
        let e = err(json!({ "source": { "type": "file", "file_id": "f" } }));
        assert!(e.contains("\"file\""), "{e}");
        err(json!({ "source": { "type": "base64", "media_type": "image/png" } }));
        err(
            json!({ "source": { "type": "base64", "media_type": "application/pdf", "data": "x" } }),
        );
        assert!(err(json!({})).contains("\"?\""));
    }
}
