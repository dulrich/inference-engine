//! The federation decision and the peer relay (plan `inference-federation`): peer scope,
//! where a request is served, and the relay to the peers that advertise an id.

use crate::app::AppState;
use crate::auth::Caller;
use crate::catalog::{names, Catalog, Classified, Local};
use crate::clients::ScopeRef;
use crate::peers::SCOPE_CODE;
use crate::policy::{Label, LOCAL_PRINCIPAL};
use crate::relay::admit::Admitted;
use crate::relay::reply::{json_response, refuse, typed_error};
use crate::relay::tap::{relay_stream, Guard};
use crate::relay::upstream::{
    attempt, classify_503, failure, into_upstream, prepare, relay_headers, send_once, Typed503,
    UpstreamResponse,
};
use crate::relay::{fallthrough, relay_one, serve_local, Ask, Route, Served, Yielded};
use crate::routing::{self, Attempt, Candidate, Leg, Target};
use crate::status;
use crate::telemetry::OutcomeKind;
use crate::utility::UtilityKind;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

/// Where a request is served: here (with the peers a local connect failure falls to), relayed
/// to the peers that advertise it, or nowhere right now (the typed 503 and its reason).
pub(crate) enum Federated {
    Local { fallback: Vec<(usize, String)> },
    Peers(Vec<(usize, String)>),
    Unavailable(String),
}

/// A provider a peer key may reach: this node's own local llama provider (native-messages
/// leg), or one the config allows that peer, never an `upstream-gateway` chain.
fn peer_may_use(st: &AppState, peer: usize, p: &crate::config::Provider) -> bool {
    if p.credential == crate::config::Credential::UpstreamGateway {
        return false;
    }
    p.self_served()
        || st.peers.configs[peer]
            .allow_providers
            .iter()
            .any(|a| a.eq_ignore_ascii_case(&p.name))
}

/// A provider a peer's `/v1/models` view lists: one `peer_may_use` admits (the single
/// provider-scope predicate) **and** one a peer relay can reach — never a caller-OAuth
/// passthrough provider, because a relayed request carries no caller OAuth.
pub(crate) fn peer_listable(st: &AppState, peer: usize, p: &crate::config::Provider) -> bool {
    peer_may_use(st, peer, p) && p.credential != crate::config::Credential::CallerOauthPassthrough
}

/// The per-route peer scope rule. Utility routes: a declared utility id (of either kind; the
/// other kind is the local `wrong_route`). Messages family: a local refusal (`wrong_route`,
/// protocol; no upstream call), or at least one callable target, every one peer-usable.
/// `/v1/systemone`: never.
fn in_peer_scope(st: &AppState, peer: usize, route: Route, cls: &Classified) -> bool {
    let targets = match (&cls.local, route) {
        (_, Route::Embeddings | Route::Rerank) => return cls.declaration.utility.is_some(),
        (_, Route::Systemone) => return false,
        (Local::Refused(_), _) => return true,
        (Local::Targets(t), _) | (Local::CountTokens { targets: t, .. }, _) => t,
        _ => return false,
    };
    let ok: Vec<_> = targets
        .iter()
        .filter_map(|t| t.plan.as_ref().ok())
        .collect();
    !ok.is_empty() && ok.iter().all(|c| peer_may_use(st, peer, &c.provider))
}

// ---------------------------------------------------------------- eligibility + permission

/// The typed 503 for a declared, callable target that is unavailable now.
pub(crate) fn unavailable(guard: &mut Guard, requested: &str, reason: &str) -> Response {
    let msg = format!(
        "Model \"{}\" is not available right now ({reason}).",
        requested.trim()
    );
    let mut b = typed_error(&msg, "api_error", Some(UNAVAILABLE_CODE));
    b["error"]["reason"] = json!(reason);
    refuse(guard, 503, UNAVAILABLE_CODE, &b)
}

/// The typed 503 code (`error.reason` is one of the closed `status::Reason` names).
pub const UNAVAILABLE_CODE: &str = "target_unavailable";
/// The typed 404 for a tombstoned label.
pub const TOMBSTONED_CODE: &str = "label_tombstoned";
/// The typed 403 for an id or label outside the principal's `allow` row.
pub const POLICY_SCOPE_CODE: &str = "policy_scope";

