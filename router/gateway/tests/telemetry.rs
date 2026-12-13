//! 0006-parity tests for the telemetry sink (src/telemetry/). Temp dirs only.

use inference_router::relay::Route;
use inference_router::telemetry::sink::{self, iso8601, utc_day, Clock};
use inference_router::telemetry::{
    read_session_id, read_subagent_witness, JsonlTelemetry, Outcome, OutcomeKind, RequestStart,
    RequestTelemetry, Resolution, Sink, SinkOptions, Telemetry,
};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const BEARER: &str = "sk-ant-oat01-TESTBEARER-DO-NOT-LOG";
const GATEWAY_KEY: &str = "GATEWAYKEY-TESTVALUE-DO-NOT-LOG";
const MESSAGE_TEXT: &str = "the capital of assyria is a secret prompt string";
const SYSTEM_TEXT: &str = "You are Claude Code. cc_is_subagent=true; billing line";
const SESSION_ID: &str = "7f3c1e88-9d21-4a6b-bb0f-2c5d9e410000";

struct TempDir(PathBuf);
impl TempDir {
    fn new() -> TempDir {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "router-telemetry-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn opts(dir: &Path, max_bytes: u64, keep_files: usize) -> SinkOptions {
    SinkOptions {
        dir: dir.to_path_buf(),
        max_bytes,
        keep_files,
    }
}

fn files(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    v.sort();
    v
}

fn raw(dir: &Path) -> String {
    files(dir)
        .iter()
        .map(|n| std::fs::read_to_string(dir.join(n)).unwrap())
        .collect()
}

fn lines(dir: &Path) -> Vec<Value> {
    raw(dir)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn body() -> Value {
    json!({
        "model": "claude-local/qwen36-a3b",
        "stream": true,
        "metadata": {"user_id": format!("user_abc123hash_account_11112222-3333-4444-5555-666677778888_session_{SESSION_ID}")},
        "system": [{"type": "text", "text": SYSTEM_TEXT}],
        "messages": [{"role": "user", "content": [{"type": "text", "text": MESSAGE_TEXT}]}]
    })
}

fn start(t: &JsonlTelemetry, b: &Value, streaming: bool) -> Box<dyn RequestTelemetry> {
    t.request_start(&RequestStart {
        request_id: "req-telemetry-1",
        route: Route::Messages,
        requested_model: b.get("model").and_then(Value::as_str),
        body: Some(b),
        streaming,
        started_at: Instant::now(),
        started_wall: SystemTime::now(),
        catalog_revision: "rev0",
    })
}

fn resolve(r: &mut dyn RequestTelemetry, attempt: usize) {
    r.resolved(&Resolution {
        provider_name: "claude-local",
        provider_kind: "openai",
        model: "qwen36-a3b",
        upstream_url: "http://inference-engine-llama:4806/v1/messages",
        attempt,
    });
}

fn outcome(kind: OutcomeKind, status: u16, error: Option<(&str, &str)>) -> Outcome {
    Outcome {
        kind,
        status,
        error: error.map(|(s, m)| (s.to_string(), m.to_string())),
        elapsed: Duration::from_millis(1234),
        upstream_headers_after: Some(Duration::from_millis(10)),
    }
}

fn setup() -> (TempDir, Arc<Sink>, JsonlTelemetry) {
    let d = TempDir::new();
    let s = Sink::new(opts(&d.0, 1 << 20, 14), sink::system_clock());
    let t = JsonlTelemetry::new(s.clone());
    (d, s, t)
}

const ANTHROPIC_SSE: [&str; 4] = [
    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-sonnet-4-6\",\"usage\":{\"input_tokens\":32,\"cache_read_input_tokens\":189434}}}\n\n",
    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"hmm\"}}\n\n",
    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n",
    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1865}}\n\n",
];

