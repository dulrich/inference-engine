//! Effective state and the status API (plan `inference-console-serving-views` WP-2).
//!
//! [`effective`] is the one function that turns a target, the policy snapshot and the latest
//! observation into `{enabled, eligible, reason, residency}`; status uses it here and request
//! routing (WP-3) uses the same function. `GET /v1/serving/node` serves this node's
//! `node-status-v1` (local and peer keys), `GET /v1/serving/status` the `fleet-status-v1`
//! (local key only): the own view plus each peer's last view with its age. The active
//! generation also writes the fleet document to `<ROUTER_TELEMETRY_DIR>/fleet-status.json`.

use crate::app::AppState;
use crate::auth::Caller;
use crate::catalog::{names, Catalog};
use crate::config::Credential;
use crate::observe::{Observation, Plan, STALE_AFTER};
use crate::peers::PeerView;
use crate::policy::{Policy, LOCAL_PRINCIPAL};
use crate::relay::admit::{authenticate, Source};
use crate::relay::reply::{json_response, typed_error};
use crate::relay::St;
use crate::utility::UtilityKind;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

pub const NODE_SCHEMA: &str = crate::peers::NODE_VIEW_SCHEMA;
pub const FLEET_SCHEMA: &str = "fleet-status-v1";

/// How a target's runtime is observed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Tier {
    /// This node's llama tier (llama-swap, HIP, Strata; utility embed/rerank): lock-covered.
    Llama,
    /// The co-located codex sidecar, persona named.
    Sidecar(String),
    /// Behind a chained `upstream-gateway` provider: the remote router enforces.
    Delegated,
    /// Hosted (OpenRouter, the `anthropic` passthrough) or a tier this node does not observe.
    NotObserved,
}

impl Tier {
    pub fn name(&self) -> &'static str {
        match self {
            Tier::Llama => "llama",
            Tier::Sidecar(_) => "sidecar",
            Tier::Delegated => "delegated",
            Tier::NotObserved => "not-observed",
        }
    }
}

/// One configured target of this node: a served id of one provider.
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    /// `provider/id`.
    pub id: String,
    pub provider: String,
    pub bare: String,
    /// `None` = chat.
    pub kind: Option<UtilityKind>,
    pub tier: Tier,
}

/// The closed reason set, in precedence order (`Ready` last).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    Disabled,
    Stale,
    HostUnreachable,
    ExclusiveInference,
    RuntimeUnreachable,
    Ready,
    NotObserved,
    Delegated,
    StatusUnsupported,
}

impl Reason {
    pub fn name(self) -> &'static str {
        match self {
            Reason::Disabled => "disabled",
            Reason::Stale => "stale",
            Reason::HostUnreachable => "host-unreachable",
            Reason::ExclusiveInference => "exclusive-inference",
            Reason::RuntimeUnreachable => "runtime-unreachable",
            Reason::Ready => "ready",
            Reason::NotObserved => "not-observed",
            Reason::Delegated => "delegated",
            Reason::StatusUnsupported => "status-unsupported",
        }
    }
}

/// A target's effective state. `eligible: None` = Unknown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Effective {
    pub enabled: bool,
    pub eligible: Option<bool>,
    pub reason: Reason,
    /// `resident`/`unloaded` for an observed llama target, else `None`.
    pub residency: Option<&'static str>,
}

/// Every configured target of the catalog snapshot: catalog ids, then utility ids, each
/// classified by its provider against the observation plan.
pub fn targets(cat: &Catalog, plan: &Plan) -> Vec<Target> {
    let tier = |p: &crate::config::Provider| {
        if p.credential == Credential::UpstreamGateway {
            Tier::Delegated
        } else if p.self_served() && plan.llama.is_some() {
            Tier::Llama
        } else if let Some(persona) = plan.persona_of(&p.name) {
            Tier::Sidecar(persona.to_string())
        } else {
            Tier::NotObserved
        }
    };
    let mut out: Vec<Target> = Vec::new();
    let mut push = |t: Target| {
        if !out.iter().any(|x| x.id == t.id) {
            out.push(t);
        }
    };
    for p in &cat.providers {
        for m in p.models.iter().filter(|m| !m.is_empty()) {
            let bare = m
                .split_once('/')
                .filter(|(h, _)| h.eq_ignore_ascii_case(&p.name))
                .map_or(m.as_str(), |(_, r)| r);
            push(Target {
                id: format!("{}/{bare}", p.name),
                provider: p.name.clone(),
                bare: bare.to_string(),
                kind: None,
                tier: tier(p),
            });
        }
    }
    for (p, e) in &cat.utility.entries {
        push(Target {
            id: format!("{}/{}", p.name, e.id),
            provider: p.name.clone(),
            bare: e.id.clone(),
            kind: Some(e.kind),
            tier: tier(p),
        });
    }
    out
}

