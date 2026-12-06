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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

pub const KEY: &str = "utility-test-key";

#[derive(Clone, Debug)]
pub struct Seen {
    pub method: String,
    pub path: String,
    pub headers: HeaderMap,
    pub raw: Bytes,
}

/// A recording stub. POSTs answer by path (`/rerank`, `/embeddings`) or body (`"hold"`: one
/// SSE event then silence; `"stream": true`: a complete SSE turn), else a JSON body naming
/// the path and model. `GET /v1/models` answers `models` (the discovery view a peer router
/// would give), or never when `silent` is set; `cap` makes every POST the peer-cap refusal.
#[derive(Clone)]
pub struct Stub {
    pub seen: Arc<Mutex<Vec<Seen>>>,
    pub addr: SocketAddr,
    pub models: Arc<Mutex<Value>>,
    pub silent: Arc<AtomicBool>,
    pub cap: Arc<AtomicBool>,
}

pub const SSE_TURN: &str = "event: message_start\ndata: {\"type\":\"message_start\"}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

pub async fn stub() -> Stub {
    let s = Stub {
        seen: Arc::default(),
        addr: "0.0.0.0:0".parse().unwrap(),
        models: Arc::new(Mutex::new(json!({"object": "list", "data": []}))),
        silent: Arc::default(),
        cap: Arc::default(),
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
            });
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
            if s.cap.load(Ordering::SeqCst) {
                return json_resp(
                    503,
                    json!({"error": {"message": "cap", "type": "overloaded_error", "code": "peer_cap"}}),
                );
            }
            let body: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
            if body.get("hold").is_some() {
                let st = futures_util::stream::once(async {
                    Ok::<_, std::io::Error>(Bytes::from("event: ping\ndata: {}\n\n"))
                })
                .chain(futures_util::stream::pending());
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
    let p = std::env::temp_dir().join(format!(
        "ir-test-{tag}-{}-{:?}",
        std::process::id(),
        std::time::SystemTime::now()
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
/// production way (`Holder::load_with_utility`).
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
    let holder = Arc::new(
        catalog::Holder::load_with_utility(
            settings.providers.clone(),
            dir.join("catalog.json"),
            upath,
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
