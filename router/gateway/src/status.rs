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
use crate::peers::{PeerView, PollState};
use crate::policy::{Policy, LOCAL_PRINCIPAL};
use crate::relay::admit::{authenticate, Source};
use crate::relay::reply::{json_response, typed_error};
use crate::relay::St;
use crate::utility::UtilityKind;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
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

    const ALL: [Reason; 9] = [
        Reason::Disabled,
        Reason::Stale,
        Reason::HostUnreachable,
        Reason::ExclusiveInference,
        Reason::RuntimeUnreachable,
        Reason::Ready,
        Reason::NotObserved,
        Reason::Delegated,
        Reason::StatusUnsupported,
    ];
}

/// The reason a typed 503 `target_unavailable` named: one of ours, or a peer's text that is
/// not one of this router's reasons (relayed as received). `Reason` itself stays the closed
/// set the node view publishes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cause {
    Ours(Reason),
    Other(String),
}

impl Cause {
    /// The cause a 503 body's reason text names; `None` for an empty text.
    pub fn from_text(text: &str) -> Option<Cause> {
        if text.is_empty() {
            return None;
        }
        Some(match Reason::ALL.into_iter().find(|r| r.name() == text) {
            Some(r) => Cause::Ours(r),
            None => Cause::Other(text.to_string()),
        })
    }

    /// The wire text: our reason's name, or the peer's text unchanged.
    pub fn name(&self) -> &str {
        match self {
            Cause::Ours(r) => r.name(),
            Cause::Other(t) => t,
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
    enabled_in(policy, node, t, group_of(policy, node, t).as_deref())
}

/// [`enabled`] with the target's group already looked up (`group_of`).
fn enabled_in(
    policy: Option<&Policy>,
    node: Option<&str>,
    t: &Target,
    group: Option<&str>,
) -> bool {
    let (Some(p), Some(n)) = (policy, node) else {
        return true;
    };
    let Some(slice) = p.enablement.get(n) else {
        return true;
    };
    match group {
        Some(g) => slice.get(g).copied().unwrap_or(true),
        None => slice
            .iter()
            .find(|(k, _)| names_target(t, k))
            .is_none_or(|(_, v)| *v),
    }
}

/// The effective state of one of this node's targets: `disabled`, then `not-observed` (a hosted
/// or unobserved target) or `delegated` (a chained one; eligibility = enablement for both), then
/// `stale` → (host reachable by definition here) → `exclusive-inference` →
/// `runtime-unreachable` → `ready`. An unloaded on-demand llama target is eligible.
/// `host-unreachable` and
/// `status-unsupported` are what a consumer of a *peer* view reports (`peer_reason`).
pub fn effective(
    node: Option<&str>,
    target: &Target,
    policy: Option<&Policy>,
    obs: Option<&Observation>,
    now: SystemTime,
) -> Effective {
    let group = group_of(policy, node, target);
    effective_in(node, target, group.as_deref(), policy, obs, now)
}

/// [`effective`] with the target's group already looked up (a [`TargetIndex`] row).
pub fn effective_in(
    node: Option<&str>,
    target: &Target,
    group: Option<&str>,
    policy: Option<&Policy>,
    obs: Option<&Observation>,
    now: SystemTime,
) -> Effective {
    let on = enabled_in(policy, node, target, group);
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

/// The declarations of one catalog snapshot, indexed: its target list, each target's group
/// on this node, and a `(provider, bare id)` lookup. Only declarations live here; effective
/// state is evaluated per request from the policy, the observation and the clock.
#[derive(Debug)]
pub struct TargetIndex {
    pub targets: Vec<(Target, Option<String>)>,
    by_id: HashMap<(String, String), usize>,
}

impl TargetIndex {
    pub fn new(cat: &Catalog, plan: &Plan, node: Option<&str>) -> TargetIndex {
        let policy = cat.policy.as_deref();
        let targets: Vec<(Target, Option<String>)> = targets(cat, plan)
            .into_iter()
            .map(|t| {
                let g = group_of(policy, node, &t);
                (t, g)
            })
            .collect();
        let by_id = targets
            .iter()
            .enumerate()
            .map(|(i, (t, _))| ((t.provider.clone(), t.bare.clone()), i))
            .collect();
        TargetIndex { targets, by_id }
    }

    /// The first target of `provider` with `kind` that `requested` names (`catalog::names`).
    pub fn find(
        &self,
        provider: &str,
        kind: Option<UtilityKind>,
        requested: &str,
    ) -> Option<&(Target, Option<String>)> {
        let r = requested.trim();
        let stripped = r
            .split_once('/')
            .filter(|(h, _)| h.trim().eq_ignore_ascii_case(provider))
            .map(|(_, rest)| rest.trim());
        [Some(r), stripped]
            .into_iter()
            .flatten()
            .filter_map(|b| self.by_id.get(&(provider.to_string(), b.to_string())))
            .copied()
            .filter(|i| self.targets[*i].0.kind == kind)
            .min()
            .map(|i| &self.targets[i])
    }
}

/// The per-snapshot [`TargetIndex`] slot a `Catalog` carries: filled on first use, never
/// carried by a clone (a clone may be edited into another snapshot).
#[derive(Default)]
pub struct TargetCell(OnceLock<Arc<TargetIndex>>);

impl TargetCell {
    pub fn get_or_init(&self, f: impl FnOnce() -> TargetIndex) -> Arc<TargetIndex> {
        self.0.get_or_init(|| Arc::new(f())).clone()
    }
}

impl Clone for TargetCell {
    fn clone(&self) -> Self {
        TargetCell::default()
    }
}

impl std::fmt::Debug for TargetCell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.get().is_some() {
            "TargetCell(built)"
        } else {
            "TargetCell"
        })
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

/// A known `node-status-v1` field as it arrived: typed when it parses, else carried raw. A view
/// is accepted on its schema marker alone (`crate::peers`), so a wrong-typed known field never
/// rejects it; it is relayed as sent and reads as absent.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Field<T> {
    Typed(T),
    Raw(Value),
}

impl<T> Field<T> {
    pub fn typed(&self) -> Option<&T> {
        match self {
            Field::Typed(t) => Some(t),
            Field::Raw(_) => None,
        }
    }
}

impl<'de, T: for<'a> Deserialize<'a>> Deserialize<'de> for Field<T> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(d)?;
        Ok(T::deserialize(&v).map_or(Field::Raw(v), Field::Typed))
    }
}

