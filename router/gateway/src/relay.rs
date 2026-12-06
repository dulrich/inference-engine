//! Route handlers and the same-protocol relay. No protocol conversion exists here: a request
//! reaches only providers that speak its ingress protocol (a request never crosses protocols).

use crate::app::AppState;
use crate::auth::{self, Caller};
use crate::catalog::Catalog;
use crate::config::Kind;
use crate::local_leg::{self, LocalLegContext};
use crate::peers::{ModelKind, Permit, CAP_CODE, HOP_HEADER, SCOPE_CODE};
use crate::routing::{self, Attempt, Candidate, Ingress, Leg, Resolved, Target};
use crate::telemetry::{Outcome, OutcomeKind, RequestStart, RequestTelemetry, Resolution};
use crate::utility::UtilityKind;
use axum::body::Body;
use axum::extract::connect_info::ConnectInfo;
use axum::extract::{FromRequestParts, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures_util::Stream;
use serde_json::{json, Value};
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime};

mod upstream;

use upstream::{
    attempt, failure, hdr, into_upstream, is_streaming, prepare, relay_headers, send, send_once,
    Prepared, NO_CALLER_CRED_STAGE,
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

    fn model_kind(self) -> ModelKind {
        match self {
            Route::Embeddings => ModelKind::Embedding,
            Route::Rerank => ModelKind::Rerank,
            _ => ModelKind::Chat,
        }
    }

    fn ingress(self) -> Ingress {
        match self {
            Route::ChatCompletions => Ingress::Chat,
            Route::CountTokens => Ingress::CountTokens,
            _ => Ingress::Messages,
        }
    }
}

type St = State<Arc<AppState>>;

/// The accepted connection's peer address, from the socket (`app::service` attaches it as
/// `ConnectInfo`); never from a request header. `None` when served without connect info.
pub struct Source(Option<std::net::SocketAddr>);

impl<S: Send + Sync> FromRequestParts<S> for Source {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _: &S,
    ) -> Result<Self, Self::Rejection> {
        Ok(Source(
            parts
                .extensions
                .get::<ConnectInfo<crate::app::PeerAddr>>()
                .map(|c| c.0 .0),
        ))
    }
}

/// An authenticated request: who it is, whether it carries the hop mark, and (for a peer
/// inference request) its cap slot, held until the response body ends or is dropped.
pub(crate) struct Admitted {
    caller: Caller,
    marked: bool,
    permit: Option<Permit>,
}

/// Auth by key and connection source; `Err` is the finished 401.
#[allow(clippy::result_large_err)]
fn authenticate(st: &AppState, headers: &HeaderMap, src: &Source) -> Result<Caller, Response> {
    let loopback = src.0.map(|a| (st.seams.is_loopback)(a.ip()));
    auth::classify(&st.settings, &st.peers, headers, loopback)
        .map_err(|m| json_response(401, &error_body(&m)))
}

/// Auth, then the peer cap for a peer-key inference request (503 `peer_cap`, retryable).
#[allow(clippy::result_large_err)]
fn admit(st: &AppState, headers: &HeaderMap, src: &Source) -> Result<Admitted, Response> {
    let caller = authenticate(st, headers, src)?;
    let permit = match caller {
        Caller::Local => None,
        Caller::Peer(_) => match st.peers.try_acquire() {
            Some(p) => Some(p),
            None => {
                let b = typed_error(
                    "This node's peer concurrency cap is reached; try another node.",
                    "overloaded_error",
                    Some(CAP_CODE),
                );
                let mut r = json_response(503, &b);
                r.headers_mut()
                    .insert("retry-after", HeaderValue::from_static("1"));
                return Err(r);
            }
        },
    };
    Ok(Admitted {
        caller,
        marked: headers.contains_key(HOP_HEADER),
        permit,
    })
}

/// Keep the cap slot until the response body finishes or the client goes away.
fn hold(r: Response, permit: Option<Permit>) -> Response {
    let Some(permit) = permit else {
        return r;
    };
    let (parts, body) = r.into_parts();
    let stream = futures_util::StreamExt::map(body.into_data_stream(), move |c| {
        let _held = &permit;
        c
    });
    Response::from_parts(parts, Body::from_stream(stream))
}

// ---------------------------------------------------------------- telemetry guard + tap

