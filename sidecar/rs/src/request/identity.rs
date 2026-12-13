//! The normalized request view and the session identity it resolves to.

use super::*;
use crate::errors::SidecarError;
use crate::protocol::{self, Effort, ParsedModel, Scope, SessionKey, MODEL_FAMILIES};
use axum::http::HeaderMap;
use serde_json::Value;

/// How a request drives its session (logged as `as_str()`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    NewThread,
    NewThreadAfterRewind,
    ToolResult,
    NextTurn,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NewThread => "new-thread",
            Self::NewThreadAfterRewind => "new-thread-after-rewind",
            Self::ToolResult => "tool-result",
            Self::NextTurn => "next-turn",
        }
    }

    pub fn is_new_thread(self) -> bool {
        matches!(self, Self::NewThread | Self::NewThreadAfterRewind)
    }
}

impl From<Mode> for Value {
    fn from(v: Mode) -> Self {
        Value::from(v.as_str())
    }
}

/// The request, read once.
#[derive(Debug, Clone)]
pub struct Normalized {
    /// The typed request; its `messages` are moved into `msgs` / `other_msgs`.
    pub req: Request,
    pub headers: HeaderMap,
    pub system_text: String,
    /// The conversational (user/assistant) messages, in order.
    pub msgs: Vec<Message>,
    /// Every other entry (interleaved `role: "system"` and unknown roles), in order.
    pub other_msgs: Vec<Message>,
    pub raw_cwd: Option<String>,
    pub interleaved_text: String,
    /// The interleaved system entries as ordered occurrences (see `sysctx`).
    pub system_occurrences: Vec<crate::sysctx::Occ>,
    pub stream: bool,
}

impl Normalized {
    /// The last conversational message's blocks.
    pub fn last_blocks(&self) -> Vec<ContentBlock> {
        self.msgs.last().map(Message::blocks).unwrap_or_default()
    }

    /// The `tool_result` blocks of the last conversational message.
    pub fn tool_results(&self) -> Vec<ToolResult> {
        self.last_blocks()
            .into_iter()
            .filter_map(|b| match b {
                ContentBlock::ToolResult(t) => Some(t),
                _ => None,
            })
            .collect()
    }

    /// Every message, conversational or not (order not preserved across the two).
    pub fn all_msgs(&self) -> impl Iterator<Item = &Message> {
        self.msgs.iter().chain(&self.other_msgs)
    }
}

pub fn normalize_request(mut req: Request, headers: Option<HeaderMap>) -> Normalized {
    let system_text = protocol::system_text_of(&req);
    let (msgs, other_msgs): (Vec<Message>, Vec<Message>) = std::mem::take(&mut req.messages)
        .into_iter()
        .partition(|m| matches!(m.role(), Some("user" | "assistant")));
    Normalized {
        raw_cwd: protocol::extract_cwd(&other_msgs, &system_text),
        interleaved_text: protocol::interleaved_system_text(&other_msgs),
        system_occurrences: crate::sysctx::occurrences(&other_msgs),
        stream: req.stream,
        headers: headers.unwrap_or_default(),
        req,
        system_text,
        msgs,
        other_msgs,
    }
}

#[derive(Debug, Clone)]
pub struct Identity {
    pub parsed: ParsedModel,
    pub eff: Effort,
    pub key: String,
    pub weak: bool,
    pub scope: Scope,
    /// The request opted in to inline images (`metadata.user_id` `image_generation: true`).
    pub opt_in: bool,
    /// The effective image policy; set by `apply_image_policy`, which also folds it into `key`.
    pub image_policy: crate::imagegen::Policy,
}

/// Model, effort and session key; the 400 for an unknown model id.
pub fn resolve_identity(norm: &Normalized) -> Result<Identity, SidecarError> {
    let model = norm.req.model_text();
    let Some(parsed) = protocol::parse_model_id(&model) else {
        let names: Vec<&str> = MODEL_FAMILIES.iter().map(|(n, _)| *n).collect();
        return Err(SidecarError::new(
            400,
            "invalid_request_error",
            format!(
                "unknown model id \"{model}\" — expected one of {} with an optional -low/-medium/-high suffix",
                names.join(", ")
            ),
        ));
    };
    let eff = protocol::resolve_effort(Some(&parsed), &norm.req);
    let first_user = norm.msgs.iter().find(|m| m.role() == Some("user"));
    let first_text = protocol::text_of(first_user.and_then(|m| m.content.as_ref()));
    let SessionKey {
        key,
        weak,
        scope,
        opt_in,
    } = protocol::session_key_of(
        &norm.req,
        &norm.system_text,
        &first_text,
        Some(&norm.headers),
    );
    Ok(Identity {
        parsed,
        eff,
        key,
        weak,
        scope,
        opt_in,
        image_policy: crate::imagegen::Policy::Off,
    })
}

/// Sets the effective image policy and folds it into the session key (`imagegen::key_marker`),
/// so a request whose policy differs from a thread's never reuses, rekeys onto, forks, joins
/// or replays it: every one of those lookups goes through the key.
pub fn apply_image_policy(
    ident: &mut Identity,
    base: crate::imagegen::Setting,
    peer: crate::imagegen::PeerSetting,
    peer_marked: bool,
) {
    let p = crate::imagegen::policy(base, peer, ident.scope, peer_marked, ident.opt_in);
    ident.image_policy = p;
    ident
        .key
        .push_str(crate::imagegen::key_marker(base, peer, ident.scope, p));
}
