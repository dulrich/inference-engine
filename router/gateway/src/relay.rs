//! Route handlers and the same-protocol relay. No protocol conversion exists here: a request
//! reaches only providers that speak its ingress protocol (a request never crosses protocols).
//! The pieces live in `relay/` (`admit`, `reply`, `tap`, `upstream`) and the crate-level
//! `federation` and `listing`.

use crate::app::AppState;
use crate::catalog::Local;
use crate::federation::{federate, relay_peer, unavailable, Federated};
use crate::local_leg;
use crate::routing::{self, Attempt, Candidate, Ingress, Target};
use crate::telemetry::OutcomeKind;
use crate::utility::UtilityKind;
use axum::body::Body;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;
use bytes::Bytes;
use futures_util::Stream;
use serde_json::Value;
use std::io;
use std::pin::Pin;
use std::sync::Arc;

pub(crate) mod admit;
pub(crate) mod reply;
pub(crate) mod tap;
pub(crate) mod upstream;

pub use admit::Source;
use admit::{admit, hold, Admitted};
use reply::{details, error_body, json_response, overflow_reply, refuse, typed_error};
use tap::{relay_stream, start, Guard};
use upstream::{
    attempt, buffered, into_upstream, is_event_stream, prepare, send, Prepared,
    NO_CALLER_CRED_STAGE,
};
pub use upstream::{UpstreamFailure, UpstreamResponse};

pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, io::Error>> + Send>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Messages,
    CountTokens,
    ChatCompletions,
    Systemone,
    Embeddings,
    Rerank,
}

impl Route {
    /// The ingress path (also the path a peer router serves the same route on).
    pub fn path(self) -> &'static str {
        match self {
            Route::Messages => "/v1/messages",
            Route::CountTokens => "/v1/messages/count_tokens",
            Route::ChatCompletions => "/v1/chat/completions",
            Route::Systemone => "/v1/systemone",
            Route::Embeddings => "/v1/embeddings",
            Route::Rerank => "/v1/rerank",
        }
    }

    /// The utility kind a route serves; `None` = a chat route.
    pub fn utility_kind(self) -> Option<UtilityKind> {
        match self {
            Route::Embeddings => Some(UtilityKind::Embedding),
            Route::Rerank => Some(UtilityKind::Rerank),
            _ => None,
        }
    }

    pub(crate) fn ingress(self) -> Ingress {
        match self {
            Route::ChatCompletions => Ingress::Chat,
            Route::CountTokens => Ingress::CountTokens,
            _ => Ingress::Messages,
        }
    }
}

pub(crate) type St = State<Arc<AppState>>;

/// Per-request serving options (plan `inference-console-serving-views` WP-3): a label's
/// authoritative effort, and whether a leg that never reached a backend (no connection, or a
/// typed 503 `target_unavailable`) yields to the next candidate instead of answering.
#[derive(Clone, Copy, Default)]
pub(crate) struct Ask<'a> {
    pub effort: Option<&'a str>,
    pub label: bool,
    pub yield_ok: bool,
}

/// A leg that yielded (only when `Ask::yield_ok`): the telemetry guard back, and the reason a
/// typed 503 named, if one did.
pub(crate) struct Yielded {
    pub guard: Guard,
    pub reason: Option<String>,
}

pub(crate) type Served = Result<Response, Yielded>;

/// A yielded leg with nothing left to try: the typed 503 with its reason.
pub(crate) fn settle(s: Served, requested: &str) -> Response {
    s.unwrap_or_else(|mut y| {
        let reason = y.reason.unwrap_or_else(|| "runtime-unreachable".into());
        unavailable(&mut y.guard, requested, &reason)
    })
}