/// The effective state of the local target a candidate names (`None` when no status target
/// matches it: Unknown, tried). The target and its group come from the snapshot's index; the
/// state is evaluated now.
fn candidate_state(
    st: &AppState,
    cat: &Catalog,
    index: &status::TargetIndex,
    c: &Candidate,
    kind: Option<UtilityKind>,
) -> Option<status::Effective> {
    let (t, group) = index.find(&c.provider.name, kind, &c.model)?;
    let obs = st.observer.latest();
    Some(status::effective_in(
        st.settings.node_name.as_deref(),
        t,
        group.as_deref(),
        cat.policy.as_deref(),
        obs.as_deref(),
        SystemTime::now(),
    ))
}

/// Local eligibility of a classified id: every callable local target known ineligible →
/// `Some(first reason)`; a known-ineligible target among eligible ones is turned into a failed
/// plan (`target_unavailable`, 503) so it is skipped. Unknown (`eligible: null`) is tried.
fn local_unavailable(
    st: &AppState,
    cat: &Catalog,
    route: Route,
    cls: &mut Classified,
) -> Option<String> {
    let ts = cat.targets.get_or_init(|| {
        status::TargetIndex::new(cat, &st.observer.plan, st.settings.node_name.as_deref())
    });
    let off = |c: &Candidate, kind| {
        candidate_state(st, cat, &ts, c, kind)
            .filter(|e| e.eligible == Some(false))
            .map(|e| e.reason.name().to_string())
    };
    match &mut cls.local {
        Local::Utility(c) => off(c, route.utility_kind()),
        Local::Targets(t) | Local::CountTokens { targets: t, .. } => {
            let (mut callable, mut out, mut first) = (0, 0, None);
            for target in t.iter_mut() {
                let Ok(c) = &target.plan else { continue };
                callable += 1;
                if let Some(reason) = off(c, None) {
                    out += 1;
                    let msg = format!(
                        "Target {}/{} is not available right now ({reason}).",
                        c.provider.name, c.model
                    );
                    target.plan = Err(attempt(&c.provider, UNAVAILABLE_CODE, 503, msg));
                    first.get_or_insert(reason);
                }
            }
            if let Local::CountTokens { targets, candidate } = &mut cls.local {
                if let Some(c) = targets.iter().find_map(|t| t.plan.as_ref().ok()) {
                    *candidate = Ok(c.clone());
                }
            }
            (callable > 0 && out == callable).then(|| first.unwrap_or_default())
        }
        Local::Systemone(_) | Local::Refused(_) => None,
    }
}

/// The advisory peer rule: drop only the peers whose fresh node view says the id is
/// ineligible; stale, Unknown, `status-unsupported` and pending peers are tried. Returns the
/// kept peers (config order) and the last skipped peer's reason.
fn advisory(st: &AppState, peers: Vec<(usize, String)>) -> (Vec<(usize, String)>, Option<String>) {
    let mut reason = None;
    let kept = peers
        .into_iter()
        .filter(|(i, id)| match st.peers.ineligible(*i, id) {
            Some(r) => {
                reason = Some(r);
                false
            }
            None => true,
        })
        .collect();
    (kept, reason)
}

/// The policy principal of a caller: `local` or the client's name; a peer key has none.
fn principal(st: &AppState, caller: Caller) -> Option<&str> {
    match caller {
        Caller::Local => Some(LOCAL_PRINCIPAL),
        Caller::Client(i) => Some(st.settings.clients[i].name.as_str()),
        Caller::Peer(_) => None,
    }
}

/// What an `allow` entry is compared against: a routed id as the (provider, model) pair it
/// resolves to, or a label (or an id nothing resolves) as itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Subject<'a> {
    Pair(&'a str, &'a str),
    Name(&'a str),
}

impl Subject<'_> {
    /// The allow entry `entry` names this subject: a pair by `catalog::names` (the bare model
    /// or `provider/model` with a case-folded prefix, routing's comparison), a name exactly.
    pub fn admitted_by(&self, entry: &str) -> bool {
        match *self {
            Subject::Pair(provider, model) => names(provider, model, entry),
            Subject::Name(n) => entry.trim() == n.trim(),
        }
    }
}

