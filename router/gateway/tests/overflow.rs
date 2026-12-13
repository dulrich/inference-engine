//! Context overflow -> prompt-too-long (the named exception to 0003): pure functions, then
//! gateway cases against a raw-socket loopback upstream that writes each scripted chunk as its
//! own TCP write (`common::upstream`).

mod common;

use common::{start, upstream, Spec, KEY};
use inference_router::local_leg::{overflow_from_body, overflow_from_error, FrameGate};
use serde_json::json;

/// The wire bytes captured from the serving llama (`nemotron-4b`, n_ctx 131072, 2026-12-12):
/// HTTP 200 + application/json for both the plain and the `stream:true` request (status as
/// served; the source pins 400, which the gateway also handles).
const CAPTURED: &str = r#"{"error":{"code":400,"message":"request (240018 tokens) exceeds the available context size (131072 tokens), try increasing it","type":"exceed_context_size_error","n_prompt_tokens":240018,"n_ctx":131072}}"#;
const PTL: &str = "prompt is too long: 240018 tokens > 131072 maximum";

fn overflow_obj(n: u64, m: u64) -> String {
    format!(
        r#"{{"error":{{"code":400,"message":"request ({n} tokens) exceeds the available context size ({m} tokens), try increasing it","type":"exceed_context_size_error","n_prompt_tokens":{n},"n_ctx":{m}}}}}"#
    )
}

#[test]
fn overflow_numbers_prefer_structure_floor_n_at_m_plus_one_and_fall_back_to_the_message() {
    let msg = |b: &str| overflow_from_body(b.as_bytes()).unwrap().message;
    assert_eq!(msg(CAPTURED), PTL);
    // llama rejects at equality: N == M is reported as M+1.
    assert_eq!(
        msg(&overflow_obj(4096, 4096)),
        "prompt is too long: 4097 tokens > 4096 maximum"
    );
    // Message-only counts (no structured fields).
    let only_text = r#"{"error":{"type":"exceed_context_size_error","message":"request (900 tokens) exceeds the available context size (800 tokens), try increasing it"}}"#;
    assert_eq!(
        msg(only_text),
        "prompt is too long: 900 tokens > 800 maximum"
    );
    // No counts at all: the prefix shape over the kept message.
    let none = r#"{"error":{"type":"exceed_context_size_error","message":"too big"}}"#;
    assert_eq!(msg(none), "prompt is too long: too big");
    // Matching is by type, never by message text.
    let lookalike = r#"{"error":{"type":"invalid_request_error","message":"exceeds the available context size (8 tokens)"}}"#;
    assert!(overflow_from_body(lookalike.as_bytes()).is_none());
    assert!(overflow_from_error(&json!({"message": "x"})).is_none());
}

#[test]
fn frame_gate_rewrites_only_the_overflow_frame_across_any_split() {
    let frame = format!(
        "event: error\ndata: {}\n\n",
        r#"{"code":400,"message":"m","type":"exceed_context_size_error","n_prompt_tokens":10,"n_ctx":10}"#
    );
    let stream = format!("event: ping\ndata: {{}}\n\n{frame}");
    let want = format!(
        "event: ping\ndata: {{}}\n\nevent: error\ndata: {}\n\n",
        ptl_body("prompt is too long: 11 tokens > 10 maximum")
    );
    for cut in 1..stream.len() {
        let mut g = FrameGate::default();
        let (a, _) = g.feed(&stream.as_bytes()[..cut]);
        let (b, found) = g.feed(&stream.as_bytes()[cut..]);
        assert_eq!(
            String::from_utf8([a, b].concat()).unwrap(),
            want,
            "cut {cut}"
        );
        assert!(found.is_some(), "cut {cut}");
    }
    // A non-overflow error frame and a half frame at the end pass through untouched.
    let other = "event: error\ndata: {\"type\":\"api_error\"}\n\nevent: error\nda";
    let mut g = FrameGate::default();
    let (a, found) = g.feed(other.as_bytes());
    assert!(found.is_none());
    assert_eq!([a, g.flush()].concat(), other.as_bytes());
}

/// A gateway with one local-leg provider (`claude-local/qwen`) and one hosted anthropic-kind
/// provider (`side/m`) on the same upstream, telemetry into `tel`. Returns the gateway URL.
async fn gateway(up: std::net::SocketAddr, tel: &std::path::Path) -> String {
    let base = format!("http://{up}");
    let config = json!({"host": "127.0.0.1", "port": 0, "providers": [
        {"name": "claude-local", "type": "openai_chat_completions", "localLeg": "native-messages",
         "apikey": "k", "baseurl": format!("{base}/v1")},
        {"name": "side", "type": "anthropic", "apikey": "k", "baseurl": format!("{base}/a")}]});
    let cat = json!({"schema": "model-catalog-v1", "providers": {
        "claude-local": {"models": [{"id": "qwen"}]}, "side": {"models": [{"id": "m"}]}}});
    let spec = Spec::new(config, cat.to_string())
        .env("ROUTER_TELEMETRY_ENABLED", "true")
        .env("ROUTER_TELEMETRY_DIR", tel.to_str().unwrap());
    start(spec).await.url
}

