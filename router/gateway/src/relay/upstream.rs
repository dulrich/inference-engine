//! The upstream half of the relay: URL rule, header build, body preparation, send + retry,
//! and the one failure → telemetry-kind mapping every handler shares.
//!
//! Inbound header policy (B4): a header the gateway *forwards* is copied as its raw
//! `HeaderValue`, so forwarding cannot fail and nothing is dropped. A header the gateway must
//! *read as text* (the `authorization` bearer and the peer key header) is read through
//! [`hdr`], where a value that is not visible ASCII counts as absent — that is the one explicit
//! skip, and it only ever turns a request into the absent-header case (the documented 401 when
//! no caller credential exists). `anthropic-version` and `anthropic-beta` are forwarded raw.

use super::Route;
use crate::app::AppState;
use crate::auth;
use crate::config::{Credential, Provider};
use crate::local_leg::{self, LocalLegContext};
use crate::routing::{Attempt, Candidate, Leg};
use crate::telemetry::OutcomeKind;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::Value;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use super::ByteStream;

pub struct UpstreamResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: ByteStream,
}

impl UpstreamResponse {
    /// A response already read whole, relayed as one chunk.
    pub(crate) fn from_bytes(status: StatusCode, headers: HeaderMap, raw: Bytes) -> Self {
        UpstreamResponse {
            status,
            headers,
            body: Box::pin(futures_util::stream::once(async move { Ok(raw) })),
        }
    }
}

/// The stage of a failure before a connection was established (the yieldable failure).
pub(crate) const CONNECT_STAGE: &str = "upstream_connect";
/// The stage of a failure after the upstream answered (its body unreadable or an error status).
pub(crate) const RESPONSE_STAGE: &str = "upstream_response";

/// What a 503 body says, for the relay loops: a peer's concurrency-cap refusal, a typed
/// `target_unavailable` (with its reason text, empty when absent), or anything else (relayed).
pub(crate) enum Typed503 {
    Cap,
    Unavailable(String),
    Other,
}

/// The one 503 classifier `relay_one`, `fallthrough` and `relay_peer` share.
pub(crate) fn classify_503(raw: &[u8]) -> Typed503 {
    let Ok(v) = serde_json::from_slice::<Value>(raw) else {
        return Typed503::Other;
    };
    let code = &v["error"]["code"];
    if code == crate::peers::CAP_CODE {
        Typed503::Cap
    } else if code == crate::federation::UNAVAILABLE_CODE {
        let reason = v["error"]["reason"].as_str().unwrap_or_default();
        Typed503::Unavailable(reason.to_string())
    } else {
        Typed503::Other
    }
}

#[derive(Clone, Debug)]
pub struct UpstreamFailure {
    pub timeout: bool,
    pub message: String,
}

impl UpstreamFailure {
    /// The single failure → (telemetry kind, stage) mapping (P1).
    pub(crate) fn classify(&self) -> (OutcomeKind, &'static str) {
        if self.timeout {
            (OutcomeKind::Timeout, "upstream_timeout")
        } else {
            (OutcomeKind::UpstreamError, CONNECT_STAGE)
        }
    }
}

/// Text read of an inbound header; empty or non-visible-ASCII counts as absent (module doc).
pub(crate) fn hdr<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    h.get(name)
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty())
}

/// Raw inbound header for forwarding; empty counts as absent, any other value is forwarded.
fn fwd<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a HeaderValue> {
    h.get(name).filter(|v| !v.is_empty())
}

fn bearer_of(raw: &[u8]) -> HeaderValue {
    HeaderValue::from_bytes(&[b"Bearer ", raw].concat())
        .expect("`Bearer ` + bytes of an existing HeaderValue is a valid HeaderValue")
}

const HOP_BY_HOP: [&str; 9] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "content-length",
];

pub(crate) fn relay_headers(src: &HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (k, v) in src {
        if !HOP_BY_HOP.contains(&k.as_str()) && k.as_str() != "host" {
            out.append(k.clone(), v.clone());
        }
    }
    out
}