/// Owns the per-request telemetry handle; `Drop` before `finish` = client disconnect.
pub(crate) struct Guard {
    handle: Option<Box<dyn RequestTelemetry>>,
    started: Instant,
    headers_after: Option<Duration>,
    status: u16,
}

impl Guard {
    fn finish(&mut self, kind: OutcomeKind, status: u16, error: Option<(String, String)>) {
        if let Some(h) = self.handle.take() {
            let outcome = Outcome {
                kind,
                status,
                error,
                elapsed: self.started.elapsed(),
                upstream_headers_after: self.headers_after,
            };
            h.finalize(&outcome);
        }
    }

    fn resolved(&mut self, c: &Candidate, url: &str, attempt: usize) {
        if let Some(h) = self.handle.as_mut() {
            h.resolved(&Resolution {
                provider_name: &c.provider.name,
                provider_kind: c.provider.kind.token(),
                model: &c.model,
                upstream_url: url,
                attempt,
            });
        }
    }

    /// A peer relay leg: the peer's name only (no address), marked as relayed.
    fn resolved_peer(&mut self, peer: &str, model: &str, route: Route, attempt: usize) {
        if let Some(h) = self.handle.as_mut() {
            let (leg, url) = (
                format!("peer:{peer}"),
                format!("peer://{peer}{}", route.path()),
            );
            h.resolved(&Resolution {
                provider_name: &leg,
                provider_kind: "peer",
                model,
                upstream_url: &url,
                attempt,
            });
        }
    }

    fn chunk(&mut self, b: &[u8]) {
        if let Some(h) = self.handle.as_mut() {
            h.upstream_chunk(b);
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        let status = if self.headers_after.is_some() {
            self.status
        } else {
            499
        };
        self.finish(OutcomeKind::ClientDisconnect, status, None);
    }
}

static REQ_SEQ: AtomicU64 = AtomicU64::new(0);
static REQ_PREFIX: OnceLock<u64> = OnceLock::new();

/// `<process-random 16 hex>-<sequence 16 hex>`; the telemetry `reqId` schema is a free string.
fn request_id() -> String {
    let prefix = *REQ_PREFIX.get_or_init(|| {
        use std::hash::{BuildHasher, Hasher};
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u32(std::process::id());
        h.finish()
    });
    let seq = REQ_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix:016x}-{seq:016x}")
}

fn start(st: &AppState, cat: &Catalog, route: Route, body: &Value) -> Guard {
    let id = request_id();
    let started = Instant::now();
    let handle = st.telemetry.request_start(&RequestStart {
        request_id: &id,
        route,
        requested_model: body.get("model").and_then(Value::as_str),
        body: (route != Route::Systemone).then_some(body),
        streaming: is_streaming(body),
        started_at: started,
        started_wall: SystemTime::now(),
        catalog_revision: &cat.revision,
    });
    Guard {
        handle: Some(handle),
        started,
        headers_after: None,
        status: 0,
    }
}

/// Terminal frame text for the two producers (pinned; no upstream error text, address or host).
const MSG_UPSTREAM: &str = "upstream stream failed before completion";
const MSG_RETIRED: &str = "router generation retired before the stream completed";

/// Chunk-split-safe tail state of a relayed Anthropic SSE stream: whether the bytes so far end
/// on a frame boundary and whether `message_stop` was relayed. Holds a few bytes, never a copy.
#[derive(Default)]
pub(crate) struct SseTail {
    tail: Vec<u8>,
    stopped: bool,
}

const STOP_EVENT: &[u8] = b"event: message_stop\n";

impl SseTail {
    pub(crate) fn observe(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        if !self.stopped {
            // Straddle: old tail plus the head of the chunk, then the chunk itself.
            let head = &chunk[..chunk.len().min(STOP_EVENT.len() - 1)];
            let mut joint = self.tail.clone();
            joint.extend_from_slice(head);
            self.stopped = contains(&joint, STOP_EVENT) || contains(chunk, STOP_EVENT);
        }
        self.tail.extend_from_slice(chunk);
        let keep = STOP_EVENT.len() - 1;
        if self.tail.len() > keep {
            self.tail.drain(..self.tail.len() - keep);
        }
    }

