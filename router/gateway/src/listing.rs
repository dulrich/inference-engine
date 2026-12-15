//! `/v1/models` (with the peer merge) and `/health`.

use crate::auth::Caller;
use crate::catalog::Catalog;
use crate::clients::ScopeRef;
use crate::config::Provider;
use crate::effort::{Effort, Efforts};
use crate::relay::admit::authenticate;
use crate::relay::reply::json_response;
use crate::relay::upstream::hdr;
use crate::relay::{Route, Source, St};
use crate::utility::UtilityKind;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;
use serde_json::{json, Value};
use std::time::SystemTime;

/// One `/v1/models` entry before rendering.
struct ListEntry {
    id: String,
    display: String,
    owner: String,
    limit: Option<u64>,
    kind: Option<UtilityKind>,
    /// Serving node (`node`): this node's `nodeName`, or the peer's configured name.
    node: Option<String>,
    /// Every node serving the id, with its own limit, when more than one does (`nodes`).
    nodes: Vec<(String, Option<u64>)>,
    /// A consumer label row (`label: true`, `effort`): `Some(effort)`.
    label: Option<Option<String>>,
    /// `efforts` (`None` = semantics unknown: no key).
    efforts: Option<Efforts>,
}

impl ListEntry {
    fn extra(&self, mut v: Value) -> Value {
        if let Some(n) = self.limit {
            v["max_input_tokens"] = json!(n);
        }
        if let Some(k) = self.kind {
            v["kind"] = json!(k.name());
        }
        if let Some(n) = &self.node {
            v["node"] = json!(n);
        }
        if let Some(e) = &self.label {
            v["label"] = json!(true);
            v["effort"] = json!(e);
        }
        if let Some(e) = &self.efforts {
            v["efforts"] = e.to_json();
        }
        if self.nodes.len() > 1 {
            v["nodes"] = Value::Array(
                self.nodes
                    .iter()
                    .map(|(n, l)| {
                        let mut e = json!({"node": n});
                        if let Some(l) = l {
                            e["max_input_tokens"] = json!(l);
                        }
                        e
                    })
                    .collect(),
            );
        }
        v
    }
}