/// `reason` of a typed 503 `target_unavailable` body, `Some("")` when the code matches without
/// a reason; `None` for any other body.
pub(crate) fn unavailable_reason(raw: &[u8]) -> Option<String> {
    let v: Value = serde_json::from_slice(raw).ok()?;
    (v["error"]["code"] == "target_unavailable").then(|| {
        v["error"]["reason"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    })
}

/// The shared send step: record the resolution, send (with the connect-only retry), and on
/// failure classify it once into (telemetry kind, stage, message).
async fn dispatch(
    st: &AppState,
    guard: &mut Guard,
    c: &Candidate,
    attempt_no: usize,
    prepared: &Prepared,
    ask: Ask<'_>,
) -> Result<reqwest::Response, (OutcomeKind, &'static str, String)> {
    guard.resolved(c, &prepared.url, attempt_no);
    if ask.label {
        guard.effort_delivered(prepared.delivered.as_deref());
    }
    send(st, prepared).await.map_err(|f| {
        let (kind, stage) = f.classify();
        (kind, stage, f.message)
    })
}

/// Single-target relay (count_tokens, systemone, utility): prepare, send, relay status + body
/// verbatim. With `ask.yield_ok`, a connect failure or a typed 503 `target_unavailable` yields.
pub(crate) async fn relay_one(
    st: &AppState,
    mut guard: Guard,
    c: &Candidate,
    route: Route,
    inbound: &HeaderMap,
    body: &Value,
    ask: Ask<'_>,
) -> Served {
    let prepared = match prepare(st, c, route, inbound, body, ask.effort) {
        Ok(p) => p,
        Err(a) => {
            let status = a.status.unwrap_or(400);
            return Ok(refuse(&mut guard, status, a.stage, &error_body(&a.message)));
        }
    };
    match dispatch(st, &mut guard, c, 0, &prepared, ask).await {
        Ok(resp) if ask.yield_ok && resp.status().as_u16() == 503 => {
            let (status, headers) = (resp.status(), upstream::relay_headers(resp.headers()));
            let raw = resp.bytes().await.unwrap_or_default();
            if let Some(reason) = unavailable_reason(&raw) {
                return Err(Yielded {
                    guard,
                    reason: Some(reason).filter(|r| !r.is_empty()),
                });
            }
            let up = UpstreamResponse {
                status,
                headers,
                body: Box::pin(futures_util::stream::once(async move { Ok(raw) })),
            };
            Ok(relay_stream(
                st,
                route,
                up,
                guard,
                prepared.local.as_ref(),
                None,
            ))
        }
        Ok(resp) => Ok(relay_stream(
            st,
            route,
            into_upstream(resp),
            guard,
            prepared.local.as_ref(),
            None,
        )),
        Err((_, "upstream_connect", _)) if ask.yield_ok => Err(Yielded {
            guard,
            reason: None,
        }),
        Err((kind, stage, message)) => {
            guard.finish(kind, 502, Some((stage.into(), message.clone())));
            Ok(json_response(
                502,
                &typed_error(&message, "api_error", None),
            ))
        }
    }
}

// ---------------------------------------------------------------- handlers

/// Client auth, then the body as a JSON object; the `Err` is the finished 401/400 response.
#[allow(clippy::result_large_err)]
fn preamble(
    st: &AppState,
    headers: &HeaderMap,
    src: &Source,
    raw: &Bytes,
    route: Route,
) -> Result<(Admitted, Value), Response> {
    let adm = admit(st, headers, src)?;
    let parsed = serde_json::from_slice::<Value>(raw)
        .ok()
        .filter(Value::is_object);
    parsed.map(|b| (adm, b)).ok_or_else(|| {
        let msg = "Request body must be a JSON object.";
        let body = if route == Route::Systemone {
            typed_error(msg, "invalid_request_error", None)
        } else {
            error_body(msg)
        };
        json_response(400, &body)
    })
}

fn requested_model(body: &Value) -> String {
    body.get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// Every POST route: admit (auth, peer cap), parse, start telemetry, classify the id once,
/// take the federation decision once, serve, and hold the cap slot (if any) until the
/// response body ends.
async fn inference(
    st: &Arc<AppState>,
    src: Source,
    headers: &HeaderMap,
    raw: &Bytes,
    route: Route,
) -> Response {
    let (adm, body) = match preamble(st, headers, &src, raw, route) {
        Ok(v) => v,
        Err(r) => return r,
    };
    // A named client's credential (either header) is consumed here and reaches no upstream.
    let stripped;
    let headers = if let crate::auth::Caller::Client(_) = adm.caller {
        stripped = strip_client_credential(headers);
        &stripped
    } else {
        headers
    };
    let cat = st.catalog.snapshot();
    let mut guard = start(st, &cat, route, &body);
    if let crate::auth::Caller::Client(i) = adm.caller {
        guard.client(&st.settings.clients[i].name);
    }
    if let Some(p) = &cat.policy {
        guard.policy_revision(&p.revision);
    }
    let requested = requested_model(&body);
    if let Some(label) = crate::federation::label_for(&cat, route, &adm, &requested) {
        let r = crate::federation::serve_label(st, &cat, &adm, guard, route, headers, &body, label)
            .await;
        return hold(r, adm.permit);
    }
    let mut cls = cat.classify(route, &requested);
    let none = Ask::default();
    let r = match federate(st, &cat, &adm, &mut guard, route, &requested, &mut cls) {
        Err(r) => r,
        Ok(Federated::Peers(v)) => settle(
            relay_peer(st, guard, route, headers, &body, v, none).await,
            &requested,
        ),
        Ok(Federated::Unavailable(reason)) => unavailable(&mut guard, &requested, &reason),
        Ok(Federated::Local { fallback }) => {
            // A local connect failure on an id a peer also advertises falls to the peer.
            let ask = Ask {
                yield_ok: !fallback.is_empty(),
                ..none
            };
            match serve_local(st, guard, route, headers, &body, cls.local, ask).await {
                Ok(r) => r,
                Err(y) => settle(
                    relay_peer(st, y.guard, route, headers, &body, fallback, none).await,
                    &requested,
                ),
            }
        }
    };
    hold(r, adm.permit)
}

/// The inbound headers without any credential a named client may have sent.
fn strip_client_credential(h: &HeaderMap) -> HeaderMap {
    let mut out = h.clone();
    for k in [crate::auth::HEADER, "authorization", "x-api-key"] {
        out.remove(k);
    }
    out
}

/// Serve the classifier's local result on this node.
pub(crate) async fn serve_local(
    st: &AppState,
    mut guard: Guard,
    route: Route,
    headers: &HeaderMap,
    body: &Value,
    local: Local,
    ask: Ask<'_>,
) -> Served {
    match local {
        Local::Refused(r) => Ok(refuse(&mut guard, r.status, r.stage, &r.body())),
        Local::Targets(t) => fallthrough(st, guard, route, headers, body, t, ask).await,
        Local::CountTokens { candidate, .. } => match candidate {
            Ok(c) => relay_one(st, guard, &c, route, headers, body, ask).await,
            Err(r) => Ok(refuse(&mut guard, r.status, r.stage, &r.body())),
        },
        Local::Utility(c) => relay_one(st, guard, &c, route, headers, body, ask).await,
        Local::Systemone(c) => {
            if c.provider.baseurl.is_none() || c.provider.apikey.is_none() {
                let msg = format!(
                    "Provider {} is not configured with a baseurl and credential.",
                    c.provider.name
                );
                let b = typed_error(&msg, "api_error", Some("provider_not_configured"));
                return Ok(refuse(&mut guard, 503, "provider_config", &b));
            }
            relay_one(st, guard, &c, route, headers, body, ask).await
        }
    }
}

pub async fn messages(State(st): St, src: Source, headers: HeaderMap, raw: Bytes) -> Response {
    inference(&st, src, &headers, &raw, Route::Messages).await
}

pub async fn chat_completions(
    State(st): St,
    src: Source,
    headers: HeaderMap,
    raw: Bytes,
) -> Response {
    inference(&st, src, &headers, &raw, Route::ChatCompletions).await
}

pub(crate) async fn fallthrough(
    st: &AppState,
    mut guard: Guard,
    route: Route,
    inbound: &HeaderMap,
    body: &Value,
    targets: Vec<Target>,
    ask: Ask<'_>,
) -> Served {
    let ingress = route.ingress();
    let mut attempts: Vec<Attempt> = Vec::new();
    let mut upstream_called = false;
    let mut responded = false;
    for (i, t) in targets.iter().enumerate() {
        let last = i + 1 == targets.len();
        let planned = match &t.plan {
            Ok(c) => prepare(st, c, route, inbound, body, ask.effort).map(|p| (c, p)),
            Err(a) => Err(a.clone()),
        };
        let (c, prepared) = match planned {
            Ok(cp) => cp,
            Err(a) => {
                attempts.push(a);
                continue;
            }
        };
        upstream_called = true;
        let resp = match dispatch(st, &mut guard, c, i, &prepared, ask).await {
            Ok(r) => r,
            Err((_, stage, message)) => {
                attempts.push(attempt(&c.provider, stage, 502, message));
                continue;
            }
        };
        responded = true;
        let local_messages = prepared
            .local
            .as_ref()
            .is_some_and(|l| l.route == Route::Messages);
        if resp.status().is_success() && local_messages && !is_event_stream(resp.headers()) {
            // A non-stream local reply is read whole: llama can answer an overflow with a JSON
            // error body under a success status (live-captured), which must not relay verbatim.
            let (status, headers, raw) = match buffered(resp).await {
                Ok(r) => r,
                Err(e) => {
                    let message = format!("Upstream body could not be read: {e}");
                    attempts.push(attempt(&c.provider, "upstream_response", 502, message));
                    continue;
                }
            };
            if let Some(o) = local_leg::overflow_from_body(&raw) {
                return Ok(overflow_reply(&mut guard, o));
            }
            let body: ByteStream = Box::pin(futures_util::stream::once(async move {
                Ok::<_, io::Error>(raw)
            }));
            let up = UpstreamResponse {
                status,
                headers,
                body,
            };
            return Ok(relay_stream(
                st,
                route,
                up,
                guard,
                prepared.local.as_ref(),
                Some(c),
            ));
        }
        if resp.status().is_success() {
            return Ok(relay_stream(
                st,
                route,
                into_upstream(resp),
                guard,
                prepared.local.as_ref(),
                Some(c),
            ));
        }
        let status = resp.status();
        let content_type = resp.headers().get("content-type").cloned();
        let raw = match resp.bytes().await {
            Ok(raw) => raw,
            Err(e) => {
                let message = format!("Upstream error body could not be read: {e}");
                attempts.push(attempt(
                    &c.provider,
                    "upstream_response",
                    status.as_u16(),
                    message,
                ));
                continue;
            }
        };
        if local_messages {
            if let Some(o) = local_leg::overflow_from_body(&raw) {
                if last {
                    return Ok(overflow_reply(&mut guard, o));
                }
            }
        }
        if last && ask.yield_ok && status.as_u16() == 503 {
            if let Some(reason) = unavailable_reason(&raw) {
                return Err(Yielded {
                    guard,
                    reason: Some(reason).filter(|r| !r.is_empty()),
                });
            }
        }
        if last && ingress == Ingress::Messages && !raw.is_empty() {
            // 0003: final-attempt upstream error body, byte-verbatim.
            guard.chunk(&raw);
            guard.headers_after = Some(guard.started.elapsed());
            guard.finish(
                OutcomeKind::UpstreamError,
                status.as_u16(),
                Some((
                    "upstream_response".into(),
                    "Upstream request failed.".into(),
                )),
            );
            let mut r = Response::new(Body::from(raw));
            *r.status_mut() = status;
            if let Some(ct) = content_type {
                r.headers_mut().insert("content-type", ct);
            }
            return Ok(r);
        }
        attempts.push(Attempt {
            provider: c.provider.clone(),
            stage: "upstream_response",
            message: "Upstream request failed.".into(),
            status: Some(status.as_u16()),
            details: Some(details(&raw)),
        });
    }
    if ask.yield_ok && !responded && attempts.iter().any(|a| a.stage == "upstream_connect") {
        return Err(Yielded {
            guard,
            reason: None,
        });
    }
    if let Some(a) = attempts
        .last()
        .filter(|a| !upstream_called && a.stage == NO_CALLER_CRED_STAGE)
    {
        let (status, msg) = (a.status.unwrap_or(401), a.message.clone());
        return Ok(refuse(
            &mut guard,
            status,
            NO_CALLER_CRED_STAGE,
            &error_body(&msg),
        ));
    }
    let (status, payload) = routing::envelope(&targets, &attempts);
    let last = attempts
        .last()
        .map(|a| (a.stage.to_string(), a.message.clone()));
    let kind = if upstream_called {
        OutcomeKind::UpstreamError
    } else {
        OutcomeKind::Refused
    };
    guard.finish(kind, status, last);
    Ok(json_response(status, &payload))
}

pub async fn count_tokens(State(st): St, src: Source, headers: HeaderMap, raw: Bytes) -> Response {
    inference(&st, src, &headers, &raw, Route::CountTokens).await
}

/// 0013: strict allowlist, provider-credential-only bearer, verbatim relay.
pub async fn systemone(State(st): St, src: Source, headers: HeaderMap, raw: Bytes) -> Response {
    inference(&st, src, &headers, &raw, Route::Systemone).await
}

/// `/v1/embeddings`, `/v1/rerank`: a declared utility id of the route's kind only, relayed
/// non-streaming to its local provider with only `model` rewritten (the `prepare` seam).
pub async fn embeddings(State(st): St, src: Source, headers: HeaderMap, raw: Bytes) -> Response {
    inference(&st, src, &headers, &raw, Route::Embeddings).await
}

pub async fn rerank(State(st): St, src: Source, headers: HeaderMap, raw: Bytes) -> Response {
    inference(&st, src, &headers, &raw, Route::Rerank).await
}