fn known<T>(t: T) -> Option<Field<T>> {
    Some(Field::Typed(t))
}

/// Remove `key` from `m` (order of the rest kept), typed when it parses.
fn take<T: for<'a> Deserialize<'a>>(m: &mut Map<String, Value>, key: &str) -> Option<Field<T>> {
    m.shift_remove(key)
        .map(|v| T::deserialize(&v).map_or(Field::Raw(v), Field::Typed))
}

/// Overwrite a known field in place, or append it after the rest when it was absent (the
/// position a JSON insert gave it before the view was typed).
fn overwrite<T: Serialize>(
    slot: &mut Option<Field<T>>,
    extra: &mut Map<String, Value>,
    key: &str,
    v: T,
) {
    match slot {
        Some(f) => *f = Field::Typed(v),
        None => {
            extra.insert(key.into(), json!(v));
        }
    }
}

/// One `node-status-v1` target. Every field is optional on receipt; unknown fields are kept
/// (`extra`, serialized after the known ones).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct TargetView {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<Field<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<Field<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<Field<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tier: Option<Field<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub persona: Option<Field<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<Field<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<Field<bool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eligible: Option<Field<Option<bool>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<Field<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub residency: Option<Field<Option<String>>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl<'de> Deserialize<'de> for TargetView {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let mut m = Map::deserialize(d)?;
        Ok(TargetView {
            id: take(&mut m, "id"),
            provider: take(&mut m, "provider"),
            kind: take(&mut m, "kind"),
            tier: take(&mut m, "tier"),
            persona: take(&mut m, "persona"),
            group: take(&mut m, "group"),
            enabled: take(&mut m, "enabled"),
            eligible: take(&mut m, "eligible"),
            reason: take(&mut m, "reason"),
            residency: take(&mut m, "residency"),
            extra: m,
        })
    }
}

impl TargetView {
    /// The id as a string (`""` when absent or not a string).
    pub fn id(&self) -> &str {
        self.id
            .as_ref()
            .and_then(Field::typed)
            .map_or("", String::as_str)
    }

    /// `Some(reason)` when the target says `eligible: false` (reason `disabled` when unnamed).
    pub fn ineligible(&self) -> Option<&str> {
        (self.eligible == Some(Field::Typed(Some(false)))).then(|| {
            self.reason
                .as_ref()
                .and_then(Field::typed)
                .map_or("disabled", String::as_str)
        })
    }

    /// Unknown: `eligible: null` and `reason`.
    fn mark_unknown(&mut self, reason: &str) {
        overwrite(&mut self.eligible, &mut self.extra, "eligible", None);
        overwrite(
            &mut self.reason,
            &mut self.extra,
            "reason",
            reason.to_string(),
        );
    }
}