fn names_target(t: &Target, member: &str) -> bool {
    names(&t.provider, &t.bare, member)
}

/// The target's model group on `node` (`policy.models`); `None` = its own group.
pub fn group_of(policy: Option<&Policy>, node: Option<&str>, t: &Target) -> Option<String> {
    let (p, node) = (policy?, node?);
    p.models
        .iter()
        .find(|(_, nodes)| {
            nodes
                .get(node)
                .is_some_and(|ids| ids.iter().any(|m| names_target(t, m)))
        })
        .map(|(g, _)| g.clone())
}

/// Enablement for node × group (a target in no group is its own group, keyed by its id);
/// no policy, no slice or no row = enabled.
pub fn enabled(policy: Option<&Policy>, node: Option<&str>, t: &Target) -> bool {
    let (Some(p), Some(n)) = (policy, node) else {
        return true;
    };
    let Some(slice) = p.enablement.get(n) else {
        return true;
    };
    match group_of(policy, node, t) {
        Some(g) => slice.get(&g).copied().unwrap_or(true),
        None => slice
            .iter()
            .find(|(k, _)| names_target(t, k))
            .is_none_or(|(_, v)| *v),
    }
}

/// The effective state of one of this node's targets: `disabled` → `stale` → (host reachable
/// by definition here) → `exclusive-inference` → `runtime-unreachable` → `ready`; a hosted or
/// unobserved target is `not-observed` and a chained one `delegated` (eligibility = enablement
/// for both). An unloaded on-demand llama target is eligible. `host-unreachable` and
/// `status-unsupported` are what a consumer of a *peer* view reports (`peer_reason`).
pub fn effective(
    node: Option<&str>,
    target: &Target,
    policy: Option<&Policy>,
    obs: Option<&Observation>,
    now: SystemTime,
) -> Effective {
    let on = enabled(policy, node, target);
    let state = |eligible: Option<bool>, reason: Reason| Effective {
        enabled: on,
        eligible,
        reason,
        residency: None,
    };
    if !on {
        return state(Some(false), Reason::Disabled);
    }
    match &target.tier {
        Tier::NotObserved => return state(Some(true), Reason::NotObserved),
        Tier::Delegated => return state(Some(true), Reason::Delegated),
        _ => {}
    }
    let Some(obs) = obs.filter(|o| now.duration_since(o.at).unwrap_or_default() <= STALE_AFTER)
    else {
        return state(None, Reason::Stale);
    };
    match &target.tier {
        Tier::Llama => {
            if obs.lock.as_ref().and_then(|l| l.held) == Some(true) {
                return state(Some(false), Reason::ExclusiveInference);
            }
            match obs.llama.as_ref().filter(|l| l.reachable) {
                None => state(Some(false), Reason::RuntimeUnreachable),
                Some(l) => Effective {
                    residency: Some(if l.is_resident(&target.bare) {
                        "resident"
                    } else {
                        "unloaded"
                    }),
                    ..state(Some(true), Reason::Ready)
                },
            }
        }
        Tier::Sidecar(persona) => {
            let up = obs
                .sidecar
                .as_ref()
                .filter(|s| s.reachable)
                .and_then(|s| s.personas.get(persona))
                .copied()
                == Some(true);
            if up {
                state(Some(true), Reason::Ready)
            } else {
                state(Some(false), Reason::RuntimeUnreachable)
            }
        }
        Tier::NotObserved | Tier::Delegated => unreachable!("returned above"),
    }
}