fn io_err(e: reqwest::Error) -> io::Error {
    let kind = if e.is_timeout() {
        io::ErrorKind::TimedOut
    } else {
        io::ErrorKind::Other
    };
    io::Error::new(kind, e.to_string())
}

pub(crate) fn failure(e: reqwest::Error) -> UpstreamFailure {
    UpstreamFailure {
        timeout: e.is_timeout(),
        message: format!("Failed to reach upstream provider: {e}"),
    }
}

pub(crate) fn upstream_url(c: &Candidate, route: Route) -> Option<String> {
    let base = c.provider.baseurl.as_deref()?.trim_end_matches('/');
    let v1 = if base.ends_with("/v1") {
        base.to_string()
    } else {
        format!("{base}/v1")
    };
    Some(match (c.leg, route) {
        // A peer router serves the same route path this router does.
        (Leg::Peer, r) => format!("{v1}{}", r.path().trim_start_matches("/v1")),
        (_, Route::Systemone) => format!("{base}/systemone"),
        // Utility legs: the local OpenAI-kind provider's base already ends in `/v1`.
        (_, Route::Embeddings) => format!("{base}/embeddings"),
        (_, Route::Rerank) => format!("{base}/rerank"),
        (Leg::OpenAiChat, _) => format!("{base}/chat/completions"),
        (_, Route::CountTokens) => format!("{v1}/messages/count_tokens"),
        (Leg::LocalMessages, _) => format!("{base}/messages"),
        (Leg::Anthropic, _) => format!("{base}/v1/messages"),
    })
}

pub(crate) fn attempt(
    p: &Arc<Provider>,
    stage: &'static str,
    status: u16,
    message: String,
) -> Attempt {
    Attempt {
        provider: p.clone(),
        stage,
        message,
        status: Some(status),
        details: None,
    }
}

fn no_credential(p: &Arc<Provider>) -> Attempt {
    let msg = "has no configured credential; the caller's credential is never forwarded.";
    config_error(p, format!("Provider {} {msg}", p.name))
}

/// A `provider_config` 503: the gateway's own configuration cannot serve this target.
fn config_error(p: &Arc<Provider>, message: String) -> Attempt {
    attempt(p, "provider_config", 503, message)
}

/// A gateway-constructed header value from config (a key, the default version). A value that
/// is not header-safe (e.g. a stray newline in an env var) is a recorded refusal, never a panic.
#[allow(clippy::result_large_err)]
fn config_value(p: &Arc<Provider>, what: &str, s: &str) -> Result<HeaderValue, Attempt> {
    HeaderValue::from_str(s).map_err(|_| {
        config_error(
            p,
            format!("Provider {} {what} is not a valid header value.", p.name),
        )
    })
}

/// The request reached this router over a peer link: it carries the hop mark (a relaying
/// router always adds it) or presents a peer inbound key (an admitted peer key is exactly
/// `Caller::Peer`, `auth::classify_conn`). Named bridge clients and local keys are not peers.
fn peer_origin(st: &AppState, inbound: &HeaderMap) -> bool {
    inbound.contains_key(crate::peers::HOP_HEADER)
        || hdr(inbound, auth::HEADER).is_some_and(|k| st.peers.by_inbound_key(k).is_some())
}

/// Whether the provider gets the peer-origin mark: a provider-key Anthropic-protocol provider
/// on a loopback baseurl (the node's codex-sidecar), never Anthropic, OpenRouter, a chained
/// router, a peer or any remote provider.
fn marks_peer_origin(c: &Candidate) -> bool {
    c.leg == Leg::Anthropic
        && c.provider.credential == Credential::ProviderKey
        && c.provider.baseurl.as_deref().is_some_and(loopback_baseurl)
}