    /// The bytes to append for a cut stream: nothing when `message_stop` was relayed, else
    /// `\n\n` first when a frame is open, then exactly one error frame.
    pub(crate) fn terminal(&self, message: &str) -> Option<Bytes> {
        if self.stopped {
            return None;
        }
        let mut out = Vec::new();
        if !(self.tail.is_empty() || self.tail.ends_with(b"\n\n")) {
            out.extend_from_slice(b"\n\n");
        }
        let data = json!({"type": "error", "error": {"type": "api_error", "message": message}});
        out.extend_from_slice(format!("event: error\ndata: {data}\n\n").as_bytes());
        Some(Bytes::from(out))
    }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// Anthropic-shape SSE only: the request is on the Messages route and the response is
/// `text/event-stream`. Anything else keeps the plain relay.
fn is_anthropic_sse(route: Route, headers: &HeaderMap) -> bool {
    route == Route::Messages
        && headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.trim_start()
                    .to_ascii_lowercase()
                    .starts_with("text/event-stream")
            })
}

type Cancelled = Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// The SSE-only part of a `Tap`: tail state, the retire-cancel future and the done flag.
struct SseGuard {
    tail: SseTail,
    cancelled: Cancelled,
    done: bool,
}

struct Tap {
    inner: ByteStream,
    guard: Guard,
    ok: bool,
    sse: Option<SseGuard>,
}