#[tokio::test]
async fn terminal_record_carries_the_pinned_fields() {
    let (d, s, t) = setup();
    let mut r = start(&t, &body(), true);
    resolve(r.as_mut(), 0);
    r.upstream_chunk(
        b"data: {\"model\":\"qwen36-a3b\",\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
    );
    r.upstream_chunk(b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":17,\"completion_tokens\":40,\"prompt_tokens_details\":{\"cached_tokens\":13}},\"timings\":{\"prompt_n\":17}}\n\ndata: [DONE]\n\n");
    r.finalize(&outcome(OutcomeKind::Completed, 200, None));
    s.flush();
    let l = lines(&d.0);
    assert_eq!(l.len(), 1);
    let rec = &l[0];
    let expect = json!({
        "kind": "request", "reqId": "req-telemetry-1", "route": "/v1/messages", "method": "POST",
        "sourceAdapterKey": "anthropic_messages", "leg": "claude-local", "providerType": "openai",
        "upstreamUrl": "http://inference-engine-llama:4806/v1/messages", "sessionId": SESSION_ID,
        "isSubagent": true, "modelRequested": "claude-local/qwen36-a3b", "modelResolved": "qwen36-a3b",
        "stream": true, "status": 200, "attemptSequence": 1, "stopReason": "stop", "error": null,
        "upstreamTimings": null, "wallMs": 1234, "responseTokens": 1, "reasoningTokens": 0,
        "usage": {"input": 17, "output": 40, "cacheRead": 13, "cacheWrite": null}
    });
    for (k, v) in expect.as_object().unwrap() {
        assert_eq!(&rec[k], v, "field {k}");
    }
    assert!(rec["ttftMs"].is_u64() && rec["upstreamFirstByteMs"].is_u64());
    assert!(rec["ts"].as_str().unwrap().ends_with('Z'));
    assert_eq!(
        rec.as_object().unwrap().len(),
        26,
        "0006 has 25 keys + catalogRevision"
    );
    assert_eq!(rec["catalogRevision"], "rev0");
}

#[tokio::test]
async fn never_writes_bearer_gateway_key_system_or_message_content() {
    let (d, s, t) = setup();
    let mut r = start(&t, &body(), true);
    resolve(r.as_mut(), 0);
    r.upstream_chunk(
        format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"{MESSAGE_TEXT}\"}}}}]}}\n\n")
            .as_bytes(),
    );
    r.finalize(&outcome(OutcomeKind::Completed, 200, None));
    s.flush();
    let text = raw(&d.0);
    assert!(!text.is_empty());
    for bad in [
        BEARER,
        GATEWAY_KEY,
        "Bearer ",
        MESSAGE_TEXT,
        SYSTEM_TEXT,
        "authorization",
        "x-gateway-key",
        "x-api-key",
        "user_abc123hash_account_",
    ] {
        assert!(!text.contains(bad), "leaked {bad}");
    }
    assert!(text.contains(SESSION_ID));
}

#[tokio::test]
async fn records_the_failing_stage() {
    let (d, s, t) = setup();
    let r = start(&t, &body(), false);
    r.finalize(&outcome(
        OutcomeKind::Refused,
        400,
        Some(("model_resolution", "Model is not allowed for provider.")),
    ));
    s.flush();
    let rec = &lines(&d.0)[0];
    assert_eq!(rec["status"], 400);
    assert_eq!(rec["leg"], Value::Null);
    assert_eq!(
        rec["error"],
        json!({"stage": "model_resolution", "message": "Model is not allowed for provider."})
    );
}