/// The subject a listed or label id stands for, without a routing decision: a policy label as
/// itself; `prefix/model` whose prefix names a configured provider (case-folded) as that pair;
/// another `prefix/model` (a peer's advertised id) as its split; anything else as itself.
pub fn subject_of<'a>(cat: &'a Catalog, id: &'a str) -> Subject<'a> {
    let id = id.trim();
    if cat
        .policy
        .as_deref()
        .is_some_and(|p| p.labels.contains_key(id))
    {
        return Subject::Name(id);
    }
    let Some((h, m)) = id
        .split_once('/')
        .filter(|(h, m)| !h.trim().is_empty() && !m.trim().is_empty())
    else {
        return Subject::Name(id);
    };
    match cat
        .providers
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case(h.trim()))
    {
        Some(p) => Subject::Pair(&p.name, m.trim()),
        None => Subject::Pair(h.trim(), m.trim()),
    }
}

/// The subject of a routed request on the decision `federate` took: the first callable local
/// candidate's provider and model, else the first relaying peer's advertised id, else
/// `subject_of` the requested id.
fn routed_subject<'a>(
    cat: &'a Catalog,
    cls: &'a Classified,
    decided: &'a Federated,
    requested: &'a str,
) -> Subject<'a> {
    let local = match &cls.local {
        Local::Targets(t) | Local::CountTokens { targets: t, .. } => {
            t.iter().find_map(|t| t.plan.as_ref().ok())
        }
        Local::Utility(c) | Local::Systemone(c) => Some(c),
        Local::Refused(_) => None,
    };
    if let Some(c) = local.filter(|c| !c.model.is_empty()) {
        return Subject::Pair(&c.provider.name, &c.model);
    }
    match decided {
        Federated::Peers(v) | Federated::Local { fallback: v } if !v.is_empty() => {
            subject_of(cat, &v[0].1)
        }
        _ => subject_of(cat, requested),
    }
}

/// The policy's `allow.<thisNode>.<principal>` row admits `subject`; no policy, no node name,
/// no slice or no row = allowed. It only narrows inside the `clients[]` ceiling.
pub(crate) fn policy_allows(
    st: &AppState,
    cat: &Catalog,
    principal: &str,
    subject: Subject<'_>,
) -> bool {
    let (Some(p), Some(node)) = (cat.policy.as_deref(), st.settings.node_name.as_deref()) else {
        return true;
    };
    match p.allow.get(node).and_then(|s| s.get(principal)) {
        None => true,
        Some(list) => list.iter().any(|x| subject.admitted_by(x)),
    }
}

/// The caller's principal and whether its `allow` row admits `id` (`subject_of`).
pub(crate) fn caller_allows(st: &AppState, cat: &Catalog, caller: Caller, id: &str) -> bool {
    caller_admits(st, cat, caller, subject_of(cat, id))
}

fn caller_admits(st: &AppState, cat: &Catalog, caller: Caller, subject: Subject<'_>) -> bool {
    principal(st, caller).is_none_or(|p| policy_allows(st, cat, p, subject))
}

fn policy_refusal(guard: &mut Guard, requested: &str) -> Response {
    let msg = format!(
        "Model \"{}\" is not allowed for this caller by the serving policy.",
        requested.trim()
    );
    let b = typed_error(&msg, "permission_error", Some(POLICY_SCOPE_CODE));
    refuse(guard, 403, POLICY_SCOPE_CODE, &b)
}