/// `http://127.0.0.1…`, `http://localhost…` or `http://[::1]…` (any port/path).
pub(crate) fn loopback_baseurl(u: &str) -> bool {
    let Some(rest) = u
        .strip_prefix("http://")
        .or_else(|| u.strip_prefix("https://"))
    else {
        return false;
    };
    let auth = rest.split(['/', '?', '#']).next().unwrap_or("");
    if auth.contains('@') {
        return false;
    }
    let host = if let Some(v6) = auth.strip_prefix('[') {
        v6.split(']').next().unwrap_or("")
    } else {
        auth.split(':').next().unwrap_or("")
    };
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

/// Upstream header set, built from scratch per route and leg (0001, 0013).
#[allow(clippy::result_large_err)] // internal, cold path
pub(crate) fn upstream_headers(
    st: &AppState,
    c: &Candidate,
    route: Route,
    inbound: &HeaderMap,
) -> Result<HeaderMap, Attempt> {
    let p = &c.provider;
    let mut h = HeaderMap::new();
    h.insert("content-type", HeaderValue::from_static("application/json"));
    let copy = |h: &mut HeaderMap, name: &'static str| {
        if let Some(v) = fwd(inbound, name) {
            h.insert(HeaderName::from_static(name), v.clone());
        }
    };
    if route == Route::Systemone {
        // 0013: provider bearer only; no caller header is ever forwarded.
        let key = p.apikey.as_deref().ok_or_else(|| no_credential(p))?;
        h.insert(
            "authorization",
            config_value(p, "credential", &format!("Bearer {key}"))?,
        );
        return Ok(h);
    }
    if c.leg == Leg::OpenAiChat {
        copy(&mut h, "openai-organization");
        copy(&mut h, "openai-project");
    } else {
        let version = match fwd(inbound, "anthropic-version") {
            Some(v) => v.clone(),
            None => config_value(p, "anthropic version", &st.settings.anthropic_version)?,
        };
        h.insert("anthropic-version", version);
        copy(&mut h, "anthropic-beta");
        if route == Route::Messages || p.credential != Credential::ProviderKey {
            copy(&mut h, "user-agent");
        }
    }
    if c.leg == Leg::Peer {
        h.insert(
            HeaderName::from_static(crate::peers::HOP_HEADER),
            HeaderValue::from_static("1"),
        );
    }
    if peer_origin(st, inbound) && marks_peer_origin(c) {
        h.insert(
            HeaderName::from_static(crate::peers::PEER_ORIGIN_HEADER),
            HeaderValue::from_static("1"),
        );
    }
    match (&p.apikey, p.credential) {
        (None, Credential::CallerOauthPassthrough) if c.leg == Leg::Anthropic => {
            if let Some(key) = fwd(inbound, "x-api-key") {
                h.insert("x-api-key", key.clone());
                h.insert("authorization", bearer_of(key.as_bytes()));
            } else if let Some(token) = hdr(inbound, "authorization").and_then(auth::bearer) {
                // 0001: an OAuth passthrough bearer is sent as `authorization` alone.
                h.insert("authorization", bearer_of(token.as_bytes()));
            } else {
                // Pin 9: refuse clearly with 401, no upstream call.
                return Err(attempt(p, NO_CALLER_CRED_STAGE, 401, NO_CALLER_CRED.into()));
            }
        }
        (Some(key), Credential::UpstreamGateway) if matches!(c.leg, Leg::Anthropic | Leg::Peer) => {
            // Router chaining: the gateway key alone; the caller's `authorization`, `x-api-key`
            // and `x-gateway-key` are never copied (the header set is built from scratch).
            h.insert(auth::HEADER, config_value(p, "credential", key)?);
        }
        (Some(key), Credential::ProviderKey) => {
            let leg = c.leg;
            h.insert(
                "authorization",
                config_value(p, "credential", &format!("Bearer {key}"))?,
            );
            if leg == Leg::Anthropic {
                h.insert("x-api-key", config_value(p, "credential", key)?);
            }
        }
        // Unkeyed provider-key legs (and, unreachably, a keyed passthrough: refused at load).
        _ => return Err(no_credential(p)),
    }
    Ok(h)
}

pub(crate) const NO_CALLER_CRED_STAGE: &str = "caller_credential";
const NO_CALLER_CRED: &str = "No caller credential for the anthropic provider.";