#[tokio::test]
async fn finalize_once_on_upstream_error_and_fallthrough_counts_attempts() {
    let (d, s, t) = setup();
    let mut r = start(&t, &body(), false);
    resolve(r.as_mut(), 0);
    resolve(r.as_mut(), 1);
    r.upstream_chunk(br#"{"type":"error","error":{"type":"overloaded_error","message":"x"}}"#);
    r.finalize(&outcome(
        OutcomeKind::UpstreamError,
        529,
        Some(("upstream_status", "529")),
    ));
    s.flush();
    let l = lines(&d.0);
    assert_eq!(l.len(), 1);
    assert_eq!(l[0]["attemptSequence"], 2);
    assert_eq!(l[0]["status"], 529);
}

#[tokio::test]
async fn client_disconnect_writes_one_499_record_and_stops_progress() {
    let (d, s, t) = setup();
    let r = start(&t, &body(), true);
    r.finalize(&outcome(OutcomeKind::ClientDisconnect, 499, None));
    tokio::time::sleep(Duration::from_millis(1300)).await;
    s.flush();
    let l = lines(&d.0);
    assert_eq!(l.len(), 1, "{l:?}");
    assert_eq!(l[0]["kind"], "request");
    assert_eq!(l[0]["status"], 499);
}

#[tokio::test(start_paused = true)]
async fn progress_cadence_from_request_start_and_terminal_last() {
    let (d, s, t) = setup();
    let mut r = start(&t, &body(), true);
    resolve(r.as_mut(), 0);
    // No upstream bytes yet: the cadence still runs (prefill).
    tokio::time::sleep(Duration::from_millis(3500)).await;
    r.upstream_chunk(b"data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\n");
    tokio::time::sleep(Duration::from_millis(1000)).await;
    r.finalize(&outcome(OutcomeKind::Completed, 200, None));
    tokio::time::sleep(Duration::from_millis(5000)).await;
    s.flush();
    let l = lines(&d.0);
    let progress: Vec<&Value> = l.iter().filter(|x| x["kind"] == "progress").collect();
    assert_eq!(progress.len(), 4, "{l:?}");
    assert_eq!(l.last().unwrap()["kind"], "request");
    assert_eq!(l.iter().filter(|x| x["kind"] == "request").count(), 1);
    assert_eq!(progress[0]["phase"], "prefill");
    assert_eq!(progress[0]["sessionId"], SESSION_ID);
    assert_eq!(progress[0]["leg"], "claude-local");
    assert_eq!(progress[0]["responseTokens"], 0);
    assert_eq!(progress[0]["elapsedMs"], 1000);
    assert_eq!(progress[3]["phase"], "decode");
    assert_eq!(progress[3]["responseTokens"], 1);
    assert_eq!(progress[3]["elapsedMs"], 4000);
}

#[tokio::test(start_paused = true)]
async fn non_streaming_requests_emit_no_progress() {
    let (d, s, t) = setup();
    let r = start(&t, &body(), false);
    tokio::time::sleep(Duration::from_millis(3500)).await;
    r.finalize(&outcome(OutcomeKind::Completed, 200, None));
    s.flush();
    assert_eq!(lines(&d.0).len(), 1);
}

#[tokio::test]
async fn usage_from_anthropic_sse_split_across_chunks() {
    let (d, s, t) = setup();
    let mut r = start(&t, &body(), true);
    resolve(r.as_mut(), 0);
    let all = ANTHROPIC_SSE.concat();
    // Byte-split mid-line, including inside a multi-event chunk.
    for piece in all.as_bytes().chunks(37) {
        r.upstream_chunk(piece);
    }
    r.finalize(&outcome(OutcomeKind::Completed, 200, None));
    s.flush();
    let rec = &lines(&d.0)[0];
    assert_eq!(rec["modelResolved"], "claude-sonnet-4-6");
    assert_eq!(rec["stopReason"], "end_turn");
    assert_eq!(rec["responseTokens"], 1);
    assert_eq!(rec["reasoningTokens"], 1);
    assert_eq!(
        rec["usage"],
        json!({"input": 32, "output": 1865, "cacheRead": 189434, "cacheWrite": null})
    );
    assert!(rec["ttftMs"].is_u64());
}

#[tokio::test]
async fn usage_from_buffered_anthropic_json() {
    let (d, s, t) = setup();
    let mut r = start(&t, &body(), false);
    resolve(r.as_mut(), 0);
    let b = br#"{"id":"msg_1","type":"message","model":"claude-opus-4-6","content":[{"type":"text","text":"secret answer"}],"stop_reason":"max_tokens","usage":{"input_tokens":5,"output_tokens":7,"cache_creation_input_tokens":3}}"#;
    r.upstream_chunk(&b[..20]);
    r.upstream_chunk(&b[20..]);
    r.finalize(&outcome(OutcomeKind::Completed, 200, None));
    s.flush();
    let rec = &lines(&d.0)[0];
    assert_eq!(rec["modelResolved"], "claude-opus-4-6");
    assert_eq!(rec["stopReason"], "max_tokens");
    assert_eq!(rec["ttftMs"], Value::Null);
    assert_eq!(
        rec["usage"],
        json!({"input": 5, "output": 7, "cacheRead": null, "cacheWrite": 3})
    );
    assert!(!raw(&d.0).contains("secret answer"));
}

#[tokio::test]
async fn usage_from_buffered_openai_json() {
    let (d, s, t) = setup();
    let mut r = start(&t, &body(), false);
    r.upstream_chunk(br#"{"model":"gpt-x","choices":[{"message":{"content":"hi"},"finish_reason":"length"}],"usage":{"prompt_tokens":9,"completion_tokens":2}}"#);
    r.finalize(&outcome(OutcomeKind::Completed, 200, None));
    s.flush();
    let rec = &lines(&d.0)[0];
    assert_eq!(rec["modelResolved"], "gpt-x");
    assert_eq!(rec["stopReason"], "length");
    assert_eq!(rec["usage"]["input"], 9.0);
    assert_eq!(rec["usage"]["output"], 2.0);
}

#[test]
fn rotates_by_size_and_keeps_at_most_keep_files() {
    let d = TempDir::new();
    let s = Sink::new(opts(&d.0, 1024, 2), sink::system_clock());
    for i in 0..40 {
        s.write(
            &json!({"kind": "request", "reqId": format!("req-{i}"), "filler": "x".repeat(200)}),
        );
        s.flush();
    }
    let f = files(&d.0);
    assert_eq!(f.len(), 2, "{f:?}");
    for n in &f {
        assert!(n.starts_with("router-") && n.ends_with(".jsonl"));
        assert!(std::fs::metadata(d.0.join(n)).unwrap().len() <= 1024 + 256);
    }
    let l = lines(&d.0);
    assert!(l.last().unwrap()["reqId"] == "req-39");
}

#[test]
fn retention_orders_by_numeric_index() {
    let d = TempDir::new();
    let s = Sink::new(opts(&d.0, 1024, 3), sink::system_clock());
    for i in 0..60 {
        s.write(&json!({"reqId": format!("req-{i}"), "filler": "x".repeat(300)}));
        s.flush();
    }
    let day = utc_day(SystemTime::now());
    let mut idx: Vec<u64> = files(&d.0)
        .iter()
        .map(|n| {
            n.strip_prefix(&format!("router-{day}."))
                .unwrap()
                .strip_suffix(".jsonl")
                .unwrap()
                .parse()
                .unwrap()
        })
        .collect();
    idx.sort();
    assert_eq!(idx.len(), 3);
    assert!(idx[0] >= 10, "kept newest indices, got {idx:?}");
    assert_eq!(idx[2] - idx[0], 2);
}

#[test]
fn rotates_on_utc_day_change() {
    let d = TempDir::new();
    let now = Arc::new(AtomicU64::new(1_760_313_599)); // 2025-10-12T23:59:59Z
    let n2 = now.clone();
    let clock: Clock =
        Arc::new(move || UNIX_EPOCH + Duration::from_secs(n2.load(Ordering::Relaxed)));
    let s = Sink::new(opts(&d.0, 1 << 20, 14), clock);
    s.write(&json!({"reqId": "a"}));
    s.flush();
    now.store(1_760_313_601, Ordering::Relaxed);
    s.write(&json!({"reqId": "b"}));
    s.flush();
    assert_eq!(
        files(&d.0),
        vec!["router-2025-10-12.0.jsonl", "router-2025-10-13.0.jsonl"]
    );
}

#[test]
fn resumes_highest_index_for_the_day() {
    let d = TempDir::new();
    let day = utc_day(SystemTime::now());
    std::fs::write(d.0.join(format!("router-{day}.7.jsonl")), "{\"old\":1}\n").unwrap();
    let s = Sink::new(opts(&d.0, 1 << 20, 14), sink::system_clock());
    s.write(&json!({"new": 1}));
    s.flush();
    assert_eq!(files(&d.0), vec![format!("router-{day}.7.jsonl")]);
    assert_eq!(lines(&d.0).len(), 2);
}

#[test]
fn flushes_whole_lines_only() {
    let d = TempDir::new();
    let s = Sink::new(opts(&d.0, 1 << 24, 14), sink::system_clock());
    for i in 0..500 {
        s.write(
            &json!({"kind": "progress", "reqId": format!("req-{i}"), "filler": "y".repeat(300)}),
        );
    }
    s.flush();
    let text = raw(&d.0);
    assert!(text.ends_with('\n'));
    assert_eq!(lines(&d.0).len(), 500);
}

#[test]
fn drops_lines_over_the_64k_cap() {
    let d = TempDir::new();
    let s = Sink::new(opts(&d.0, 1 << 24, 14), sink::system_clock());
    s.write(&json!({"big": "z".repeat(70 * 1024)}));
    s.write(&json!({"small": 1}));
    s.flush();
    assert_eq!(lines(&d.0), vec![json!({"small": 1})]);
}

/// A settable clock for retry-after tests (epoch ms, mid-day so no UTC rotation happens).
fn fake_clock() -> (Arc<AtomicU64>, Clock) {
    let ms = Arc::new(AtomicU64::new(1_800_000_000_000));
    let m = ms.clone();
    (
        ms,
        Arc::new(move || UNIX_EPOCH + Duration::from_millis(m.load(Ordering::Relaxed))),
    )
}

#[tokio::test]
async fn unwritable_dir_fails_open_then_recovers() {
    let d = TempDir::new();
    let blocker = d.0.join("not-a-directory");
    std::fs::write(&blocker, "x").unwrap();
    let logs = blocker.join("logs");
    let (now, clock) = fake_clock();
    let t0 = now.load(Ordering::Relaxed);
    let s = Sink::new(opts(&logs, 1 << 20, 2), clock);
    let t = JsonlTelemetry::new(s.clone());
    assert_eq!(t.status()["state"], "ok");

    // Fail: the real error is recorded, the batch is dropped and counted, the state flips.
    let r = start(&t, &body(), true);
    r.finalize(&outcome(OutcomeKind::Completed, 200, None));
    s.flush();
    let st = s.snapshot();
    assert!(st.retrying && s.is_retrying());
    assert_eq!(st.dropped_lines, 1);
    assert_eq!(st.retry_after_ms, Some(t0 + 1000));
    assert!(st.last_error.as_deref().is_some_and(|e| !e.is_empty()));
    assert_eq!(t.status()["state"], "retrying");
    assert_eq!(t.status()["droppedLines"], 1);
    assert_eq!(files(&d.0), vec!["not-a-directory"]);

    // Fix the directory: retry-after still in force, so the next batch is dropped unprobed.
    std::fs::remove_file(&blocker).unwrap();
    std::fs::create_dir_all(&logs).unwrap();
    s.write(&json!({"k": 1}));
    s.flush();
    assert_eq!(s.snapshot().dropped_lines, 2);
    assert!(files(&logs).is_empty());

    // Past retry-after the next batch is the probe: it succeeds, the state returns to ok.
    now.store(t0 + 1000, Ordering::Relaxed);
    s.write(&json!({"k": 2}));
    s.flush();
    let st = s.snapshot();
    assert!(!st.retrying && st.last_error.is_none() && st.retry_after_ms.is_none());
    assert_eq!(st.dropped_lines, 2, "cumulative, not reset by recovery");
    assert_eq!(lines(&logs), vec![json!({"k": 2})]);
    assert_eq!(
        t.status(),
        json!({"state": "ok", "lastError": null, "droppedLines": 2})
    );
}

#[test]
fn failed_probes_double_the_backoff_to_a_cap() {
    assert_eq!(sink::next_backoff_ms(None), 1_000);
    let mut v = vec![sink::next_backoff_ms(None)];
    for _ in 0..12 {
        v.push(sink::next_backoff_ms(v.last().copied()));
    }
    assert_eq!(&v[..4], &[1_000, 2_000, 4_000, 8_000]);
    assert_eq!(v[8], 256_000);
    assert!(v[9..].iter().all(|&x| x == 300_000), "{v:?}");
    assert_eq!(sink::next_backoff_ms(Some(u64::MAX)), 300_000);

    // The writer applies it: each failed probe at the retry time doubles the delay.
    let d = TempDir::new();
    let blocker = d.0.join("not-a-directory");
    std::fs::write(&blocker, "x").unwrap();
    let (now, clock) = fake_clock();
    let s = Sink::new(opts(&blocker.join("logs"), 1 << 20, 2), clock);
    let mut t = now.load(Ordering::Relaxed);
    for expect in [1_000, 2_000, 4_000] {
        s.write(&json!({"k": 1}));
        s.flush();
        assert_eq!(s.snapshot().retry_after_ms, Some(t + expect));
        t += expect;
        now.store(t, Ordering::Relaxed);
    }
    assert_eq!(s.snapshot().dropped_lines, 3);
}

#[test]
fn full_queue_drops_and_counts() {
    let d = TempDir::new();
    // The clock blocks the writer thread inside its first batch, so the queue state is exact.
    let block = Arc::new(AtomicBool::new(true));
    let entered = Arc::new(AtomicBool::new(false));
    let (b, e) = (block.clone(), entered.clone());
    let clock: Clock = Arc::new(move || {
        e.store(true, Ordering::SeqCst);
        while b.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        SystemTime::now()
    });
    let s = Sink::with_capacity(opts(&d.0, 1 << 20, 14), clock, 2);
    s.write(&json!({"n": 1}));
    let t = Instant::now();
    while !entered.load(Ordering::SeqCst) {
        assert!(t.elapsed() < Duration::from_secs(5), "writer never started");
        std::thread::sleep(Duration::from_millis(1));
    }
    for n in 2..=6 {
        s.write(&json!({"n": n}));
    }
    assert_eq!(
        s.snapshot().dropped_lines,
        3,
        "lines 4, 5, 6 found the queue full"
    );
    assert!(!s.snapshot().retrying);
    block.store(false, Ordering::SeqCst);
    s.flush();
    let got: Vec<i64> = lines(&d.0)
        .iter()
        .map(|l| l["n"].as_i64().unwrap())
        .collect();
    assert_eq!(got, vec![1, 2, 3]);
    assert_eq!(s.snapshot().dropped_lines, 3);
}

#[test]
fn env_knobs_and_defaults() {
    let none = |_: &str| None;
    let (en, o) = sink::options_from_env(&none);
    assert!(en);
    assert_eq!(
        o,
        opts(Path::new("/var/log/inference-router"), 16 * 1024 * 1024, 14)
    );
    let set = |k: &str| {
        match k {
            "ROUTER_TELEMETRY_ENABLED" => Some("false"),
            "ROUTER_TELEMETRY_DIR" => Some("/tmp/sink"),
            "ROUTER_TELEMETRY_MAX_BYTES" => Some("2048"),
            "ROUTER_TELEMETRY_KEEP_FILES" => Some("3"),
            _ => None,
        }
        .map(str::to_string)
    };
    let (en, o) = sink::options_from_env(&set);
    assert!(!en);
    assert_eq!(o, opts(Path::new("/tmp/sink"), 2048, 3));
    let bad = |k: &str| (k == "ROUTER_TELEMETRY_MAX_BYTES").then(|| "-5".to_string());
    assert_eq!(sink::options_from_env(&bad).1.max_bytes, 16 * 1024 * 1024);
}

#[test]
fn session_id_and_subagent_witness() {
    assert_eq!(read_session_id(&body()).as_deref(), Some(SESSION_ID));
    assert_eq!(read_session_id(&json!({})), None);
    assert_eq!(
        read_session_id(&json!({"metadata": {"user_id": "user_nosession"}})),
        None
    );
    assert_eq!(
        read_session_id(&json!({"metadata": {"user_id": "u_session_short"}})),
        None
    );
    assert!(read_subagent_witness(&body()));
    assert!(read_subagent_witness(
        &json!({"system": "x cc_is_subagent=true"})
    ));
    assert!(!read_subagent_witness(
        &json!({"system": [{"type": "text", "text": "no witness"}]})
    ));
    assert!(!read_subagent_witness(&json!({})));
}

#[test]
fn systemone_body_is_never_read() {
    let d = TempDir::new();
    let s = Sink::new(opts(&d.0, 1 << 20, 14), sink::system_clock());
    let t = JsonlTelemetry::new(s.clone());
    let r = t.request_start(&RequestStart {
        request_id: "r1",
        route: Route::Systemone,
        requested_model: None,
        body: None,
        streaming: false,
        started_at: Instant::now(),
        started_wall: SystemTime::now(),
        catalog_revision: "rev0",
    });
    r.finalize(&outcome(OutcomeKind::Completed, 200, None));
    s.flush();
    let rec = &lines(&d.0)[0];
    assert_eq!(rec["route"], "/v1/systemone");
    assert_eq!(rec["sourceAdapterKey"], "systemone");
    assert_eq!(rec["sessionId"], Value::Null);
}

#[test]
fn utc_formatting() {
    let t = UNIX_EPOCH + Duration::from_millis(951_782_400_123); // 2000-02-29
    assert_eq!(utc_day(t), "2000-02-29");
    assert_eq!(iso8601(t), "2000-02-29T00:00:00.123Z");
    let t = UNIX_EPOCH + Duration::from_secs(1_760_313_599);
    assert_eq!(iso8601(t), "2025-10-12T23:59:59.000Z");
}

/// Two generations write one directory during a retire: rotation and pruning stay coherent
/// (one shared index sequence, no file far past the size cap, no torn or lost line among the
/// kept files) while both sinks append in turn.
#[test]
fn two_writers_share_rotation_and_retention() {
    let d = TempDir::new();
    let a = Sink::new(opts(&d.0, 2048, 100), sink::system_clock());
    let b = Sink::new(opts(&d.0, 2048, 100), sink::system_clock());
    for i in 0..60 {
        let (s, who) = if i % 2 == 0 { (&a, "a") } else { (&b, "b") };
        s.write(
            &json!({"kind": "request", "reqId": format!("{who}-{i}"), "filler": "x".repeat(200)}),
        );
        s.flush();
    }
    let f = files(&d.0);
    assert!(f.len() >= 5, "rotated by size across both writers: {f:?}");
    let idx: Vec<u64> = f
        .iter()
        .map(|n| n.rsplit('.').nth(1).unwrap().parse().unwrap())
        .collect();
    let mut sorted = idx.clone();
    sorted.sort();
    assert_eq!(
        sorted,
        (0..f.len() as u64).collect::<Vec<_>>(),
        "one index sequence: {f:?}"
    );
    for n in &f {
        assert!(
            std::fs::metadata(d.0.join(n)).unwrap().len() <= 2048 + 300,
            "{n} over the cap"
        );
    }
    let l = lines(&d.0);
    assert_eq!(l.len(), 60, "every line from both writers, none torn");
    // Retention with two writers: both prune, neither deletes the file the other appends to.
    let d2 = TempDir::new();
    let a = Sink::new(opts(&d2.0, 1024, 2), sink::system_clock());
    let b = Sink::new(opts(&d2.0, 1024, 2), sink::system_clock());
    for i in 0..40 {
        let s = if i % 2 == 0 { &a } else { &b };
        s.write(
            &json!({"kind": "request", "reqId": format!("req-{i}"), "filler": "x".repeat(200)}),
        );
        s.flush();
    }
    assert_eq!(files(&d2.0).len(), 2, "{:?}", files(&d2.0));
    assert!(!a.is_retrying() && !b.is_retrying());
    assert_eq!(lines(&d2.0).last().unwrap()["reqId"], "req-39");
}

#[tokio::test]
async fn label_and_policy_fields_are_additive() {
    let (d, s, t) = setup();
    // A raw-id request with no policy: none of the four fields.
    let mut r = start(&t, &body(), false);
    resolve(r.as_mut(), 0);
    r.finalize(&outcome(OutcomeKind::Completed, 200, None));
    // A label request under a policy: label, requested effort, delivered translation, revision.
    let mut r = start(&t, &body(), false);
    r.policy_revision("polrev1");
    r.label("qwen-xhigh", Some("xhigh"));
    resolve(r.as_mut(), 0);
    r.effort_delivered(Some("high"));
    r.finalize(&outcome(OutcomeKind::Completed, 200, None));
    // A null-effort label on a leg that cannot report its translation.
    let mut r = start(&t, &body(), false);
    r.label("bge", None);
    r.effort_delivered(None);
    r.finalize(&outcome(OutcomeKind::Completed, 200, None));
    s.flush();
    let recs: Vec<Value> = lines(&d.0)
        .into_iter()
        .filter(|v| v["kind"] == "request")
        .collect();
    assert_eq!(recs.len(), 3);
    for k in ["label", "effort", "effortDelivered", "policyRevision"] {
        assert!(recs[0].get(k).is_none(), "{k} on a raw-id record");
    }
    assert_eq!(recs[1]["label"], "qwen-xhigh");
    assert_eq!(recs[1]["effort"], "xhigh");
    assert_eq!(recs[1]["effortDelivered"], "high");
    assert_eq!(recs[1]["policyRevision"], "polrev1");
    assert_eq!(recs[2]["label"], "bge");
    assert_eq!(recs[2]["effort"], Value::Null);
    assert_eq!(recs[2]["effortDelivered"], Value::Null);
}