/// The federation decision. Declaration membership still decides whether an id is this node's;
/// eligibility (plan `inference-console-serving-views` WP-3) decides whether it is served here
/// now. A peer-key request is scope-checked and never relayed (its own typed 503 when the
/// local target is ineligible). A declared id is served here when eligible (a local connect
/// failure falls to the peers that also advertise it), else by those peers under the advisory
/// rule, else the typed 503 with the local reason. An undeclared id goes to its advertising
/// peers (advisory rule), else the typed 503 `host-unreachable` when the last-known index has
/// it, else the route's unknown-id answer. `/v1/systemone` and a hop-marked request are never
/// relayed.
#[allow(clippy::result_large_err)]
pub(crate) fn federate(
    st: &AppState,
    cat: &Catalog,
    adm: &Admitted,
    guard: &mut Guard,
    route: Route,
    requested: &str,
    cls: &mut Classified,
) -> Result<Federated, Response> {
    if let Caller::Peer(i) = adm.caller {
        if in_peer_scope(st, i, route, cls) {
            if let Some(reason) = local_unavailable(st, cat, route, cls) {
                return Ok(Federated::Unavailable(reason));
            }
            return Ok(Federated::Local {
                fallback: Vec::new(),
            });
        }
        let msg = if route == Route::Systemone {
            "/v1/systemone is not served to peers.".to_string()
        } else {
            format!(
                "Model \"{}\" is not served by this node to peers on {}.",
                requested.trim(),
                route.path()
            )
        };
        let b = typed_error(&msg, "permission_error", Some(SCOPE_CODE));
        return Err(refuse(guard, 403, "peer_scope", &b));
    }
    let kind = route.utility_kind();
    let relays = !(route == Route::Systemone || adm.marked || st.peers.is_empty());
    let declared = cls.declaration.declared();
    let local = || Federated::Local {
        fallback: Vec::new(),
    };
    let decided = if route == Route::Systemone {
        local()
    } else if declared {
        let off = local_unavailable(st, cat, route, cls);
        let peers = if relays {
            advisory(st, st.peers.advertisers(requested, kind)).0
        } else {
            Vec::new()
        };
        match off {
            None => Federated::Local { fallback: peers },
            Some(reason) if peers.is_empty() => Federated::Unavailable(reason),
            Some(_) => Federated::Peers(peers),
        }
    } else if !relays {
        local()
    } else {
        match st.peers.advertisers(requested, kind) {
            v if v.is_empty() && st.peers.known(requested, kind) => {
                Federated::Unavailable(status::Reason::HostUnreachable.name().into())
            }
            v if v.is_empty() => local(),
            v => match advisory(st, v) {
                (kept, Some(reason)) if kept.is_empty() => Federated::Unavailable(reason),
                (kept, _) => Federated::Peers(kept),
            },
        }
    };
    if let Caller::Client(i) = adm.caller {
        let client = &st.settings.clients[i];
        if !in_client_scope(client, requested, cls, &decided) {
            let msg = format!(
                "Model \"{}\" is not in client {}'s scope.",
                requested.trim(),
                client.name
            );
            let b = typed_error(&msg, "permission_error", Some("client_scope"));
            return Err(refuse(guard, 403, "client_scope", &b));
        }
    }
    let routable = declared || !matches!(decided, Federated::Local { .. });
    if routable
        && !caller_admits(
            st,
            cat,
            adm.caller,
            routed_subject(cat, cls, &decided, requested),
        )
    {
        return Err(policy_refusal(guard, requested));
    }
    Ok(decided)
}

/// A named client's scope, on the send decision already taken: relayed to peers = every
/// advertised id in scope; an undeclared id with no peer = the requested id; else served here
/// by the local targets' providers (`clients::Client::in_scope`).
fn in_client_scope(
    client: &crate::clients::Client,
    requested: &str,
    cls: &Classified,
    decided: &Federated,
) -> bool {
    match decided {
        Federated::Peers(v) => v
            .iter()
            .all(|(_, id)| client.in_scope(ScopeRef::Remote { id, via: None })),
        Federated::Unavailable(_) if !cls.declaration.declared() => {
            client.in_scope(ScopeRef::Remote {
                id: requested,
                via: None,
            })
        }
        _ => client.in_scope(ScopeRef::Local {
            providers: &local_providers(&cls.local),
            id: requested,
        }),
    }
}

/// The providers a local result would send to (none for a local refusal).
fn local_providers(local: &Local) -> Vec<&crate::config::Provider> {
    match local {
        Local::Targets(t) | Local::CountTokens { targets: t, .. } => {
            t.iter().map(|t| t.provider.as_ref()).collect()
        }
        Local::Utility(c) | Local::Systemone(c) => vec![c.provider.as_ref()],
        Local::Refused(_) => Vec::new(),
    }
}