fn iso(t: SystemTime) -> String {
    crate::telemetry::sink::iso8601(t)
}

/// Everything a `node-status-v1` document is rendered from (pure; the fixtures test builds it).
pub struct NodeInputs<'a> {
    pub node: Option<&'a str>,
    pub catalog: &'a Catalog,
    pub plan: &'a Plan,
    pub obs: Option<&'a Observation>,
    pub principals: Vec<String>,
}

/// Render `node-status-v1`.
pub fn node_document(i: &NodeInputs<'_>, now: SystemTime) -> Value {
    let policy = i.catalog.policy.as_deref();
    let obs = i.obs;
    let mut tiers = serde_json::Map::new();
    if i.plan.llama.is_some() {
        let l = obs.and_then(|o| o.llama.as_ref());
        tiers.insert(
            "llama".into(),
            json!({
                "reachable": l.is_some_and(|l| l.reachable),
                "resident": l.map(|l| l.resident.iter().map(|r| json!({"key": r.key, "state": r.state, "aliases": r.aliases})).collect::<Vec<_>>()).unwrap_or_default(),
                "unmatched": l.map(|l| l.unmatched.clone()).unwrap_or_default(),
                "error": l.and_then(|l| l.error.clone()),
            }),
        );
    }
    if i.plan.onnx.is_some() {
        let o = obs.and_then(|o| o.onnx.as_ref());
        tiers.insert(
            "onnx".into(),
            json!({
                "reachable": o.is_some_and(|o| o.reachable),
                "resident": o.map(|o| o.loaded.clone()).unwrap_or_default(),
                "error": o.and_then(|o| o.error.clone()),
            }),
        );
    }
    if i.plan.sidecar.is_some() {
        let s = obs.and_then(|o| o.sidecar.as_ref());
        tiers.insert(
            "sidecar".into(),
            json!({
                "reachable": s.is_some_and(|s| s.reachable),
                "personas": s.map(|s| json!(s.personas)).unwrap_or(json!({})),
                "error": s.and_then(|s| s.error.clone()),
            }),
        );
    }
    let lock = match (&i.plan.lock, obs.and_then(|o| o.lock.as_ref())) {
        (None, _) => Value::Null,
        (Some(_), None) => json!({"held": null, "method": null}),
        (Some(_), Some(l)) => json!({"held": l.held, "method": l.method}),
    };
    let targets: Vec<Value> = targets(i.catalog, i.plan)
        .iter()
        .map(|t| {
            let e = effective(i.node, t, policy, obs, now);
            json!({
                "id": t.id,
                "provider": t.provider,
                "kind": t.kind.map_or("chat", UtilityKind::name),
                "tier": t.tier.name(),
                "persona": match &t.tier { Tier::Sidecar(p) => Some(p.clone()), _ => None },
                "group": group_of(policy, i.node, t),
                "enabled": e.enabled,
                "eligible": e.eligible,
                "reason": e.reason.name(),
                "residency": e.residency,
            })
        })
        .collect();
    json!({
        "schema": NODE_SCHEMA,
        "node": i.node,
        "observedAt": obs.map(|o| iso(o.at)),
        "stale": obs.is_none_or(|o| now.duration_since(o.at).unwrap_or_default() > STALE_AFTER),
        "lock": lock,
        "tiers": tiers,
        "targets": targets,
        "principals": i.principals,
        "policyRevision": policy.map(|p| p.revision.clone()),
        "catalogRevision": i.catalog.revision,
    })
}

/// A peer view projected for the fleet document: a view that is not fresh has every target
/// Unknown (`eligible: null`, reason `stale`, or `status-unsupported` for a pre-status peer).
pub fn peer_entry(p: &PeerView) -> Value {
    let fresh = p.state == "ok";
    let view = p.view.clone().map(|mut v| {
        if !fresh {
            let reason = peer_reason(p.state).name();
            if let Some(ts) = v.get_mut("targets").and_then(Value::as_array_mut) {
                for t in ts {
                    t["eligible"] = Value::Null;
                    t["reason"] = json!(reason);
                }
            }
            v["stale"] = json!(true);
        }
        v
    });
    json!({
        "node": p.name,
        "source": "peer",
        "state": p.state,
        "ageMs": p.age.map(|a| a.as_millis() as u64),
        "view": view,
    })
}

