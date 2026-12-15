//! Shared in-process harness: a recording stub upstream (which can also play a peer router's
//! discovery endpoint) and `start`, which stands up one gateway from its own temp dir on either
//! serving path (`app::serve_until` or `app::serve_generation` over an inherited listener).
//! Every fixture is built by the test (root gate 6).
#![allow(dead_code)]

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, Uri};
use axum::response::Response;
use inference_router::{app, catalog, config, peers, telemetry};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub const KEY: &str = "utility-test-key";

#[derive(Clone, Debug)]
pub struct Seen {
    pub method: String,
    pub path: String,
    pub headers: HeaderMap,
    pub raw: Bytes,
    /// `raw` parsed as JSON (`null` when it is not).
    pub body: Value,
}

impl Seen {
    /// One recorded request header as text.
    pub fn header(&self, k: &str) -> Option<&str> {
        self.headers.get(k).map(|v| v.to_str().unwrap())
    }
}

/// Per-path scripted replies `(status, content-type, body)`; the body `SLOW` stalls 10 s.
pub type Script = HashMap<&'static str, (u16, &'static str, &'static str)>;

/// SSE events a `{"slow": ms}` request streams, `ms` apart.
pub const SLOW_CHUNKS: usize = 10;

/// A recording stub. POSTs answer by path (`/rerank`, `/embeddings`) or body (`"hold"`: one
/// SSE event then silence; `"stream": true`: a complete SSE turn), else a JSON body naming
/// the path and model. `GET /v1/models` answers `models` (the discovery view a peer router
/// would give), or never when `silent` is set; `cap` makes every POST the peer-cap refusal;
/// `{"slow": ms}` streams `SLOW_CHUNKS` SSE events `ms` apart; `delay` (ms) stalls every POST
/// before it answers. A `scripted` stub answers only from its `Script` (default `{"ok":true}`).
#[derive(Clone)]
pub struct Stub {
    pub seen: Arc<Mutex<Vec<Seen>>>,
    pub addr: SocketAddr,
    pub models: Arc<Mutex<Value>>,
    pub silent: Arc<AtomicBool>,
    pub cap: Arc<AtomicBool>,
    pub delay: Arc<AtomicU64>,
    script: Option<Arc<Script>>,
}

pub const SSE_TURN: &str = "event: message_start\ndata: {\"type\":\"message_start\"}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

pub async fn stub() -> Stub {
    build(None).await
}

/// A stub that answers from `script` by path, recording every request.
pub async fn scripted(script: Script) -> Stub {
    build(Some(Arc::new(script))).await
}