/// A label ref's client-scope decision on `route`, the one both `serve_label` and the listing
/// take: this node's ref by its local providers, a peer ref by its id, a chained ref by its id
/// or the carrying chain provider. Never availability.
pub(crate) fn ref_in_scope(
    st: &AppState,
    cat: &Catalog,
    client: &crate::clients::Client,
    route: Route,
    r: &crate::policy::Ref,
) -> bool {
    let id = r.id.as_str();
    if Some(r.node.as_str()) == st.settings.node_name.as_deref() {
        let cls = cat.classify(route, id);
        let providers = local_providers(&cls.local);
        return client.in_scope(ScopeRef::Local {
            providers: &providers,
            id,
        });
    }
    let via = if st.peers.configs.iter().any(|p| p.name == r.node) {
        None
    } else {
        chain_for(st, &r.node, id)
    };
    client.in_scope(ScopeRef::Remote {
        id,
        via: via.as_deref().map(|p| p.name.as_str()),
    })
}

/// The peer relay: peers in order, the next one only on a failure before a connection was
/// established, on that peer's explicit cap refusal, or on its typed 503 `target_unavailable`
/// (the last such 503 is returned when no peer answers), all inside the pre-connect budget.
/// The leg is `Leg::Peer` (upstream-gateway header rules + the hop mark), the body's `model`
/// the id as the peer advertises it. With `ask.yield_ok`, running out of peers without an
/// answer yields to the caller's next candidate (a label's next ref).
pub(crate) async fn relay_peer(
    st: &AppState,
    mut guard: Guard,
    route: Route,
    inbound: &HeaderMap,
    body: &Value,
    peers: Vec<(usize, String)>,
    ask: Ask<'_>,
) -> Served {
    let started = Instant::now();
    let budget = st.peers.timing.preconnect_budget;
    let connect = Duration::from_millis(st.settings.upstream_connect_timeout_ms);
    let mut targets: Vec<Target> = Vec::new();
    let mut attempts: Vec<Attempt> = Vec::new();
    let mut last_unavailable: Option<(StatusCode, HeaderMap, bytes::Bytes, String)> = None;
    for (n, (i, id)) in peers.into_iter().enumerate() {
        let p = st.peers.provider(i).clone();
        if n > 0 && started.elapsed() + connect > budget {
            let msg = format!(
                "Peer {} not tried: the pre-connect budget ({} ms) is spent.",
                p.name,
                budget.as_millis()
            );
            let a = attempt(&p, "peer_budget", 504, msg);
            attempts.push(a.clone());
            targets.push(Target {
                provider: p,
                explicit: false,
                plan: Err(a),
            });
            break;
        }
        let c = Candidate {
            provider: p.clone(),
            model: id,
            leg: Leg::Peer,
        };
        targets.push(Target {
            provider: p.clone(),
            explicit: false,
            plan: Ok(c.clone()),
        });
        let prepared = match prepare(st, &c, route, inbound, body, ask.effort) {
            Ok(x) => x,
            Err(a) => {
                attempts.push(a);
                continue;
            }
        };
        guard.resolved_peer(&p.name, &c.model, route, n);
        if ask.label {
            guard.effort_delivered(prepared.delivered.as_deref());
        }
        let resp = match send_once(st, &prepared).await {
            Ok(r) => r,
            Err(e) if e.is_connect() => {
                let msg = format!("Peer {} could not be reached (no connection).", p.name);
                attempts.push(attempt(&p, "peer_connect", 502, msg));
                continue;
            }
            Err(e) => {
                // A connection existed: never retried on another peer.
                let (kind, stage) = failure(e).classify();
                let msg = format!(
                    "Peer {} failed after the connection was established.",
                    p.name
                );
                guard.finish(kind, 502, Some((stage.into(), msg.clone())));
                return Ok(json_response(502, &typed_error(&msg, "api_error", None)));
            }
        };
        if resp.status() == StatusCode::SERVICE_UNAVAILABLE {
            let (status, headers) = (resp.status(), relay_headers(resp.headers()));
            let raw = resp.bytes().await.unwrap_or_default();
            match classify_503(&raw) {
                Typed503::Cap => {
                    let msg = format!(
                        "Peer {} refused: its peer concurrency cap is reached.",
                        p.name
                    );
                    attempts.push(attempt(&p, "peer_cap", 503, msg));
                    continue;
                }
                Typed503::Unavailable(reason) => {
                    // The peer enforces its own targets: a fall-through to the next candidate.
                    let msg = format!("Peer {} answered {UNAVAILABLE_CODE} ({reason}).", p.name);
                    attempts.push(attempt(&p, "peer_unavailable", 503, msg));
                    last_unavailable = Some((status, headers, raw, reason));
                    continue;
                }
                Typed503::Other => {
                    let up = UpstreamResponse::from_bytes(status, headers, raw);
                    return Ok(relay_stream(st, route, up, guard, None, None));
                }
            }
        }
        return Ok(relay_stream(
            st,
            route,
            into_upstream(resp),
            guard,
            None,
            None,
        ));
    }
    if ask.yield_ok {
        let reason = last_unavailable.and_then(|(.., r)| status::Cause::from_text(&r));
        return Err(Yielded { guard, reason });
    }
    if let Some((status, headers, raw, _)) = last_unavailable {
        let up = UpstreamResponse::from_bytes(status, headers, raw);
        return Ok(relay_stream(st, route, up, guard, None, None));
    }
    let (status, payload) = routing::envelope(&targets, &attempts);
    let last = attempts
        .last()
        .map(|a| (a.stage.to_string(), a.message.clone()));
    guard.finish(OutcomeKind::UpstreamError, status, last);
    Ok(json_response(status, &payload))
}

