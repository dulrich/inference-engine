//! The telemetry guard, the tapped relay body and the stream cut: a relayed Anthropic SSE
//! stream that ends early gets exactly one terminal error frame.

use super::reply::tag;
use super::upstream::{is_streaming, UpstreamResponse};
use super::{ByteStream, Route};
use crate::app::AppState;
use crate::catalog::Catalog;
use crate::local_leg::{self, FrameGate, LocalLegContext};
use crate::routing::Candidate;
use crate::telemetry::{Outcome, OutcomeKind, RequestStart, RequestTelemetry, Resolution};
use axum::body::Body;
use axum::http::HeaderMap;
use axum::response::Response;
use bytes::Bytes;
use futures_util::Stream;
use serde_json::{json, Value};
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime};

// ---------------------------------------------------------------- telemetry guard + tap

/// Owns the per-request telemetry handle; `Drop` before `finish` = client disconnect.
pub(crate) struct Guard {
    handle: Option<Box<dyn RequestTelemetry>>,
    pub(super) started: Instant,
    pub(super) headers_after: Option<Duration>,
    status: u16,
}

impl Guard {
    pub(crate) fn finish(
        &mut self,
        kind: OutcomeKind,
        status: u16,
        error: Option<(String, String)>,
    ) {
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

    pub(crate) fn resolved(&mut self, c: &Candidate, url: &str, attempt: usize) {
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
    pub(crate) fn resolved_peer(&mut self, peer: &str, model: &str, route: Route, attempt: usize) {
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

    /// The admitted named client (`client` in the record; the name, never a credential).
    pub(crate) fn client(&mut self, name: &str) {
        if let Some(h) = self.handle.as_mut() {
            h.client(name);
        }
    }

    /// The live serving-policy revision (`policyRevision`).
    pub(crate) fn policy_revision(&mut self, revision: &str) {
        if let Some(h) = self.handle.as_mut() {
            h.policy_revision(revision);
        }
    }

    /// A label request (`label`, `effort`).
    pub(crate) fn label(&mut self, label: &str, effort: Option<&str>) {
        if let Some(h) = self.handle.as_mut() {
            h.label(label, effort);
        }
    }

    /// The delivered effort of the leg being sent (`effortDelivered`; label requests only).
    pub(crate) fn effort_delivered(&mut self, delivered: Option<&str>) {
        if let Some(h) = self.handle.as_mut() {
            h.effort_delivered(delivered);
        }
    }

    pub(crate) fn chunk(&mut self, b: &[u8]) {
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

pub(crate) fn start(st: &AppState, cat: &Catalog, route: Route, body: &Value) -> Guard {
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
    /// A rewritten overflow error frame was relayed: it is the stream's one terminal error.
    errored: bool,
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
        if self.stopped || self.errored {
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
    /// Local `/v1/messages` leg only: the frame-granular context-overflow rewrite.
    gate: Option<FrameGate>,
    /// The inner stream has ended (a held partial frame is being flushed).
    inner_ended: bool,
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
        let polled = match this.sse.as_mut() {
            Some(sse) if sse.inner_ended => Poll::Ready(None),
            _ => this.inner.as_mut().poll_next(cx),
        };
        match polled {
            Poll::Ready(Some(Ok(b))) => {
                this.guard.chunk(&b);
                let mut b = b;
                if let Some(sse) = this.sse.as_mut() {
                    if let Some(gate) = sse.gate.as_mut() {
                        let (out, found) = gate.feed(&b);
                        if let Some(o) = found {
                            sse.tail.errored = true;
                            let status = this.guard.status;
                            this.guard.finish(
                                OutcomeKind::UpstreamError,
                                status,
                                Some(("upstream_response".into(), o.upstream)),
                            );
                        }
                        if out.is_empty() {
                            // A candidate frame is being held: nothing to relay yet.
                            cx.waker().wake_by_ref();
                            return Poll::Pending;
                        }
                        b = Bytes::from(out);
                    }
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
                        let mut out = Vec::new();
                        if let Some(gate) = sse.gate.as_mut() {
                            out = gate.flush();
                            sse.tail.observe(&out);
                        }
                        if let Some(t) = sse.tail.terminal(MSG_UPSTREAM) {
                            out.extend_from_slice(&t);
                        }
                        Poll::Ready((!out.is_empty()).then(|| Ok(Bytes::from(out))))
                    }
                    None => Poll::Ready(Some(Err(e))),
                }
            }
            Poll::Ready(None) => {
                if let Some(sse) = this.sse.as_mut() {
                    let held = sse.gate.as_mut().map(FrameGate::flush).unwrap_or_default();
                    if !held.is_empty() {
                        sse.inner_ended = true;
                        sse.tail.observe(&held);
                        return Poll::Ready(Some(Ok(Bytes::from(held))));
                    }
                }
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

/// Relay a live upstream response: status + headers + tapped (and local-wrapped) body.
pub(crate) fn relay_stream(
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
            gate: local
                .is_some_and(|c| c.route == Route::Messages)
                .then(FrameGate::default),
            inner_ended: false,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_ids_are_distinct() {
        let (a, b) = (request_id(), request_id());
        assert_ne!(a, b);
        assert_eq!(a.len(), 33);
        assert_eq!(a[..17], b[..17]);
    }
}