pub(crate) fn is_streaming(body: &Value) -> bool {
    body.get("stream") == Some(&Value::Bool(true))
}

pub(crate) struct Prepared {
    pub url: String,
    headers: HeaderMap,
    body: Bytes,
    pub local: Option<LocalLegContext>,
    /// A label request's delivered effort (`effortDelivered`): the level the backend
    /// translation sends, `None` when the leg cannot report it (peer, chain, no row).
    pub delivered: Option<String>,
}

/// The level a leg delivers for a label's requested `level`: an Anthropic-protocol leg passes
/// `output_config.effort` through, except a codex (loopback sidecar) leg reports the level
/// clamped against the model's listed set in the codex model file (highest listed at or below,
/// else the lowest listed), or nothing when that set is unknown; a peer or a chained router
/// reports nothing (the remote router translates).
fn delivered_on(
    c: &Candidate,
    level: &str,
    codex: &crate::codex_models::CodexModels,
) -> Option<String> {
    match (c.leg, c.provider.credential) {
        (Leg::Peer, _) | (_, Credential::UpstreamGateway) => None,
        (Leg::Anthropic, Credential::ProviderKey)
            if c.provider.baseurl.as_deref().is_some_and(loopback_baseurl) =>
        {
            codex.clamp(&c.provider.name, &c.model, level)
        }
        (Leg::Anthropic, _) => Some(level.to_string()),
        _ => None,
    }
}

#[allow(clippy::result_large_err)]
pub(crate) fn prepare(
    st: &AppState,
    c: &Candidate,
    route: Route,
    inbound: &HeaderMap,
    body: &Value,
    effort: Option<&str>,
) -> Result<Prepared, Attempt> {
    let url = upstream_url(c, route).ok_or_else(|| {
        config_error(
            &c.provider,
            format!("Provider {} has no baseurl.", c.provider.name),
        )
    })?;
    let headers = upstream_headers(st, c, route, inbound)?;
    let mut out = body.clone();
    out["model"] = Value::String(c.model.clone());
    let local = (c.leg == Leg::LocalMessages).then(|| LocalLegContext {
        provider: c.provider.clone(),
        model: c.model.clone(),
        route,
        streaming: is_streaming(body),
    });
    let chat = matches!(route, Route::Messages | Route::CountTokens);
    let mut delivered = None;
    if let Some(ctx) = &local {
        let (b, d) = local_leg::transform_body_with(out, ctx, effort.filter(|_| chat));
        out = b;
        delivered = d.map(str::to_string);
    } else if let (Some(level), true) = (effort, chat) {
        // A label's effort is the authoritative requested level on every non-local leg.
        if !out.get("output_config").is_some_and(Value::is_object) {
            out["output_config"] = Value::Object(serde_json::Map::new());
        }
        out["output_config"]["effort"] = Value::String(level.to_string());
        // A client `thinking: disabled` would win the derivation downstream (0007/0009 on a
        // peer's or chained router's local leg): the label's level is authoritative, so drop it.
        if crate::effort::thinking_disabled(&out) {
            if let Some(o) = out.as_object_mut() {
                o.remove("thinking");
            }
        }
        delivered = delivered_on(c, level, &st.catalog.snapshot().codex);
    }
    Ok(Prepared {
        delivered,
        url,
        headers,
        // serde_json `arbitrary_precision` keeps number text (B2): only rewritten fields change.
        body: Bytes::from(out.to_string()),
        local,
    })
}

pub(crate) async fn send_once(
    st: &AppState,
    p: &Prepared,
) -> Result<reqwest::Response, reqwest::Error> {
    st.client
        .post(&p.url)
        .headers(p.headers.clone())
        .body(p.body.clone())
        .send()
        .await
}