/// The reason a not-fresh peer view's targets carry.
pub fn peer_reason(state: &str) -> Reason {
    match state {
        "status-unsupported" => Reason::StatusUnsupported,
        "ok" => Reason::Ready,
        _ => Reason::Stale,
    }
}

/// Render `fleet-status-v1`: the own view first, then each configured peer.
pub fn fleet_document(own: Value, peers: &[PeerView], now: SystemTime) -> Value {
    let mut nodes = vec![json!({
        "node": own.get("node").cloned().unwrap_or(Value::Null),
        "source": "self",
        "state": if own["stale"] == json!(true) { "stale" } else { "ok" },
        "ageMs": own.get("ageMs").cloned().unwrap_or(Value::Null),
        "view": own,
    })];
    nodes.extend(peers.iter().map(peer_entry));
    json!({
        "schema": FLEET_SCHEMA,
        "generatedAt": iso(now),
        "staleAfterMs": STALE_AFTER.as_millis() as u64,
        "nodes": nodes,
    })
}

/// This router's principals: `local` plus its `clients[]` names (never keys).
fn principals(st: &AppState) -> Vec<String> {
    std::iter::once(LOCAL_PRINCIPAL.to_string())
        .chain(st.settings.clients.iter().map(|c| c.name.clone()))
        .collect()
}

pub fn node_view(st: &AppState) -> Value {
    let cat = st.catalog.snapshot();
    let obs = st.observer.latest();
    let now = SystemTime::now();
    let mut v = node_document(
        &NodeInputs {
            node: st.settings.node_name.as_deref(),
            catalog: &cat,
            plan: &st.observer.plan,
            obs: obs.as_deref(),
            principals: principals(st),
        },
        now,
    );
    v["ageMs"] =
        json!(obs.map(|o| now.duration_since(o.at).unwrap_or_default().as_millis() as u64));
    v
}

pub fn fleet_view(st: &AppState) -> Value {
    fleet_document(node_view(st), &st.peers.views(), SystemTime::now())
}

fn forbidden(msg: &str) -> Response {
    json_response(
        403,
        &typed_error(msg, "permission_error", Some("status_scope")),
    )
}

/// `GET /v1/serving/node`: local and peer keys; a named client is 403.
pub async fn node(State(st): St, src: Source, headers: HeaderMap) -> Response {
    match authenticate(&st, &headers, &src) {
        Err(r) => r,
        Ok(Caller::Client(_)) => forbidden("The node view is not available to named clients."),
        Ok(_) => json_response(200, &node_view(&st)),
    }
}

/// `GET /v1/serving/status`: the local key only.
pub async fn status(State(st): St, src: Source, headers: HeaderMap) -> Response {
    match authenticate(&st, &headers, &src) {
        Err(r) => r,
        Ok(Caller::Local) => json_response(200, &fleet_view(&st)),
        Ok(_) => forbidden("The fleet status is available to the local key only."),
    }
}

/// One loop iteration: observe, then publish the fleet document when the fence allows.
pub async fn tick(st: &AppState) {
    st.observer.tick(&st.client).await;
    publish(st);
}

/// Write `fleet-status.json` when a status dir is configured and this generation may publish.
/// Fail-open: a failed write is one stderr line and never affects serving.
pub fn publish(st: &AppState) -> bool {
    let Some(dir) = st.observer.env.status_dir.as_deref() else {
        return false;
    };
    if !st.observer.may_publish(&st.settings.activation) {
        return false;
    }
    match crate::observe::write_status_file(dir, &fleet_view(st)) {
        Ok(()) => true,
        Err(e) => {
            eprintln!("inference-router: fleet-status write failed: {e}");
            false
        }
    }
}

/// The background observation loop (one per serving process).
pub fn spawn_loop(st: &Arc<AppState>) {
    let st = st.clone();
    let every: Duration = st.observer.env.interval;
    tokio::spawn(async move {
        loop {
            tick(&st).await;
            tokio::time::sleep(every).await;
        }
    });
}
