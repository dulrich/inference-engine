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
    /// The id is not in the fallback table and the persona's discovery had not finished at
    /// admission: `finalize_model` admits or refuses it.
    pub pending_model: bool,
    pub eff: Effort,
    /// The session key, with the effective image policy's marker already folded in.
    pub key: String,
    pub weak: bool,
    pub scope: Scope,
    /// The request opted in to inline images (`metadata.user_id` `image_generation: true`).
    pub opt_in: bool,
    /// The request arrived through a router peer link (the router-set mark; never client-set,
    /// the router strips any inbound copy).
    pub peer_marked: bool,
    /// The effective image policy (`imagegen::policy`).
    pub image_policy: crate::imagegen::Policy,
}

/// The 400 for a model id neither the fallback table nor the persona's discovery knows.
pub fn unknown_model(model: &str) -> SidecarError {
    let names: Vec<&str> = MODEL_FAMILIES.iter().map(|(n, _)| *n).collect();
    SidecarError::new(
        400,
        "invalid_request_error",
        format!(
            "unknown model id \"{model}\" — expected one of {} with an optional -low/-medium/-high suffix",
            names.join(", ")
        ),
    )
}

/// What the persona's discovery offers at admission.
#[derive(Debug, Clone, Copy)]
pub enum Discovered<'a> {
    /// Finished for the current child: the list, or `None` when it failed.
    Done(Option<&'a protocol::ModelList>),
    /// Not finished yet (no child, booting, or `model/list` in flight).
    NotYet,
}

/// Model, effort, effective image policy and session key in one pass; the 400 for an unknown
/// model id. The policy is folded into the key (`imagegen::key_marker`), so a request whose
/// policy differs from a thread's never reuses, rekeys onto, forks, joins or replays it:
/// every one of those lookups goes through the key.
///
/// A table or suffixed id is admitted at once. Any other id is refused only when the
/// discovery is `Done` without it; while it is `NotYet` the identity is admitted with
/// `pending_model` set and `finalize_model` decides once the discovery has finished.
pub fn resolve_identity(
    norm: &Normalized,
    base: crate::imagegen::Setting,
    peer: crate::imagegen::PeerSetting,
    found: Discovered<'_>,
) -> Result<Identity, SidecarError> {
    let model = norm.req.model_text();
    let list = match found {
        Discovered::Done(l) => l,
        Discovered::NotYet => None,
    };
    let (parsed, pending_model) = match protocol::parse_model_id_in(&model, list) {
        Some(p) => (p, false),
        None => match found {
            Discovered::NotYet if !model.trim().is_empty() => {
                let id = model.trim();
                let bare = id.rsplit_once('/').map_or(id, |(_, b)| b);
                let p = ParsedModel {
                    model: bare.into(),
                    effort: String::new(),
                    effort_source: protocol::EffortSource::Default,
                };
                (p, true)
            }
            _ => return Err(unknown_model(&model)),
        },
    };
    let caps = list.and_then(|l| l.get(&parsed.model));
    let (eff, _) = protocol::resolve_effort_in(Some(&parsed), &norm.req, caps);
    let first_user = norm.msgs.iter().find(|m| m.role() == Some("user"));
    let first_text = protocol::text_of(first_user.and_then(|m| m.content.as_ref()));
    let SessionKey {
        mut key,
        weak,
        scope,
        opt_in,
    } = protocol::session_key_of(
        &norm.req,
        &norm.system_text,
        &first_text,
        Some(&norm.headers),
    );
    let peer_marked = norm
        .headers
        .contains_key(crate::imagegen::PEER_ORIGIN_HEADER);
    let image_policy = crate::imagegen::policy(base, peer, scope, peer_marked, opt_in);
    key.push_str(crate::imagegen::key_marker(base, peer, scope, image_policy));
    Ok(Identity {
        parsed,
        pending_model,
        eff,
        key,
        weak,
        scope,
        opt_in,
        peer_marked,
        image_policy,
    })
}

/// Final model and effort once the persona is up: a pending id is admitted iff the finished
/// discovery lists it; every id's effort resolves against its discovered capabilities when
/// present (pass-through, clamp down, listed default), else the fallback. `Some(requested)`
/// in the second value when the level was clamped.
pub fn finalize_model(
    norm: &Normalized,
    ident: &mut Identity,
    list: Option<&protocol::ModelList>,
) -> Result<Option<String>, SidecarError> {
    let model = norm.req.model_text();
    if ident.pending_model {
        ident.parsed =
            protocol::parse_model_id_in(&model, list).ok_or_else(|| unknown_model(&model))?;
        ident.pending_model = false;
    }
    let caps = list.and_then(|l| l.get(&ident.parsed.model));
    let (eff, clamped) = protocol::resolve_effort_in(Some(&ident.parsed), &norm.req, caps);
    ident.eff = eff;
    Ok(clamped)
}