/// `/v1/models`, Anthropic or OpenAI list format. A local client gets every catalog id, then
/// the utility ids, then the ids only peers serve (merged, one entry per id naming the first
/// serving node in routing order, `nodes` listing every node with its limit). A peer key gets
/// what this node serves itself (its local llama provider's ids and its utility ids) plus the
/// providers its `allowProviders` names that a relay can reach (`federation::peer_listable`)
/// — never caller-OAuth passthrough, chain or peer-learned ids (no transitive advertising).
pub async fn models(State(st): St, src: Source, headers: HeaderMap) -> Response {
    let caller = match authenticate(&st, &headers, &src) {
        Ok(c) => c,
        Err(r) => return r,
    };
    // Claude Code sends `anthropic-version`/`anthropic-beta`; anything else gets the OpenAI list.
    let anthropic =
        hdr(&headers, "anthropic-version").is_some() || hdr(&headers, "anthropic-beta").is_some();
    let cat = st.catalog.snapshot();
    let peer = match caller {
        Caller::Peer(i) => Some(i),
        _ => None,
    };
    let peer_view = peer.is_some();
    // A named client sees only its scope, never a caller-OAuth passthrough provider.
    let client = match caller {
        Caller::Client(i) => Some(&st.settings.clients[i]),
        _ => None,
    };
    // The serving policy's `allow` row narrows a local or client caller's list (never a peer's).
    let allowed = |id: &str| peer_view || crate::federation::caller_allows(&st, &cat, caller, id);
    let hidden = |p: &crate::config::Provider, id: &str| {
        let local = ScopeRef::Local {
            providers: &[p],
            id,
        };
        client.is_some_and(|c| !c.in_scope(local)) || !allowed(id)
    };
    let node = st.settings.node_name.clone();
    let mut list: Vec<ListEntry> = Vec::new();
    let push = |list: &mut Vec<ListEntry>, e: ListEntry| {
        if !list.iter().any(|x| x.id == e.id) {
            list.push(e);
        }
    };
    for p in &cat.providers {
        if peer.is_some_and(|i| !crate::federation::peer_listable(&st, i, p)) {
            continue;
        }
        for m in p.models.iter().filter(|m| !m.is_empty()) {
            if hidden(p, &format!("{}/{m}", p.name)) {
                continue;
            }
            let e = ListEntry {
                id: format!("{}/{m}", p.name),
                display: m.clone(),
                owner: p.name.clone(),
                limit: None,
                kind: None,
                node: node.clone(),
                nodes: Vec::new(),
                label: None,
                efforts: row_efforts(&cat, p, m),
            };
            push(&mut list, e);
        }
    }
    // Utility ids after the catalog ids (additive), each with its kind and declared limit.
    for (p, e) in &cat.utility.entries {
        if hidden(p, &format!("{}/{}", p.name, e.id)) {
            continue;
        }
        let entry = ListEntry {
            id: format!("{}/{}", p.name, e.id),
            display: e.id.clone(),
            owner: p.name.clone(),
            limit: e.max_input_tokens.map(std::num::NonZeroU64::get),
            kind: Some(e.kind),
            node: node.clone(),
            nodes: Vec::new(),
            label: None,
            efforts: None,
        };
        push(&mut list, entry);
    }
    if !peer_view {
        let me = node.clone().unwrap_or_else(|| "local".into());
        for (i, models) in st.peers.advertised() {
            let name = st.peers.configs[i].name.clone();
            for m in models {
                let remote = ScopeRef::Remote {
                    id: &m.id,
                    via: None,
                };
                if client.is_some_and(|c| !c.in_scope(remote)) || !allowed(&m.id) {
                    continue;
                }
                let kind = m.kind;
                if let Some(e) = list.iter_mut().find(|e| e.id == m.id) {
                    if e.nodes.is_empty() {
                        let first = e.node.clone().unwrap_or_else(|| me.clone());
                        e.nodes.push((first, e.limit));
                    }
                    e.nodes.push((name.clone(), m.max_input_tokens));
                    // One id from several sources: any unknown source makes it unknown.
                    e.efforts = match (&e.efforts, &m.efforts) {
                        (Some(a), Some(b)) => Some(a.merge(b)),
                        _ => None,
                    };
                    continue;
                }
                let (owner, display) = match m.id.split_once('/') {
                    Some((o, d)) => (o.to_string(), d.to_string()),
                    None => (name.clone(), m.id.clone()),
                };
                list.push(ListEntry {
                    id: m.id,
                    display,
                    owner,
                    limit: m.max_input_tokens,
                    kind,
                    node: Some(name.clone()),
                    nodes: vec![(name.clone(), m.max_input_tokens)],
                    label: None,
                    efforts: m.efforts,
                });
            }
        }
    }
    // Consumer labels (additive, after every raw id): the non-tombstoned labels the caller's
    // `allow` row admits; a named client sees a label only when one of its refs is in its
    // ceiling. Never listed to a peer key (peer advertisement stays declaration-based).
    if let (false, Some(pol)) = (peer_view, cat.policy.as_deref()) {
        for (id, l) in pol.labels.iter().filter(|(_, l)| !l.tombstone) {
            if !allowed(id) || list.iter().any(|e| &e.id == id) {
                continue;
            }
            let kind = l
                .targets
                .iter()
                .find_map(|r| cat.utility.lookup(&r.id).map(|(_, e)| e.kind));
            // The route the label is served on: the request's scope decision per ref.
            let route = match kind {
                Some(UtilityKind::Embedding) => Route::Embeddings,
                Some(UtilityKind::Rerank) => Route::Rerank,
                None => Route::Messages,
            };
            let in_scope = |c| {
                l.targets
                    .iter()
                    .any(|r| crate::federation::ref_in_scope(&st, &cat, c, route, r))
            };
            if client.is_some_and(|c| !in_scope(c)) {
                continue;
            }
            list.push(ListEntry {
                id: id.clone(),
                display: l.name.clone(),
                owner: "label".into(),
                limit: None,
                kind,
                node: None,
                nodes: Vec::new(),
                label: Some(l.effort.clone()),
                efforts: label_efforts(&cat, st.settings.node_name.as_deref(), l),
            });
        }
    }
    let body = if anthropic {
        json!({
            "data": list.iter().map(|e| e.extra(json!({"created_at": "1970-01-01T00:00:00Z", "display_name": e.display, "id": e.id, "type": "model"}))).collect::<Vec<_>>(),
            "first_id": list.first().map(|e| e.id.clone()),
            "has_more": false,
            "last_id": list.last().map(|e| e.id.clone()),
        })
    } else {
        json!({"object": "list", "data": list.iter().map(|e| e.extra(json!({"id": e.id, "object": "model", "created": 0, "owned_by": e.owner}))).collect::<Vec<_>>()})
    };
    json_response(200, &body)
}