// ---------------------------------------------------------------- labels

/// The label `requested` names, on a route that resolves labels (`/v1/messages`,
/// `/v1/messages/count_tokens`, `/v1/embeddings`, `/v1/rerank`), for a local or client caller.
/// A peer key, `/v1/chat/completions` and `/v1/systemone` never resolve labels (the route's
/// unknown-id answer). An id this node declares is never a label (the validator refuses the
/// collision).
pub(crate) fn label_for<'a>(
    cat: &'a Catalog,
    route: Route,
    adm: &Admitted,
    requested: &str,
) -> Option<(&'a str, &'a Label)> {
    if matches!(adm.caller, Caller::Peer(_))
        || matches!(route, Route::ChatCompletions | Route::Systemone)
    {
        return None;
    }
    cat.policy
        .as_deref()?
        .labels
        .get_key_value(requested.trim())
        .map(|(k, l)| (k.as_str(), l))
}

/// One resolved label ref, in the label's order.
enum Step {
    Local(Local),
    Peer(usize, String),
    Chain(Arc<crate::config::Provider>, String),
}

/// The chained provider that carries `id` to `node`: the one whose name is the id's provider
/// prefix, else the first chain to that node whose model list admits the id.
fn chain_for(st: &AppState, node: &str, id: &str) -> Option<Arc<crate::config::Provider>> {
    let to = st.chains.to_node(node);
    let prefix = id.trim().split_once('/').map(|(p, _)| p.to_string());
    to.iter()
        .find(|p| {
            prefix
                .as_deref()
                .is_some_and(|x| p.name.eq_ignore_ascii_case(x))
        })
        .or_else(|| {
            to.iter()
                .find(|p| p.models.is_empty() || p.models.iter().any(|m| names(&p.name, m, id)))
        })
        .cloned()
}

