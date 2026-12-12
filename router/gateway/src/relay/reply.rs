//! Reply bodies: JSON and typed error bodies, the refusal that closes telemetry, upstream
//! failure details and the informational response tag.

use super::tap::Guard;
use crate::local_leg::Overflow;
use crate::telemetry::OutcomeKind;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{json, Value};

pub(crate) fn json_response(status: u16, body: &Value) -> Response {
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

pub(crate) fn error_body(message: &str) -> Value {
    json!({"error": {"message": message}})
}

pub(crate) fn typed_error(message: &str, kind: &str, code: Option<&str>) -> Value {
    let mut e = json!({"message": message, "type": kind});
    if let Some(code) = code {
        e["code"] = json!(code);
    }
    json!({ "error": e })
}

pub(crate) fn refuse(guard: &mut Guard, status: u16, stage: &str, body: &Value) -> Response {
    let msg = body["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    guard.finish(OutcomeKind::Refused, status, Some((stage.into(), msg)));
    json_response(status, body)
}

/// The named 0003 exception: a local-leg context overflow answered as Claude Code's
/// prompt-too-long 400. The request row's `error` keeps the original upstream text.
pub(crate) fn overflow_reply(guard: &mut Guard, o: Overflow) -> Response {
    guard.headers_after = Some(guard.started.elapsed());
    let r = json_response(400, &o.body());
    guard.finish(
        OutcomeKind::UpstreamError,
        400,
        Some(("upstream_response".into(), o.upstream)),
    );
    r
}

/// Parsed upstream failure details: JSON, else `{raw}`, empty → `{}`.
pub(crate) fn details(raw: &[u8]) -> Value {
    if raw.is_empty() {
        return json!({});
    }
    serde_json::from_slice(raw).unwrap_or_else(|_| json!({"raw": String::from_utf8_lossy(raw)}))
}

/// Gateway-set informational response header. A configured provider name that is not a valid
/// header value only omits this header; the relayed response is otherwise unaffected.
pub(crate) fn tag(r: &mut Response, name: &'static str, value: &str) {
    if let Ok(v) = HeaderValue::from_str(value) {
        r.headers_mut().insert(name, v);
    }
}
