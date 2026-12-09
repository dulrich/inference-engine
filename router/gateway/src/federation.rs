//! The federation decision and the peer relay (plan `inference-federation`): peer scope,
//! where a request is served, and the relay to the peers that advertise an id.

use crate::app::AppState;
use crate::auth::Caller;
use crate::catalog::{Classified, Local};
use crate::peers::{CAP_CODE, SCOPE_CODE};
use crate::relay::admit::Admitted;
use crate::relay::reply::{json_response, refuse, typed_error};
use crate::relay::tap::{relay_stream, Guard};
use crate::relay::upstream::{
    attempt, failure, into_upstream, prepare, relay_headers, send_once, UpstreamResponse,
};
use crate::relay::Route;
use crate::routing::{self, Attempt, Candidate, Leg, Target};
use crate::telemetry::OutcomeKind;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde_json::Value;
use std::time::{Duration, Instant};

/// Where a request is served: here, or relayed to the peers that advertise it.
pub(crate) enum Federated {
    Local,
    Peers(Vec<(usize, String)>),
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

/// The federation decision (plan `inference-federation`), keyed on declaration membership
/// only: a peer-key request is scope-checked and never relayed; a declared id never leaves
/// the node (even one that refuses locally); `/v1/systemone` and a hop-marked request are
/// never relayed; otherwise the peers advertising the id, config order.
#[allow(clippy::result_large_err)]
pub(crate) fn federate(
    st: &AppState,
    adm: &Admitted,
    guard: &mut Guard,
    route: Route,
    requested: &str,
    cls: &Classified,
) -> Result<Federated, Response> {
    if let Caller::Peer(i) = adm.caller {
        if in_peer_scope(st, i, route, cls) {
            return Ok(Federated::Local);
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
    let decided = if route == Route::Systemone
        || adm.marked
        || st.peers.is_empty()
        || cls.declaration.declared()
    {
        Federated::Local
    } else {
        match st.peers.advertisers(requested, route.utility_kind()) {
            v if v.is_empty() => Federated::Local,
            v => Federated::Peers(v),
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
    Ok(decided)
}

/// A named client's scope, on the send decision already taken: relayed to peers = every
/// advertised id in scope; served here = no `caller-oauth-passthrough` provider among the local
/// targets (a client has no caller OAuth) and every target provider in scope, or the requested
/// id listed in `allowIds`. A local refusal with no target is checked by the requested id.
fn in_client_scope(
    client: &crate::clients::Client,
    requested: &str,
    cls: &Classified,
    decided: &Federated,
) -> bool {
    use crate::config::Credential;
    if let Federated::Peers(v) = decided {
        return v.iter().all(|(_, id)| client.permits_id(id));
    }
    let providers: Vec<&crate::config::Provider> = match &cls.local {
        Local::Targets(t) | Local::CountTokens { targets: t, .. } => {
            t.iter().map(|t| t.provider.as_ref()).collect()
        }
        Local::Utility(c) | Local::Systemone(c) => vec![c.provider.as_ref()],
        Local::Refused(_) => Vec::new(),
    };
    if providers
        .iter()
        .any(|p| p.credential == Credential::CallerOauthPassthrough)
    {
        return false;
    }
    if client
        .allow_ids
        .iter()
        .flatten()
        .any(|a| a == requested.trim())
    {
        return true;
    }
    if providers.is_empty() {
        return client.permits_id(requested);
    }
    providers.iter().all(|p| client.permits_provider(&p.name))
}

/// The peer relay: peers in order, the next one only on a failure before a connection was
/// established or on that peer's explicit cap refusal, all inside the pre-connect budget.
/// The leg is `Leg::Peer` (upstream-gateway header rules + the hop mark), the body's `model`
/// the id as the peer advertises it.
pub(crate) async fn relay_peer(
    st: &AppState,
    mut guard: Guard,
    route: Route,
    inbound: &HeaderMap,
    body: &Value,
    peers: Vec<(usize, String)>,
) -> Response {
    let started = Instant::now();
    let budget = st.peers.timing.preconnect_budget;
    let connect = Duration::from_millis(st.settings.upstream_connect_timeout_ms);
    let mut targets: Vec<Target> = Vec::new();
    let mut attempts: Vec<Attempt> = Vec::new();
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
        let prepared = match prepare(st, &c, route, inbound, body) {
            Ok(x) => x,
            Err(a) => {
                attempts.push(a);
                continue;
            }
        };
        guard.resolved_peer(&p.name, &c.model, route, n);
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
                return json_response(502, &typed_error(&msg, "api_error", None));
            }
        };
        if resp.status() == StatusCode::SERVICE_UNAVAILABLE {
            let (status, headers) = (resp.status(), relay_headers(resp.headers()));
            let raw = resp.bytes().await.unwrap_or_default();
            let cap = serde_json::from_slice::<Value>(&raw)
                .ok()
                .is_some_and(|v| v["error"]["code"] == CAP_CODE);
            if cap {
                let msg = format!(
                    "Peer {} refused: its peer concurrency cap is reached.",
                    p.name
                );
                attempts.push(attempt(&p, "peer_cap", 503, msg));
                continue;
            }
            let up = UpstreamResponse {
                status,
                headers,
                body: Box::pin(futures_util::stream::once(async move { Ok(raw) })),
            };
            return relay_stream(st, route, up, guard, None, None);
        }
        return relay_stream(st, route, into_upstream(resp), guard, None, None);
    }
    let (status, payload) = routing::envelope(&targets, &attempts);
    let last = attempts
        .last()
        .map(|a| (a.stage.to_string(), a.message.clone()));
    guard.finish(OutcomeKind::UpstreamError, status, last);
    json_response(status, &payload)
}