async fn build(script: Option<Arc<Script>>) -> Stub {
    let s = Stub {
        seen: Arc::default(),
        addr: "0.0.0.0:0".parse().unwrap(),
        models: Arc::new(Mutex::new(json!({"object": "list", "data": []}))),
        silent: Arc::default(),
        cap: Arc::default(),
        delay: Arc::default(),
        script,
    };
    let s2 = s.clone();
    let handler = move |method: Method, uri: Uri, headers: HeaderMap, raw: Bytes| {
        let s = s2.clone();
        async move {
            let path = uri.path().to_string();
            s.seen.lock().unwrap().push(Seen {
                method: method.to_string(),
                path: path.clone(),
                headers,
                raw: raw.clone(),
                body: serde_json::from_slice(&raw).unwrap_or(Value::Null),
            });
            if let Some(script) = &s.script {
                let (status, ct, text) = script.get(path.as_str()).copied().unwrap_or((
                    200,
                    "application/json",
                    "{\"ok\":true}",
                ));
                if text == "SLOW" {
                    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                }
                return Response::builder()
                    .status(status)
                    .header("content-type", ct)
                    .body(Body::from(text))
                    .unwrap();
            }
            let json_resp = |status: u16, v: Value| {
                Response::builder()
                    .status(status)
                    .header("content-type", "application/json")
                    .body(Body::from(v.to_string()))
                    .unwrap()
            };
            if method == Method::GET && path.ends_with("/v1/models") {
                if s.silent.load(Ordering::SeqCst) {
                    std::future::pending::<()>().await;
                }
                let v = s.models.lock().unwrap().clone();
                return json_resp(200, v);
            }
            let delay = s.delay.load(Ordering::SeqCst);
            if delay > 0 && method == Method::POST {
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            }
            if s.cap.load(Ordering::SeqCst) {
                return json_resp(
                    503,
                    json!({"error": {"message": "cap", "type": "overloaded_error", "code": "peer_cap"}}),
                );
            }
            let body: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
            if body.get("hold").is_some() {
                let st = futures_util::stream::once(async {
                    Ok::<_, std::io::Error>(Bytes::from("event: ping\ndata: {\"n\":0}\n\n"))
                })
                .chain(futures_util::stream::pending());
                return Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(Body::from_stream(st))
                    .unwrap();
            }
            if let Some(ms) = body.get("slow").and_then(Value::as_u64) {
                let st = futures_util::stream::unfold(0usize, move |i| async move {
                    if i == SLOW_CHUNKS {
                        return None;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                    let ev = format!("event: ping\ndata: {{\"n\":{i}}}\n\n");
                    Some((Ok::<_, std::io::Error>(Bytes::from(ev)), i + 1))
                });
                return Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(Body::from_stream(st))
                    .unwrap();
            }
            if body.get("stream") == Some(&Value::Bool(true)) {
                return Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(Body::from(SSE_TURN))
                    .unwrap();
            }
            if path.ends_with("/rerank") {
                return json_resp(
                    200,
                    json!({"results": [{"index": 0, "relevance_score": 0.5}]}),
                );
            }
            if path.ends_with("/embeddings") {
                return json_resp(
                    200,
                    json!({"object": "list", "data": [{"embedding": [0.25, -1.0]}], "upstream_path": path}),
                );
            }
            json_resp(
                200,
                json!({"upstream_path": path, "model": body.get("model")}),
            )
        }
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, axum::Router::new().fallback(handler))
            .await
            .unwrap()
    });
    Stub { addr, ..s }
}

use futures_util::StreamExt;