async fn post(gw: &str, model: &str, stream: bool) -> (u16, String, String) {
    let r = reqwest::Client::new()
        .post(format!("{gw}/v1/messages"))
        .header("x-gateway-key", KEY)
        .body(
            json!({"model": model, "stream": stream, "max_tokens": 8, "messages": []}).to_string(),
        )
        .send()
        .await
        .unwrap();
    let ct = r
        .headers()
        .get("content-type")
        .map(|v| v.to_str().unwrap().to_string())
        .unwrap_or_default();
    (r.status().as_u16(), ct, r.text().await.unwrap())
}

fn ptl_body(msg: &str) -> String {
    json!({"type": "error", "error": {"type": "invalid_request_error", "message": msg}}).to_string()
}

/// The telemetry rows written so far, joined, once they contain `awaited` (polled every 25 ms,
/// panicking after 8 s).
async fn rows(dir: &std::path::Path, awaited: &str) -> String {
    let t0 = std::time::Instant::now();
    loop {
        let mut out = String::new();
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            out.push_str(&std::fs::read_to_string(e.path()).unwrap_or_default());
        }
        if out.contains(awaited) {
            return out;
        }
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(8),
            "timed out awaiting a telemetry row containing {awaited:?}; rows so far: {out}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn local_overflow_as_json_body_becomes_prompt_too_long_and_the_row_keeps_the_original() {
    // As captured (HTTP 200 + JSON), as the source pins it (400), and for stream:true (the same
    // JSON body, not SSE): all three answer 400 prompt-too-long.
    for (status, stream) in [(200, false), (400, false), (200, true)] {
        let tel = common::tmpdir("tel");
        let gw = gateway(
            upstream(status, "application/json", vec![CAPTURED.into()]).await,
            &tel,
        )
        .await;
        let (s, ct, body) = post(&gw, "claude-local/qwen", stream).await;
        assert_eq!(
            (s, body.as_str()),
            (400, ptl_body(PTL).as_str()),
            "{status} {stream}"
        );
        assert!(ct.starts_with("application/json"), "{ct}");
        let rows = rows(&tel, "exceeds the available context size (131072 tokens)").await;
        assert!(
            rows.contains("exceeds the available context size (131072 tokens)"),
            "{rows}"
        );
    }
}

#[tokio::test]
async fn local_overflow_in_an_sse_frame_split_across_two_writes_is_one_terminal_error() {
    let frame = br#"event: error
data: {"code":400,"message":"m","type":"exceed_context_size_error","n_prompt_tokens":131072,"n_ctx":131072}

"#;
    let (a, b) = frame.split_at(60);
    let start_frame = b"event: message_start\ndata: {\"type\":\"message_start\"}\n\n".to_vec();
    let tel = common::tmpdir("tel");
    let up = upstream(
        200,
        "text/event-stream",
        vec![start_frame.clone(), a.to_vec(), b.to_vec()],
    )
    .await;
    let gw = gateway(up, &tel).await;
    let (s, _, body) = post(&gw, "claude-local/qwen", true).await;
    let want = format!(
        "{}event: error\ndata: {}\n\n",
        String::from_utf8(start_frame).unwrap(),
        ptl_body("prompt is too long: 131073 tokens > 131072 maximum")
    );
    assert_eq!((s, body.as_str()), (200, want.as_str()));
    assert_eq!(body.matches("event: error").count(), 1);
}

#[tokio::test]
async fn local_non_overflow_errors_and_streams_relay_verbatim() {
    let other = r#"{"error":{"code":400,"message":"nope","type":"invalid_request_error"}}"#;
    let tel = common::tmpdir("tel");
    let gw = gateway(
        upstream(400, "application/json", vec![other.into()]).await,
        &tel,
    )
    .await;
    assert_eq!(post(&gw, "claude-local/qwen", false).await.2, other);
    let sse = "event: error\ndata: {\"type\":\"api_error\"}\n\n";
    let gw = gateway(
        upstream(200, "text/event-stream", vec![sse.into()]).await,
        &tel,
    )
    .await;
    assert_eq!(post(&gw, "claude-local/qwen", true).await.2, sse);
}

#[tokio::test]
async fn hosted_leg_with_an_overflow_like_body_stays_verbatim() {
    let tel = common::tmpdir("tel");
    for status in [400, 200] {
        let gw = gateway(
            upstream(status, "application/json", vec![CAPTURED.into()]).await,
            &tel,
        )
        .await;
        let (s, _, body) = post(&gw, "side/m", false).await;
        assert_eq!((s, body.as_str()), (status, CAPTURED));
    }
}