/// A `node-status-v1` document: what this node renders and what a peer poll stores. Field
/// order is the wire order; every field is optional on receipt and unknown fields are kept.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeView {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<Field<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node: Option<Field<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<Field<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale: Option<Field<bool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lock: Option<Field<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tiers: Option<Field<Map<String, Value>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub targets: Option<Field<Vec<Field<TargetView>>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub principals: Option<Field<Vec<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy_revision: Option<Field<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog_revision: Option<Field<String>>,
    /// Set by `node_view` (this node's observation age), absent from `node_document`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub age_ms: Option<Field<Option<u64>>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl<'de> Deserialize<'de> for NodeView {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let mut m = Map::deserialize(d)?;
        Ok(NodeView {
            schema: take(&mut m, "schema"),
            node: take(&mut m, "node"),
            observed_at: take(&mut m, "observedAt"),
            stale: take(&mut m, "stale"),
            lock: take(&mut m, "lock"),
            tiers: take(&mut m, "tiers"),
            targets: take(&mut m, "targets"),
            principals: take(&mut m, "principals"),
            policy_revision: take(&mut m, "policyRevision"),
            catalog_revision: take(&mut m, "catalogRevision"),
            age_ms: take(&mut m, "ageMs"),
            extra: m,
        })
    }
}

impl NodeView {
    /// The typed targets (raw entries skipped).
    pub fn targets(&self) -> impl Iterator<Item = &TargetView> {
        self.targets
            .as_ref()
            .and_then(Field::typed)
            .into_iter()
            .flatten()
            .filter_map(Field::typed)
    }

    /// The view as a consumer of a not-fresh peer reports it: every target Unknown, `stale`.
    fn unknown(&self, reason: Reason) -> NodeView {
        let mut v = self.clone();
        if let Some(Field::Typed(ts)) = &mut v.targets {
            for t in ts.iter_mut() {
                if let Field::Typed(t) = t {
                    t.mark_unknown(reason.name());
                }
            }
        }
        overwrite(&mut v.stale, &mut v.extra, "stale", true);
        v
    }
}

fn opt_json<T: Serialize>(f: &Option<Field<T>>) -> Value {
    f.as_ref().map_or(Value::Null, |f| json!(f))
}

/// Render `node-status-v1`.
pub fn node_document(i: &NodeInputs<'_>, now: SystemTime) -> NodeView {
    let policy = i.catalog.policy.as_deref();
    let obs = i.obs;
    let mut tiers = Map::new();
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
    let targets = targets(i.catalog, i.plan)
        .iter()
        .map(|t| {
            let group = group_of(policy, i.node, t);
            let e = effective_in(i.node, t, group.as_deref(), policy, obs, now);
            Field::Typed(TargetView {
                id: known(t.id.clone()),
                provider: known(t.provider.clone()),
                kind: known(t.kind.map_or("chat", UtilityKind::name).to_string()),
                tier: known(t.tier.name().to_string()),
                persona: known(match &t.tier {
                    Tier::Sidecar(p) => Some(p.clone()),
                    _ => None,
                }),
                group: known(group),
                enabled: known(e.enabled),
                eligible: known(e.eligible),
                reason: known(e.reason.name().to_string()),
                residency: known(e.residency.map(str::to_string)),
                extra: Map::new(),
            })
        })
        .collect();
    NodeView {
        schema: known(NODE_SCHEMA.to_string()),
        node: known(i.node.map(str::to_string)),
        observed_at: known(obs.map(|o| iso(o.at))),
        stale: known(
            obs.is_none_or(|o| now.duration_since(o.at).unwrap_or_default() > STALE_AFTER),
        ),
        lock: known(lock),
        tiers: known(tiers),
        targets: known(targets),
        principals: known(i.principals.clone()),
        policy_revision: known(policy.map(|p| p.revision.clone())),
        catalog_revision: known(i.catalog.revision.clone()),
        age_ms: None,
        extra: Map::new(),
    }
}

/// A peer view projected for the fleet document: a view that is not fresh has every target
/// Unknown (`eligible: null`, reason `stale`, or `status-unsupported` for a pre-status peer).
pub fn peer_entry(p: &PeerView) -> Value {
    let view = p.view.as_deref().map(|v| match p.state {
        PollState::Ok => json!(v),
        s => json!(v.unknown(peer_reason(s))),
    });
    json!({
        "node": p.name,
        "source": "peer",
        "state": p.state.name(),
        "ageMs": p.age.map(|a| a.as_millis() as u64),
        "view": view,
    })
}

/// The reason a not-fresh peer view's targets carry.
pub fn peer_reason(state: PollState) -> Reason {
    match state {
        PollState::StatusUnsupported => Reason::StatusUnsupported,
        PollState::Ok => Reason::Ready,
        _ => Reason::Stale,
    }
}

/// Render `fleet-status-v1`: the own view first, then each configured peer.
pub fn fleet_document(own: NodeView, peers: &[PeerView], now: SystemTime) -> Value {
    let stale = own.stale.as_ref().and_then(Field::typed) == Some(&true);
    let mut nodes = vec![json!({
        "node": opt_json(&own.node),
        "source": "self",
        "state": if stale { "stale" } else { "ok" },
        "ageMs": opt_json(&own.age_ms),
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

pub fn node_view(st: &AppState) -> NodeView {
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
    v.age_ms = known(obs.map(|o| now.duration_since(o.at).unwrap_or_default().as_millis() as u64));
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
        Ok(_) => json_response(200, &json!(node_view(&st))),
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