impl Stub {
    pub fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
    /// Recorded POSTs (inference calls), discovery polls excluded.
    pub fn posts(&self) -> Vec<Seen> {
        self.seen()
            .into_iter()
            .filter(|s| s.method == "POST")
            .collect()
    }
    pub fn polls(&self) -> usize {
        self.seen().iter().filter(|s| s.method == "GET").count()
    }
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

pub fn tmpdir(tag: &str) -> PathBuf {
    // a per-process counter, never the clock: parallel test threads read identical
    // nanosecond timestamps and would share (and clobber) one directory
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let p = std::env::temp_dir().join(format!(
        "ir-test-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// The address the federation tests treat as "off loopback" (both ends run on one host).
pub const OFF: IpAddr = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));

/// Classification seam for two routers on one host: only `OFF` counts as off loopback.
pub fn seams() -> app::Seams {
    app::Seams {
        is_loopback: |ip| ip != OFF,
        outbound_from: Some(OFF),
        ..app::Seams::default()
    }
}

pub struct Spec {
    pub config: Value,
    pub catalog: String,
    pub utility: Option<String>,
    /// A serving policy (`serving-policy-v1`) loaded with the pair as one triple.
    pub policy: Option<String>,
    /// A codex model file (`codex-models-v1`) loaded with the catalog.
    pub codex_models: Option<String>,
    pub env: Vec<(String, String)>,
    pub seams: app::Seams,
    pub timing: Option<peers::Timing>,
    /// Pre-bound listener (its URL is known before the node starts).
    pub listener: Option<std::net::TcpListener>,
    /// Serve through `app::serve_generation` over the listener as an inherited socket.
    pub generation: bool,
}

impl Spec {
    pub fn new(config: Value, catalog: String) -> Spec {
        Spec {
            config,
            catalog,
            utility: None,
            policy: None,
            codex_models: None,
            env: vec![("AUTH_STATIC_API_KEYS".into(), KEY.into())],
            seams: app::Seams::default(),
            timing: None,
            listener: None,
            generation: false,
        }
    }
    pub fn env(mut self, k: &str, v: &str) -> Spec {
        self.env.push((k.into(), v.into()));
        self
    }
}

/// A pre-bound loopback listener and its URL.
pub fn prebind() -> (std::net::TcpListener, String) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    (l, url)
}

pub struct Node {
    pub url: String,
    pub holder: Arc<catalog::Holder>,
    pub dir: PathBuf,
    pub state: Arc<app::AppState>,
}

/// One gateway node: its files live in `dir` (catalog always, utility when given), loaded the
/// production way (`Holder::load`).
pub async fn start(mut spec: Spec) -> Node {
    let dir = tmpdir("node");
    std::fs::write(dir.join("catalog.json"), &spec.catalog).unwrap();
    let upath = spec.utility.as_ref().map(|u| {
        let p = dir.join("utility.json");
        std::fs::write(&p, u).unwrap();
        p
    });
    if let (Some(l), false) = (&spec.listener, spec.generation) {
        spec.config["port"] = json!(l.local_addr().unwrap().port());
        spec.listener = None; // released for `serve_until` to bind
    }
    let env: HashMap<String, String> = spec.env.into_iter().collect();
    let get = move |k: &str| env.get(k).cloned();
    let settings = config::from_json(&spec.config, &get).unwrap();
    if let Some(t) = spec.timing {
        spec.seams.peer_timing = t;
    }
    let ppath = spec.policy.as_ref().map(|p| {
        let path = dir.join("serving-policy.json");
        std::fs::write(&path, p).unwrap();
        path
    });
    let xpath = spec.codex_models.as_ref().map(|x| {
        let path = dir.join("codex-models.json");
        std::fs::write(&path, x).unwrap();
        path
    });
    let holder = Arc::new(
        catalog::Holder::load(
            settings.providers.clone(),
            inference_router::policy::NodeContext::from_settings(&settings),
            catalog::Sources {
                catalog: dir.join("catalog.json"),
                utility: upath,
                policy: ppath,
                codex_models: xpath,
            },
        )
        .unwrap(),
    );
    let state = app::state_with_seams(
        settings,
        holder.clone(),
        telemetry::from_env(&get),
        spec.seams,
    )
    .unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let s2 = state.clone();
    if spec.generation {
        let l = spec.listener.take().expect("generation needs a listener");
        let mut tx = Some(tx);
        tokio::spawn(app::serve_generation(
            s2,
            fleetkit::shutdown::Shutdown::without_watchdog(),
            vec![l],
            move |a| {
                if let Some(tx) = tx.take() {
                    let _ = tx.send(a);
                }
            },
        ));
    } else {
        tokio::spawn(app::serve(s2, move |a| tx.send(a).unwrap()));
    }
    Node {
        url: format!("http://{}", rx.await.unwrap()),
        holder,
        dir,
        state,
    }
}

/// A client whose connections come from `OFF` (a "remote" caller under `seams()`).
pub fn off_client() -> reqwest::Client {
    reqwest::Client::builder()
        .local_address(OFF)
        .build()
        .unwrap()
}

pub async fn post_with(
    client: &reqwest::Client,
    gw: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (u16, Value) {
    let mut req = client.post(format!("{gw}{path}")).body(body.to_string());
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let r = req.send().await.unwrap();
    let s = r.status().as_u16();
    let text = r.text().await.unwrap();
    (
        s,
        serde_json::from_str(&text).unwrap_or_else(|_| json!({"raw": text})),
    )
}

pub async fn post(gw: &str, path: &str, key: Option<&str>, body: &str) -> (u16, Value) {
    let h: Vec<(&str, &str)> = key.map(|k| ("x-gateway-key", k)).into_iter().collect();
    post_with(&reqwest::Client::new(), gw, path, &h, body).await
}

pub async fn models_with(client: &reqwest::Client, gw: &str, key: &str) -> (u16, Value) {
    let r = client
        .get(format!("{gw}/v1/models"))
        .header("x-gateway-key", key)
        .send()
        .await
        .unwrap();
    let s = r.status().as_u16();
    (s, serde_json::from_str(&r.text().await.unwrap()).unwrap())
}

pub async fn models(gw: &str) -> Value {
    models_with(&reqwest::Client::new(), gw, KEY).await.1
}

pub fn ids(v: &Value) -> Vec<String> {
    v["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_str().unwrap().to_string())
        .collect()
}

/// Serve a prepared state on an ephemeral loopback port; returns its base URL.
pub async fn serve(state: Arc<app::AppState>) -> String {
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(app::serve(state, move |a| tx.send(a).unwrap()));
    format!("http://{}", rx.await.unwrap())
}

/// GET `url` with the shared key; the body parsed as JSON.
pub async fn get_json(url: String) -> Value {
    let r = reqwest::Client::new()
        .get(url)
        .header("x-gateway-key", KEY)
        .send()
        .await
        .unwrap();
    serde_json::from_str(&r.text().await.unwrap()).unwrap()
}

/// Split a fixture written with per-provider `models` (and the claude-local
/// `effortKwargs`/`maxOutputTokens` maps) into the static config and a catalog JSON.
pub fn split_fixture(mut raw: Value) -> (Value, String) {
    let mut providers = serde_json::Map::new();
    for p in raw["providers"].as_array_mut().unwrap() {
        let p = p.as_object_mut().unwrap();
        let effort = p.remove("effortKwargs").unwrap_or(json!({}));
        let max = p.remove("maxOutputTokens").unwrap_or(json!({}));
        let models: Vec<Value> = p
            .remove("models")
            .and_then(|m| m.as_array().cloned())
            .unwrap_or_default()
            .into_iter()
            .map(|id| {
                let mut e = json!({"id": id});
                let id = id.as_str().unwrap();
                if let Some(k) = effort.get(id) {
                    e["effortKwargs"] = k.clone();
                }
                if let Some(t) = max.get(id) {
                    e["maxOutputTokens"] = t.clone();
                }
                e
            })
            .collect();
        providers.insert(
            p["name"].as_str().unwrap().into(),
            json!({"models": models}),
        );
    }
    let cat = json!({"schema": "model-catalog-v1", "providers": providers}).to_string();
    (raw, cat)
}

/// Settings plus a non-reloading catalog holder from a split fixture.
pub fn fixture(raw: Value, env: config::Env) -> (config::Settings, Arc<catalog::Holder>) {
    let (raw, cat) = split_fixture(raw);
    let settings = config::from_json(&raw, env).unwrap();
    let parsed = catalog::check(&settings.providers, cat.as_bytes()).unwrap();
    let holder = Arc::new(catalog::Holder::fixed(settings.providers.clone(), parsed));
    (settings, holder)
}

pub fn fixture_state(raw: Value, env: config::Env) -> Arc<app::AppState> {
    let (settings, holder) = fixture(raw, env);
    app::state_with(settings, holder, telemetry::from_env(env)).unwrap()
}

pub mod fed;

pub fn fast() -> peers::Timing {
    peers::Timing {
        poll_interval: std::time::Duration::from_millis(100),
        poll_deadline: std::time::Duration::from_millis(300),
        stale_after: std::time::Duration::from_millis(800),
        preconnect_budget: std::time::Duration::from_secs(9),
    }
}

pub async fn wait_for<F: std::future::Future<Output = bool>>(what: &str, mut f: impl FnMut() -> F) {
    let t0 = std::time::Instant::now();
    while !f().await {
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(8),
            "timed out: {what}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

pub fn peer(name: &str, url: &str, out_env: &str, in_env: &str) -> Value {
    json!({"name": name, "baseurl": url, "outboundKeyEnv": out_env, "inboundKeyEnv": in_env})
}

pub fn msg(model: &str) -> String {
    json!({"model": model, "max_tokens": 5, "messages": []}).to_string()
}

/// Raw loopback upstream: every request gets `status`, `content_type` and `chunks`, each chunk
/// its own TCP write, then a clean chunked end. Returns the address.
pub async fn upstream(
    status: u16,
    content_type: &'static str,
    chunks: Vec<Vec<u8>>,
) -> std::net::SocketAddr {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (mut sock, _) = l.accept().await.unwrap();
            let chunks = chunks.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let (head_end, want) = loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..p]).to_ascii_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        break (p + 4, len);
                    }
                };
                while buf.len() < head_end + want {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                let head = format!("HTTP/1.1 {status} X\r\ncontent-type: {content_type}\r\ntransfer-encoding: chunked\r\n\r\n");
                let _ = sock.write_all(head.as_bytes()).await;
                for c in chunks {
                    let _ = sock
                        .write_all(format!("{:x}\r\n", c.len()).as_bytes())
                        .await;
                    let _ = sock.write_all(&c).await;
                    let _ = sock.write_all(b"\r\n").await;
                    let _ = sock.flush().await;
                    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                }
                let _ = sock.write_all(b"0\r\n\r\n").await;
            });
        }
    });
    addr
}