/// Serve a label request: a tombstone is the typed 404; the principal's `allow` row must admit
/// the label; then the ordered refs (this node → the local target, a configured peer → that
/// peer, a chained destination node → that chained provider, the remote router enforcing; any
/// other node is skipped), skipping refs that are known ineligible, refused here or outside a
/// client's ceiling. The first remaining ref that answers wins (a connect failure or a typed
/// 503 falls to the next); none → the typed 503 with the last reason. The relayed `model` is
/// the ref's id and the label's effort is the requested level on every leg.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn serve_label(
    st: &AppState,
    cat: &Catalog,
    adm: &Admitted,
    mut guard: Guard,
    route: Route,
    headers: &HeaderMap,
    body: &Value,
    (label_id, label): (&str, &Label),
) -> Response {
    guard.label(label_id, label.effort.as_deref());
    if label.tombstone {
        let msg = format!("Label \"{label_id}\" is tombstoned; it no longer resolves.");
        let b = typed_error(&msg, "not_found_error", Some(TOMBSTONED_CODE));
        return refuse(&mut guard, 404, TOMBSTONED_CODE, &b);
    }
    if !caller_allows(st, cat, adm.caller, label_id) {
        return policy_refusal(&mut guard, label_id);
    }
    let client = match adm.caller {
        Caller::Client(i) => Some(&st.settings.clients[i]),
        _ => None,
    };
    let me = st.settings.node_name.as_deref();
    let mut steps: Vec<Step> = Vec::new();
    let (mut reason, mut refusal, mut out_of_ceiling) = (None, None, false);
    for r in &label.targets {
        if Some(r.node.as_str()) == me {
            let mut cls = cat.classify(route, &r.id);
            if let Local::Refused(f) = &cls.local {
                refusal.get_or_insert(f.clone());
                continue;
            }
            let here = Federated::Local {
                fallback: Vec::new(),
            };
            if client.is_some_and(|c| !in_client_scope(c, &r.id, &cls, &here)) {
                out_of_ceiling = true;
                continue;
            }
            if let Some(why) = local_unavailable(st, cat, route, &mut cls) {
                reason = Some(why);
                continue;
            }
            steps.push(Step::Local(cls.local));
        } else if let Some(i) = st.peers.configs.iter().position(|p| p.name == r.node) {
            if client.is_some_and(|c| {
                !c.in_scope(ScopeRef::Remote {
                    id: &r.id,
                    via: None,
                })
            }) {
                out_of_ceiling = true;
                continue;
            }
            if st.peers.configs[i].outbound_key.is_none() {
                reason = Some(status::Reason::HostUnreachable.name().into());
                continue;
            }
            if let Some(why) = st.peers.ineligible(i, &r.id) {
                reason = Some(why);
                continue;
            }
            steps.push(Step::Peer(i, r.id.clone()));
        } else if let Some(p) = chain_for(st, &r.node, &r.id) {
            let via = ScopeRef::Remote {
                id: &r.id,
                via: Some(&p.name),
            };
            if client.is_some_and(|c| !c.in_scope(via)) {
                out_of_ceiling = true;
                continue;
            }
            steps.push(Step::Chain(p, r.id.clone()));
        } else {
            eprintln!(
                "inference-router: label {label_id:?}: ref {}:{} is not reachable from this node (skipped)",
                r.node, r.id
            );
            reason.get_or_insert_with(|| status::Reason::HostUnreachable.name().into());
        }
    }
    if steps.is_empty() {
        if let (None, Some(f)) = (&reason, &refusal) {
            return refuse(&mut guard, f.status, f.stage, &f.body());
        }
        if reason.is_none() && out_of_ceiling {
            let msg = format!("Label \"{label_id}\" is not in this client's scope.");
            let b = typed_error(&msg, "permission_error", Some("client_scope"));
            return refuse(&mut guard, 403, "client_scope", &b);
        }
        let why = reason.unwrap_or_else(|| status::Reason::HostUnreachable.name().into());
        return unavailable(&mut guard, label_id, &why);
    }
    let n = steps.len();
    for (k, step) in steps.into_iter().enumerate() {
        let ask = Ask {
            effort: label.effort.as_deref(),
            label: true,
            yield_ok: k + 1 < n,
        };
        let served = match step {
            Step::Local(local) => serve_local(st, guard, route, headers, body, local, ask).await,
            Step::Peer(i, id) => {
                relay_peer(st, guard, route, headers, body, vec![(i, id)], ask).await
            }
            Step::Chain(p, id) => {
                if route.utility_kind().is_some() {
                    // Same route at the destination router (peer key, hop mark), never the
                    // Messages relay's URL builder.
                    let c = Candidate {
                        provider: p,
                        model: id,
                        leg: Leg::Peer,
                    };
                    relay_one(st, guard, &c, route, headers, body, ask).await
                } else if route == Route::CountTokens {
                    let c = Candidate {
                        provider: p,
                        model: id,
                        leg: Leg::Anthropic,
                    };
                    relay_one(st, guard, &c, route, headers, body, ask).await
                } else {
                    let t = Target {
                        provider: p.clone(),
                        explicit: false,
                        plan: Ok(Candidate {
                            provider: p,
                            model: id,
                            leg: Leg::Anthropic,
                        }),
                    };
                    fallthrough(st, guard, route, headers, body, vec![t], ask).await
                }
            }
        };
        match served {
            Ok(r) => return r,
            Err(y) => {
                guard = y.guard;
                reason = y.reason.map(|c| c.name().to_string()).or(reason);
            }
        }
    }
    let why = reason.unwrap_or_else(|| status::Reason::RuntimeUnreachable.name().into());
    unavailable(&mut guard, label_id, &why)
}