impl Stream for Tap {
    type Item = Result<Bytes, io::Error>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        if let Some(sse) = this.sse.as_mut() {
            if sse.done {
                return Poll::Ready(None);
            }
            if sse.cancelled.as_mut().poll(cx).is_ready() {
                sse.done = true;
                let status = this.guard.status;
                this.guard.finish(
                    OutcomeKind::UpstreamError,
                    status,
                    Some(("retire_deadline".into(), MSG_RETIRED.into())),
                );
                return Poll::Ready(sse.tail.terminal(MSG_RETIRED).map(Ok));
            }
        }
        match this.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(b))) => {
                this.guard.chunk(&b);
                if let Some(sse) = this.sse.as_mut() {
                    sse.tail.observe(&b);
                }
                Poll::Ready(Some(Ok(b)))
            }
            Poll::Ready(Some(Err(e))) => {
                let kind = if e.kind() == io::ErrorKind::TimedOut {
                    OutcomeKind::Timeout
                } else {
                    OutcomeKind::UpstreamError
                };
                let status = this.guard.status;
                this.guard.finish(
                    kind,
                    status,
                    Some(("upstream_stream".into(), e.to_string())),
                );
                match this.sse.as_mut() {
                    Some(sse) => {
                        sse.done = true;
                        Poll::Ready(sse.tail.terminal(MSG_UPSTREAM).map(Ok))
                    }
                    None => Poll::Ready(Some(Err(e))),
                }
            }
            Poll::Ready(None) => {
                let (kind, status) = (
                    if this.ok {
                        OutcomeKind::Completed
                    } else {
                        OutcomeKind::UpstreamError
                    },
                    this.guard.status,
                );
                this.guard.finish(kind, status, None);
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

// ---------------------------------------------------------------- helpers

fn json_response(status: u16, body: &Value) -> Response {
    let mut r = (
        StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
        body.to_string(),
    )
        .into_response();
    r.headers_mut().insert(
        "content-type",
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    r
}

fn error_body(message: &str) -> Value {
    json!({"error": {"message": message}})
}

fn typed_error(message: &str, kind: &str, code: Option<&str>) -> Value {
    let mut e = json!({"message": message, "type": kind});
    if let Some(code) = code {
        e["code"] = json!(code);
    }
    json!({ "error": e })
}

fn refuse(guard: &mut Guard, status: u16, stage: &str, body: &Value) -> Response {
    let msg = body["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    guard.finish(OutcomeKind::Refused, status, Some((stage.into(), msg)));
    json_response(status, body)
}

/// Parsed upstream failure details: JSON, else `{raw}`, empty → `{}`.
fn details(raw: &[u8]) -> Value {
    if raw.is_empty() {
        return json!({});
    }
    serde_json::from_slice(raw).unwrap_or_else(|_| json!({"raw": String::from_utf8_lossy(raw)}))
}

/// Gateway-set informational response header. A configured provider name that is not a valid
/// header value only omits this header; the relayed response is otherwise unaffected.
fn tag(r: &mut Response, name: &'static str, value: &str) {
    if let Ok(v) = HeaderValue::from_str(value) {
        r.headers_mut().insert(name, v);
    }
}

/// Relay a live upstream response: status + headers + tapped (and local-wrapped) body.
fn relay_stream(
    st: &AppState,
    route: Route,
    up: UpstreamResponse,
    mut guard: Guard,
    local: Option<&LocalLegContext>,
    extra: Option<&Candidate>,
) -> Response {
    guard.headers_after = Some(guard.started.elapsed());
    guard.status = up.status.as_u16();
    let ok = up.status.is_success();
    let sse = is_anthropic_sse(route, &up.headers).then(|| {
        let mut rx = st.cancel.subscribe();
        SseGuard {
            tail: SseTail::default(),
            cancelled: Box::pin(async move {
                // A dropped sender never cancels: wait forever.
                if rx.wait_for(|c| *c).await.is_err() {
                    std::future::pending::<()>().await;
                }
            }),
            done: false,
        }
    });
    let mut body: ByteStream = Box::pin(Tap {
        inner: up.body,
        guard,
        ok,
        sse,
    });
    if let Some(ctx) = local {
        body = local_leg::wrap_stream(body, ctx);
    }
    let mut r = Response::new(Body::from_stream(body));
    *r.status_mut() = up.status;
    *r.headers_mut() = up.headers;
    if let Some(c) = extra {
        tag(&mut r, "x-gateway-target-provider", c.provider.kind.token());
        tag(&mut r, "x-gateway-target-provider-name", &c.provider.name);
    }
    r
}

/// The shared send step: record the resolution, send (with the connect-only retry), and on
/// failure classify it once into (telemetry kind, stage, message).
async fn dispatch(
    st: &AppState,
    guard: &mut Guard,
    c: &Candidate,
    attempt_no: usize,
    prepared: &Prepared,
) -> Result<reqwest::Response, (OutcomeKind, &'static str, String)> {
    guard.resolved(c, &prepared.url, attempt_no);
    send(st, prepared).await.map_err(|f| {
        let (kind, stage) = f.classify();
        (kind, stage, f.message)
    })
}

/// Single-target relay (count_tokens, systemone): prepare, send, relay status + body verbatim.
async fn relay_one(
    st: &AppState,
    mut guard: Guard,
    c: &Candidate,
    route: Route,
    inbound: &HeaderMap,
    body: &Value,
) -> Response {
    let prepared = match prepare(st, c, route, inbound, body) {
        Ok(p) => p,
        Err(a) => {
            let status = a.status.unwrap_or(400);
            return refuse(&mut guard, status, a.stage, &error_body(&a.message));
        }
    };
    match dispatch(st, &mut guard, c, 0, &prepared).await {
        Ok(resp) => relay_stream(
            st,
            route,
            into_upstream(resp),
            guard,
            prepared.local.as_ref(),
            None,
        ),
        Err((kind, stage, message)) => {
            guard.finish(kind, 502, Some((stage.into(), message.clone())));
            json_response(502, &typed_error(&message, "api_error", None))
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

fn mismatch_body(model: &str, provider: &str, ingress: Ingress) -> Value {
    let proto = if ingress == Ingress::Chat {
        "OpenAI chat-completions"
    } else {
        "Anthropic Messages"
    };
    let msg = format!("Model \"{model}\" resolves to provider {provider}, which does not speak the {proto} protocol of this route; the gateway never converts protocols.");
    typed_error(&msg, "invalid_request_error", Some("protocol_mismatch"))
}

fn requested_model(body: &Value) -> String {
    body.get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn kind_name(k: UtilityKind) -> &'static str {
    match k {
        UtilityKind::Embedding => "embedding",
        UtilityKind::Rerank => "rerank",
    }
}

/// `requested` names a catalog (chat) id: `provider/model` or a bare id some provider lists.
fn is_catalog_id(cat: &Catalog, requested: &str) -> bool {
    let requested = requested.trim();
    let split = requested.split_once('/');
    cat.providers.iter().any(|p| {
        p.models.iter().any(|m| {
            m == requested
                || split
                    .is_some_and(|(h, r)| h.trim().eq_ignore_ascii_case(&p.name) && r.trim() == m)
        })
    })
}

/// A declared utility id that is not also a catalog chat id (the catalog wins on its routes).
fn utility_only<'a>(cat: &'a Catalog, requested: &str) -> Option<&'a crate::utility::UtilityEntry> {
    let (_, e) = cat.utility.lookup(requested)?;
    (!is_catalog_id(cat, requested)).then_some(e)
}

/// Ordered target resolution shared by the Messages-family and chat routes.
#[allow(clippy::result_large_err)]
fn resolve(
    cat: &Catalog,
    guard: &mut Guard,
    ingress: Ingress,
    requested: &str,
) -> Result<Vec<Target>, Response> {
    if let Some(e) = utility_only(cat, requested) {
        let msg = format!(
            "Model \"{}\" is a {} model served on {}, not on this route.",
            requested.trim(),
            kind_name(e.kind),
            e.kind.route()
        );
        let b = typed_error(&msg, "invalid_request_error", Some("wrong_route"));
        return Err(refuse(guard, 400, "route", &b));
    }
    match routing::resolve(&cat.providers, ingress, requested) {
        Resolved::Mismatch { model, provider } => Err(refuse(
            guard,
            400,
            "protocol",
            &mismatch_body(&model, &provider, ingress),
        )),
        Resolved::Targets(t) => Ok(t),
    }
}

/// Every POST route: admit (auth, peer cap), parse, serve, and hold the cap slot (if any)
/// until the response body ends.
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
    let r = match route {
        Route::Messages | Route::ChatCompletions => {
            fallthrough(st, &adm, route, headers, body).await
        }
        Route::CountTokens => count_tokens_inner(st, &adm, headers, body).await,
        Route::Systemone => systemone_inner(st, &adm, headers, body).await,
        Route::Embeddings => utility(st, &adm, headers, body, route, UtilityKind::Embedding).await,
        Route::Rerank => utility(st, &adm, headers, body, route, UtilityKind::Rerank).await,
    };
    hold(r, adm.permit)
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

/// Where a request is served: here, or relayed to the peers that advertise it.
enum Federated {
    Local,
    Peers(Vec<(usize, String)>),
}

/// `requested` is an id this node serves (any provider, any kind): local first.
fn served_here(cat: &Catalog, requested: &str) -> bool {
    is_catalog_id(cat, requested) || cat.utility.lookup(requested).is_some()
}

/// A provider a peer key may reach: this node's own local llama provider (native-messages
/// leg), or one the config allows that peer, never an `upstream-gateway` chain.
fn peer_may_use(st: &AppState, peer: usize, p: &crate::config::Provider) -> bool {
    use crate::config::Credential;
    if p.credential == Credential::UpstreamGateway {
        return false;
    }
    (p.native_messages && p.credential == Credential::ProviderKey)
        || st.peers.configs[peer]
            .allow_providers
            .iter()
            .any(|a| a.eq_ignore_ascii_case(&p.name))
}

/// A peer-key request stays inside the peer scope: its id is served here and every target
/// it would call is a provider that peer may use. Anything else is refused before resolution.
fn in_peer_scope(st: &AppState, cat: &Catalog, peer: usize, route: Route, requested: &str) -> bool {
    match route {
        Route::Embeddings | Route::Rerank => cat.utility.lookup(requested).is_some(),
        Route::Systemone => false,
        _ => {
            if utility_only(cat, requested).is_some() {
                return true; // refused locally as `wrong_route`, no upstream call
            }
            match routing::resolve(&cat.providers, route.ingress(), requested) {
                Resolved::Mismatch { .. } => true, // the protocol refusal, no upstream call
                Resolved::Targets(t) => {
                    let ok: Vec<_> = t.iter().filter_map(|t| t.plan.as_ref().ok()).collect();
                    !ok.is_empty() && ok.iter().all(|c| peer_may_use(st, peer, &c.provider))
                }
            }
        }
    }
}

/// The federation decision (plan `inference-federation`): an id served here never leaves the
/// node; a peer-key request is scope-checked and never relayed; a hop-marked request is never
/// relayed onward; otherwise the peers advertising the id, config order.
#[allow(clippy::result_large_err)]
fn federate(
    st: &AppState,
    cat: &Catalog,
    adm: &Admitted,
    guard: &mut Guard,
    route: Route,
    requested: &str,
) -> Result<Federated, Response> {
    if let Caller::Peer(i) = adm.caller {
        if in_peer_scope(st, cat, i, route, requested) {
            return Ok(Federated::Local);
        }
        let msg = format!(
            "Model \"{}\" is not served by this node to peers on {}.",
            requested.trim(),
            route.path()
        );
        let b = typed_error(&msg, "permission_error", Some(SCOPE_CODE));
        return Err(refuse(guard, 403, "peer_scope", &b));
    }
    if adm.marked || st.peers.is_empty() || served_here(cat, requested) {
        return Ok(Federated::Local);
    }
    match st.peers.advertisers(requested, route.model_kind()) {
        v if v.is_empty() => Ok(Federated::Local),
        v => Ok(Federated::Peers(v)),
    }
}

/// The peer relay: peers in order, the next one only on a failure before a connection was
/// established or on that peer's explicit cap refusal, all inside the pre-connect budget.
/// The leg is `Leg::Peer` (upstream-gateway header rules + the hop mark), the body's `model`
/// the id as the peer advertises it.
async fn relay_peer(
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

async fn fallthrough(
    st: &Arc<AppState>,
    adm: &Admitted,
    route: Route,
    inbound: &HeaderMap,
    body: Value,
) -> Response {
    let ingress = route.ingress();
    let cat = st.catalog.snapshot();
    let mut guard = start(st, &cat, route, &body);
    let requested = requested_model(&body);
    match federate(st, &cat, adm, &mut guard, route, &requested) {
        Err(r) => return r,
        Ok(Federated::Peers(v)) => return relay_peer(st, guard, route, inbound, &body, v).await,
        Ok(Federated::Local) => {}
    }
    let targets = match resolve(&cat, &mut guard, ingress, &requested) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let mut attempts: Vec<Attempt> = Vec::new();
    let mut upstream_called = false;
    for (i, t) in targets.iter().enumerate() {
        let last = i + 1 == targets.len();
        let planned = match &t.plan {
            Ok(c) => prepare(st, c, route, inbound, &body).map(|p| (c, p)),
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
        let resp = match dispatch(st, &mut guard, c, i, &prepared).await {
            Ok(r) => r,
            Err((_, stage, message)) => {
                attempts.push(attempt(&c.provider, stage, 502, message));
                continue;
            }
        };
        if resp.status().is_success() {
            return relay_stream(
                st,
                route,
                into_upstream(resp),
                guard,
                prepared.local.as_ref(),
                Some(c),
            );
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
            return r;
        }
        attempts.push(Attempt {
            provider: c.provider.clone(),
            stage: "upstream_response",
            message: "Upstream request failed.".into(),
            status: Some(status.as_u16()),
            details: Some(details(&raw)),
        });
    }
    if let Some(a) = attempts
        .last()
        .filter(|a| !upstream_called && a.stage == NO_CALLER_CRED_STAGE)
    {
        let (status, msg) = (a.status.unwrap_or(401), a.message.clone());
        return refuse(&mut guard, status, NO_CALLER_CRED_STAGE, &error_body(&msg));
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
    json_response(status, &payload)
}

pub async fn count_tokens(State(st): St, src: Source, headers: HeaderMap, raw: Bytes) -> Response {
    inference(&st, src, &headers, &raw, Route::CountTokens).await
}

async fn count_tokens_inner(
    st: &Arc<AppState>,
    adm: &Admitted,
    headers: &HeaderMap,
    body: Value,
) -> Response {
    let st: &AppState = st;
    let cat = st.catalog.snapshot();
    let mut guard = start(st, &cat, Route::CountTokens, &body);
    let requested = requested_model(&body);
    match federate(st, &cat, adm, &mut guard, Route::CountTokens, &requested) {
        Err(r) => return r,
        Ok(Federated::Peers(v)) => {
            return relay_peer(st, guard, Route::CountTokens, headers, &body, v).await
        }
        Ok(Federated::Local) => {}
    }
    let candidate = match resolve(&cat, &mut guard, Ingress::CountTokens, &requested) {
        Ok(t) => t
            .into_iter()
            .find_map(|t| t.plan.ok())
            .filter(|c| !c.model.is_empty()),
        Err(r) => return r,
    };
    let Some(c) = candidate else {
        let shown = if requested.is_empty() {
            "(none)"
        } else {
            &requested
        };
        let msg = format!("Model not found for /v1/messages/count_tokens: {shown}");
        let b = typed_error(&msg, "invalid_request_error", Some("model_not_found"));
        return refuse(&mut guard, 404, "model_resolution", &b);
    };
    relay_one(st, guard, &c, Route::CountTokens, headers, &body).await
}

/// 0013: strict allowlist, provider-credential-only bearer, verbatim relay.
pub async fn systemone(State(st): St, src: Source, headers: HeaderMap, raw: Bytes) -> Response {
    inference(&st, src, &headers, &raw, Route::Systemone).await
}

async fn systemone_inner(
    st: &Arc<AppState>,
    adm: &Admitted,
    headers: &HeaderMap,
    body: Value,
) -> Response {
    let st: &AppState = st;
    let cat = st.catalog.snapshot();
    let mut guard = start(st, &cat, Route::Systemone, &body);
    if let Caller::Peer(_) = adm.caller {
        let b = typed_error(
            "/v1/systemone is not served to peers.",
            "permission_error",
            Some(SCOPE_CODE),
        );
        return refuse(&mut guard, 403, "peer_scope", &b);
    }
    let requested = body.get("model").and_then(Value::as_str);
    let target = requested
        .map(str::trim)
        .and_then(|m| m.split_once('/'))
        .and_then(|(name, model)| {
            let p = cat
                .providers
                .iter()
                .find(|p| p.name == name && p.kind == Kind::Systemone)?;
            (!p.models.is_empty() && p.models.iter().any(|m| m == model))
                .then(|| (p.clone(), model.to_string()))
        });
    let Some((p, model)) = target else {
        let shown = requested.filter(|m| !m.is_empty()).unwrap_or("(none)");
        let msg = format!("Model not found for /v1/systemone: {shown}");
        let b = typed_error(&msg, "invalid_request_error", Some("model_not_found"));
        return refuse(&mut guard, 404, "model_resolution", &b);
    };
    if p.baseurl.is_none() || p.apikey.is_none() {
        let msg = format!(
            "Provider {} is not configured with a baseurl and credential.",
            p.name
        );
        let b = typed_error(&msg, "api_error", Some("provider_not_configured"));
        return refuse(&mut guard, 503, "provider_config", &b);
    }
    // The leg is unused: `Route::Systemone` has its own URL and header case in `upstream`.
    let c = Candidate {
        provider: p,
        model,
        leg: Leg::OpenAiChat,
    };
    relay_one(st, guard, &c, Route::Systemone, headers, &body).await
}

pub async fn embeddings(State(st): St, src: Source, headers: HeaderMap, raw: Bytes) -> Response {
    inference(&st, src, &headers, &raw, Route::Embeddings).await
}

pub async fn rerank(State(st): St, src: Source, headers: HeaderMap, raw: Bytes) -> Response {
    inference(&st, src, &headers, &raw, Route::Rerank).await
}

/// `/v1/embeddings`, `/v1/rerank`: a declared utility id of the route's kind only, relayed
/// non-streaming to its local provider with only `model` rewritten (the `prepare` seam).
async fn utility(
    st: &AppState,
    adm: &Admitted,
    headers: &HeaderMap,
    body: Value,
    route: Route,
    kind: UtilityKind,
) -> Response {
    let cat = st.catalog.snapshot();
    let mut guard = start(st, &cat, route, &body);
    let requested = requested_model(&body);
    match federate(st, &cat, adm, &mut guard, route, &requested) {
        Err(r) => return r,
        Ok(Federated::Peers(v)) => return relay_peer(st, guard, route, headers, &body, v).await,
        Ok(Federated::Local) => {}
    }
    let path = kind.route();
    let c = match cat.utility.lookup(&requested) {
        Some((p, e)) if e.kind == kind => Candidate {
            provider: p.clone(),
            model: e.id.clone(),
            leg: Leg::OpenAiChat,
        },
        Some((_, e)) => {
            let msg = format!(
                "Model \"{}\" is a {} model served on {}, not on {path}.",
                requested.trim(),
                kind_name(e.kind),
                e.kind.route()
            );
            let b = typed_error(&msg, "invalid_request_error", Some("wrong_route"));
            return refuse(&mut guard, 400, "route", &b);
        }
        None if is_catalog_id(&cat, &requested) => {
            let msg = format!(
                "Model \"{}\" is not a {} model; {path} serves only declared utility ids.",
                requested.trim(),
                kind_name(kind)
            );
            let b = typed_error(&msg, "invalid_request_error", Some("wrong_route"));
            return refuse(&mut guard, 400, "route", &b);
        }
        None => {
            let shown = if requested.is_empty() {
                "(none)"
            } else {
                &requested
            };
            let msg = format!("Model not found for {path}: {shown}");
            let b = typed_error(&msg, "invalid_request_error", Some("model_not_found"));
            return refuse(&mut guard, 404, "model_resolution", &b);
        }
    };
    relay_one(st, guard, &c, route, headers, &body).await
}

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
}

impl ListEntry {
    fn extra(&self, mut v: Value) -> Value {
        if let Some(n) = self.limit {
            v["max_input_tokens"] = json!(n);
        }
        if let Some(k) = self.kind {
            v["kind"] = json!(kind_name(k));
        }
        if let Some(n) = &self.node {
            v["node"] = json!(n);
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
/// only what this node serves itself: its local llama provider's ids and its utility ids —
/// never hosted, codex, chain or peer-learned ids.
pub async fn models(State(st): St, src: Source, headers: HeaderMap) -> Response {
    let caller = match authenticate(&st, &headers, &src) {
        Ok(c) => c,
        Err(r) => return r,
    };
    // Claude Code sends `anthropic-version`/`anthropic-beta`; anything else gets the OpenAI list.
    let anthropic =
        hdr(&headers, "anthropic-version").is_some() || hdr(&headers, "anthropic-beta").is_some();
    let cat = st.catalog.snapshot();
    let peer_view = matches!(caller, Caller::Peer(_));
    let node = st.settings.node_name.clone();
    let mut list: Vec<ListEntry> = Vec::new();
    let push = |list: &mut Vec<ListEntry>, e: ListEntry| {
        if !list.iter().any(|x| x.id == e.id) {
            list.push(e);
        }
    };
    for p in &cat.providers {
        if peer_view
            && !(p.native_messages && p.credential == crate::config::Credential::ProviderKey)
        {
            continue;
        }
        for m in p.models.iter().filter(|m| !m.is_empty()) {
            let e = ListEntry {
                id: format!("{}/{m}", p.name),
                display: m.clone(),
                owner: p.name.clone(),
                limit: None,
                kind: None,
                node: node.clone(),
                nodes: Vec::new(),
            };
            push(&mut list, e);
        }
    }
    // Utility ids after the catalog ids (additive), each with its kind and declared limit.
    for (p, e) in &cat.utility.entries {
        let entry = ListEntry {
            id: format!("{}/{}", p.name, e.id),
            display: e.id.clone(),
            owner: p.name.clone(),
            limit: e.max_input_tokens.map(std::num::NonZeroU64::get),
            kind: Some(e.kind),
            node: node.clone(),
            nodes: Vec::new(),
        };
        push(&mut list, entry);
    }
    if !peer_view {
        let me = node.clone().unwrap_or_else(|| "local".into());
        for (i, models) in st.peers.advertised() {
            if st.peers.configs[i].outbound_key.is_none() {
                continue;
            }
            let name = st.peers.configs[i].name.clone();
            for m in models {
                let kind = match m.kind {
                    ModelKind::Chat => None,
                    ModelKind::Embedding => Some(UtilityKind::Embedding),
                    ModelKind::Rerank => Some(UtilityKind::Rerank),
                };
                if let Some(e) = list.iter_mut().find(|e| e.id == m.id) {
                    if e.nodes.is_empty() {
                        let first = e.node.clone().unwrap_or_else(|| me.clone());
                        e.nodes.push((first, e.limit));
                    }
                    e.nodes.push((name.clone(), m.max_input_tokens));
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
                });
            }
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
    });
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

    #[test]
    fn request_ids_are_distinct() {
        let (a, b) = (request_id(), request_id());
        assert_ne!(a, b);
        assert_eq!(a.len(), 33);
        assert_eq!(a[..17], b[..17]);
    }
}