/// One retry on the same target after 150 ms only when the connection was never established
/// (`is_connect`): the request cannot have reached upstream, so a metered POST never runs
/// twice. A reset after the request was written, a timeout, or any status is not retried (S2).
pub(crate) async fn send(
    st: &AppState,
    p: &Prepared,
) -> Result<reqwest::Response, UpstreamFailure> {
    match send_once(st, p).await {
        Err(e) if e.is_connect() => {
            tokio::time::sleep(Duration::from_millis(150)).await;
            send_once(st, p).await.map_err(failure)
        }
        r => r.map_err(failure),
    }
}

pub(crate) fn into_upstream(resp: reqwest::Response) -> UpstreamResponse {
    let status = resp.status();
    let headers = relay_headers(resp.headers());
    UpstreamResponse {
        status,
        headers,
        body: Box::pin(resp.bytes_stream().map(|r| r.map_err(io_err))),
    }
}

/// A local-leg response read whole (a JSON body, not a stream): status, relay headers, bytes.
pub(crate) async fn buffered(
    resp: reqwest::Response,
) -> Result<(StatusCode, HeaderMap, Bytes), reqwest::Error> {
    let (status, headers) = (resp.status(), relay_headers(resp.headers()));
    Ok((status, headers, resp.bytes().await?))
}

/// The upstream response is an Anthropic SSE stream (`text/event-stream`).
pub(crate) fn is_event_stream(h: &HeaderMap) -> bool {
    h.get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.trim_start()
                .to_ascii_lowercase()
                .starts_with("text/event-stream")
        })
}

#[cfg(test)]
mod tests {
    use super::loopback_baseurl;

    #[test]
    fn loopback_baseurls_only() {
        for u in [
            "http://127.0.0.1:4877/codex-a",
            "http://localhost:4877",
            "http://[::1]:4877/x",
        ] {
            assert!(loopback_baseurl(u), "{u}");
        }
        for u in [
            "https://api.anthropic.com",
            "https://openrouter.ai/api",
            "http://192.0.2.2:4813",
            "http://127.0.0.1.evil.test/x",
            "http://user@127.0.0.1/x",
            "127.0.0.1:4877",
        ] {
            assert!(!loopback_baseurl(u), "{u}");
        }
    }
}

#[cfg(test)]
mod delivered_tests {
    use super::delivered_on;
    use crate::routing::{Candidate, Leg};
    use serde_json::json;

    fn candidate(name: &str, base: &str, model: &str) -> Candidate {
        let cfg = json!({"providers": [{"name": name, "type": "anthropic", "apikey": "k", "baseurl": base}]});
        let env = |k: &str| (k == "AUTH_STATIC_API_KEYS").then(|| "gk".to_string());
        let s = crate::config::from_json(&cfg, &env).unwrap();
        Candidate {
            provider: s.providers[0].clone(),
            model: model.into(),
            leg: Leg::Anthropic,
        }
    }

    #[test]
    fn codex_leg_clamps_against_the_file_or_reports_nothing() {
        let file = crate::codex_models::check(
            json!({"schema": "codex-models-v1", "personas": {"codex-a": {"models": {
                "m": {"displayName": "M", "default": "medium", "efforts": ["medium", "high"]}}}}})
            .to_string()
            .as_bytes(),
        )
        .unwrap();
        let none = crate::codex_models::CodexModels::default();
        let c = candidate("codex-a", "http://127.0.0.1:4877/codex-a", "m");
        assert_eq!(delivered_on(&c, "max", &file).as_deref(), Some("high"));
        assert_eq!(delivered_on(&c, "low", &file).as_deref(), Some("medium"));
        assert_eq!(delivered_on(&c, "medium", &file).as_deref(), Some("medium"));
        // Unknown set (no file, or an id the file does not list): nothing, never a guess.
        assert_eq!(delivered_on(&c, "xhigh", &none), None);
        let other = candidate("codex-a", "http://127.0.0.1:4877/codex-a", "old");
        assert_eq!(delivered_on(&other, "low", &file), None);
        // A hosted Anthropic-protocol leg passes the level through unchanged.
        let hosted = candidate("or-anthropic", "https://openrouter.ai/api", "x");
        assert_eq!(delivered_on(&hosted, "max", &file).as_deref(), Some("max"));
    }
}