/// A catalog row's `efforts`: a native-messages (`claude-local`) row from its `effortKwargs`; a
/// codex row from the codex model file (bare id listed there: its levels and default; a
/// `-low`/`-medium`/`-high` suffix id of a catalog bare id: that one level, `effortOf` the bare
/// id). Everything else (`unlisted` codex ids, no file, other providers) is unknown.
fn row_efforts(cat: &Catalog, p: &Provider, m: &str) -> Option<Efforts> {
    if p.native_messages {
        return Some(crate::effort::local_efforts(p.effort_kwargs.get(m)));
    }
    if !cat.codex.knows_provider(&p.name) {
        return None;
    }
    if let Some(x) = cat.codex.model(&p.name, m) {
        return Some(Efforts {
            levels: x.efforts.clone(),
            thinking_off: false,
            default: Some(x.default.clone()),
            effort_of: None,
        });
    }
    ["low", "medium", "high"].into_iter().find_map(|s| {
        let bare = m.strip_suffix(s)?.strip_suffix('-')?;
        p.models.iter().any(|x| x == bare).then(|| Efforts {
            levels: vec![s.to_string()],
            thinking_off: false,
            default: None,
            effort_of: Some(format!("{}/{bare}", p.name)),
        })
    })
}

/// A label row's `efforts`: `levels: [<pinned>]` only when every target is on this node and
/// delivery of the pinned level is established there (a `claude-local` row for it, or a codex
/// bare id whose listed set contains it); otherwise unknown.
fn label_efforts(cat: &Catalog, node: Option<&str>, l: &crate::policy::Label) -> Option<Efforts> {
    let level = l.effort.as_deref()?;
    let parsed = Effort::parse_requestable(level)?;
    if l.targets.is_empty() {
        return None;
    }
    for r in &l.targets {
        if node != Some(r.node.as_str()) {
            return None;
        }
        let id = r.id.trim();
        let (p, m) = cat
            .providers
            .iter()
            .find_map(|p| {
                p.models
                    .iter()
                    .find(|m| crate::catalog::prefixed(&p.name, m, id))
                    .map(|m| (p, m))
            })
            .or_else(|| {
                cat.providers
                    .iter()
                    .find_map(|p| p.models.iter().find(|m| *m == id).map(|m| (p, m)))
            })?;
        let established = if p.native_messages {
            p.effort_kwargs
                .get(m)
                .and_then(|rows| crate::effort::row_for(rows, parsed))
                .is_some()
        } else {
            cat.codex
                .model(&p.name, m)
                .is_some_and(|x| x.efforts.iter().any(|e| e == level))
        };
        if !established {
            return None;
        }
    }
    Some(Efforts {
        levels: vec![level.to_string()],
        thinking_off: false,
        default: None,
        effort_of: None,
    })
}

/// Unauthenticated liveness, plus the live catalog revision, the last reload rejection, and
/// the generation identity: `activation` (instance name, `unmanaged` outside a unit) and `build`.
pub async fn health(State(st): St) -> Response {
    let mut v = json!({
        "status": "ok",
        "timestamp": iso_now(),
        "catalogRevision": st.catalog.snapshot().revision,
        "catalogError": st.catalog.error(),
        "activation": st.settings.activation,
        "build": env!("FLEET_BUILD_ID"),
        "telemetry": st.telemetry.status(),
    });
    // Serving policy (additive, only when GATEWAY_POLICY_PATH selects one).
    if st.catalog.has_policy() {
        let pol = st.catalog.snapshot().policy.clone();
        v["policyRevision"] = json!(pol.as_ref().map(|p| p.revision.clone()));
        v["policyError"] = json!(st.catalog.policy_error());
        v["policyWarnings"] = json!(pol.map(|p| p.warnings.clone()).unwrap_or_default());
    }
    // Federation (additive, only when peers are configured): name, state, age, id count.
    if !st.peers.is_empty() {
        v["peers"] = st.peers.health();
    }
    json_response(200, &v)
}

fn iso_now() -> String {
    crate::telemetry::sink::iso8601(SystemTime::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_timestamp_shape() {
        let t = iso_now();
        assert_eq!(t.len(), 24);
        assert!(t.ends_with('Z') && t.as_bytes()[10] == b'T');
    }
}
