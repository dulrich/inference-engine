//! Named client keys (plan `open-webui-to-host-c` WP-1): listener-class and source admission,
//! the credential strip, scope (403, no upstream call), the scoped `/v1/models`, telemetry by
//! name, and the config validation split. One host: the bridge node classifies its loopback
//! listener as the bridge class (`INFERENCE_ROUTER_BRIDGE_BIND_ADDRESS=127.0.0.1`, matched
//! against each connection's local address); the plain node sees the same socket as loopback.

mod common;

use common::*;
use inference_router::config;
use serde_json::{json, Value};

const OWUI: &str = "client-key-owui";
const LOOP: &str = "client-key-loop";
const OPEN: &str = "client-key-open";
const PEER_IN: &str = "peer-key-in";

fn node_config(base: &str) -> Value {
    json!({"host": "127.0.0.1", "port": 0, "nodeName": "host-c",
    "peers": [{"name": "p", "baseurl": format!("{base}/peer"), "outboundKeyEnv": "P_OUT", "inboundKeyEnv": "P_IN"}],
    "clients": [
        {"name": "owui", "keyEnv": "K_OWUI", "listeners": ["bridge"], "sources": ["127.0.0.0/8"],
         "allowProviders": ["claude-local"]},
        {"name": "loop", "keyEnv": "K_LOOP", "listeners": ["loopback"], "sources": ["203.0.113.0/24"]},
        {"name": "open", "keyEnv": "K_OPEN", "listeners": ["loopback", "wg"]}
    ],
    "providers": [
        {"name": "claude-local", "type": "openai_chat_completions", "localLeg": "native-messages",
         "apikey": "local-dummy", "baseurl": format!("{base}/local/v1")},
        {"name": "anthropic", "type": "anthropic", "credential": "caller-oauth-passthrough",
         "baseurl": format!("{base}/anthropic")},
        {"name": "codex-x", "type": "anthropic", "apikey": "cx", "baseurl": format!("{base}/codex-x")}
    ]})
}

fn catalog() -> String {
    json!({"schema": "model-catalog-v1", "providers": {
        "claude-local": {"models": [{"id": "qwen"}]},
        "anthropic": {"models": [{"id": "claude-x"}]},
        "codex-x": {"models": [{"id": "gpt-x"}]}
    }})
    .to_string()
}

async fn node(stub: &Stub, bridge: bool, tel: Option<&std::path::Path>) -> Node {
    let mut spec = Spec::new(node_config(&stub.url()), catalog())
        .env("K_OWUI", OWUI)
        .env("K_LOOP", LOOP)
        .env("K_OPEN", OPEN)
        .env("P_OUT", "peer-key-out")
        .env("P_IN", PEER_IN);
    spec.utility = Some(
        json!({"schema": "model-utility-v1", "providers": {"claude-local": {"models": [
            {"id": "emb", "kind": "embedding"}]}}})
        .to_string(),
    );
    if bridge {
        spec = spec.env("INFERENCE_ROUTER_BRIDGE_BIND_ADDRESS", "127.0.0.1");
    }
    if let Some(d) = tel {
        spec = spec
            .env("ROUTER_TELEMETRY_ENABLED", "true")
            .env("ROUTER_TELEMETRY_DIR", d.to_str().unwrap());
    }
    start(spec).await
}

const QWEN: &str = r#"{"model":"claude-local/qwen","max_tokens":5,"messages":[]}"#;

async fn send(url: &str, h: &[(&str, &str)], body: &str) -> (u16, Value) {
    post_with(&reqwest::Client::new(), url, "/v1/messages", h, body).await
}

#[tokio::test]
async fn client_key_admits_only_on_its_listener_and_source() {
    let s = stub().await;
    let bridge = node(&s, true, None).await;
    let plain = node(&s, false, None).await;
    let bearer = format!("Bearer {OWUI}");
    // owui: bridge only, either header.
    assert_eq!(
        send(&bridge.url, &[("authorization", &bearer)], QWEN)
            .await
            .0,
        200
    );
    assert_eq!(
        send(&bridge.url, &[("x-gateway-key", OWUI)], QWEN).await.0,
        200
    );
    // Same key, other listener → 401.
    let (st, v) = send(&plain.url, &[("authorization", &bearer)], QWEN).await;
    assert_eq!(st, 401, "{v}");
    assert_eq!(
        send(&plain.url, &[("x-gateway-key", OWUI)], QWEN).await.0,
        401
    );
    // loop: right listener, source outside its CIDR → 401.
    assert_eq!(
        send(&plain.url, &[("x-gateway-key", LOOP)], QWEN).await.0,
        401
    );
    // open: loopback, no sources → 200; not on the bridge.
    assert_eq!(
        send(&plain.url, &[("x-gateway-key", OPEN)], QWEN).await.0,
        200
    );
    assert_eq!(
        send(&bridge.url, &[("x-gateway-key", OPEN)], QWEN).await.0,
        401
    );
    // The bridge accepts named clients only: the local key and a peer key are 401 there.
    assert_eq!(
        send(&bridge.url, &[("x-gateway-key", KEY)], QWEN).await.0,
        401
    );
    assert_eq!(
        send(&bridge.url, &[("x-gateway-key", PEER_IN)], QWEN)
            .await
            .0,
        401
    );
    // No key, or a Bearer that is the local key (never read from Authorization) → 401.
    assert_eq!(send(&bridge.url, &[], QWEN).await.0, 401);
    let local_bearer = format!("Bearer {KEY}");
    assert_eq!(
        send(&plain.url, &[("authorization", &local_bearer)], QWEN)
            .await
            .0,
        401
    );
    // Legacy local key on loopback unchanged.
    assert_eq!(
        send(&plain.url, &[("x-gateway-key", KEY)], QWEN).await.0,
        200
    );
}

#[tokio::test]
async fn both_headers_follow_the_pinned_precedence() {
    let s = stub().await;
    let plain = node(&s, false, None).await;
    // Local key + Bearer: the 0001 path, the Bearer is the caller's OAuth and is forwarded.
    let h = [
        ("x-gateway-key", KEY),
        ("authorization", "Bearer oauth-tok"),
    ];
    let body = r#"{"model":"anthropic/claude-x","max_tokens":5,"messages":[]}"#;
    let (st, v) = send(&plain.url, &h, body).await;
    assert_eq!(st, 200, "{v}");
    let p = s.posts().pop().unwrap();
    assert_eq!(p.path, "/anthropic/v1/messages");
    assert_eq!(p.header("authorization"), Some("Bearer oauth-tok"));
    // Client key + Bearer: admitted as the client, the Bearer ignored and stripped.
    let h = [
        ("x-gateway-key", OPEN),
        ("authorization", "Bearer junk-tok"),
    ];
    assert_eq!(send(&plain.url, &h, QWEN).await.0, 200);
    let p = s.posts().pop().unwrap();
    assert_eq!(p.path, "/local/v1/messages");
    for (k, v) in &p.headers {
        let v = v.to_str().unwrap_or("");
        assert!(!v.contains("junk-tok") && !v.contains(OPEN), "{k} leaked");
    }
    // Neither header matches anything → 401.
    let h = [("x-gateway-key", "nope"), ("authorization", "Bearer nope2")];
    assert_eq!(send(&plain.url, &h, QWEN).await.0, 401);
}

#[tokio::test]
async fn out_of_scope_and_passthrough_are_403_without_an_upstream_call() {
    let s = stub().await;
    let bridge = node(&s, true, None).await;
    let plain = node(&s, false, None).await;
    let bearer = format!("Bearer {OWUI}");
    let codex = r#"{"model":"codex-x/gpt-x","max_tokens":5,"messages":[]}"#;
    let (st, v) = send(&bridge.url, &[("authorization", &bearer)], codex).await;
    assert_eq!(st, 403, "{v}");
    assert_eq!(v["error"]["code"], "client_scope");
    // An unscoped client still never reaches a caller-OAuth passthrough provider.
    let claude = r#"{"model":"anthropic/claude-x","max_tokens":5,"messages":[]}"#;
    let (st, v) = send(&plain.url, &[("x-gateway-key", OPEN)], claude).await;
    assert_eq!(st, 403, "{v}");
    assert!(s.posts().is_empty(), "no upstream call");
    // In scope: the utility id serves.
    let (st, _) = post_with(
        &reqwest::Client::new(),
        &bridge.url,
        "/v1/embeddings",
        &[("authorization", &bearer)],
        r#"{"model":"claude-local/emb","input":"x"}"#,
    )
    .await;
    assert_eq!(st, 200);
}

#[tokio::test]
async fn models_lists_only_the_client_scope() {
    let s = stub().await;
    let bridge = node(&s, true, None).await;
    let plain = node(&s, false, None).await;
    let r = reqwest::Client::new()
        .get(format!("{}/v1/models", bridge.url))
        .header("authorization", format!("Bearer {OWUI}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let v: Value = serde_json::from_str(&r.text().await.unwrap()).unwrap();
    assert_eq!(ids(&v), ["claude-local/qwen", "claude-local/emb"]);
    let (st, v) = models_with(&reqwest::Client::new(), &plain.url, OPEN).await;
    assert_eq!(st, 200);
    assert_eq!(
        ids(&v),
        ["claude-local/qwen", "codex-x/gpt-x", "claude-local/emb"]
    );
    assert_eq!(
        ids(&models(&plain.url).await).len(),
        4,
        "local key: unchanged"
    );
}

#[tokio::test]
async fn telemetry_records_the_client_name_never_a_credential() {
    let s = stub().await;
    let d = tmpdir("clients-tel");
    let bridge = node(&s, true, Some(&d)).await;
    let h = [
        ("x-gateway-key", OWUI),
        ("authorization", "Bearer bearer-secret"),
    ];
    assert_eq!(send(&bridge.url, &h, QWEN).await.0, 200);
    let mut text = String::new();
    for _ in 0..100 {
        text = std::fs::read_dir(&d)
            .unwrap()
            .filter_map(|e| std::fs::read_to_string(e.unwrap().path()).ok())
            .collect();
        if text.contains("\"kind\":\"request\"") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let rec: Value = text
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|r| r["kind"] == "request")
        .expect("a request record");
    assert_eq!(rec["client"], "owui");
    assert!(!text.contains(OWUI) && !text.contains("bearer-secret"));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn config_validation_split() {
    let base = node_config("http://127.0.0.1:9");
    let env_all = |k: &str| match k {
        "AUTH_STATIC_API_KEYS" => Some(KEY.to_string()),
        "K_OWUI" => Some(OWUI.into()),
        "K_LOOP" => Some(LOOP.into()),
        "K_OPEN" => Some(OPEN.into()),
        "P_OUT" => Some("o".into()),
        "P_IN" => Some(PEER_IN.into()),
        _ => None,
    };
    let s = config::from_json(&base, &env_all).unwrap();
    assert_eq!(s.clients.len(), 3);
    assert!(
        !format!("{:?}", s.clients).contains(OWUI),
        "debug hides keys"
    );
    let with = |f: &dyn Fn(&mut Value)| {
        let mut c = base.clone();
        f(&mut c);
        c
    };
    let err = |c: Value| config::from_json(&c, &env_all).unwrap_err();
    let e = err(with(&|c| c["clients"][1]["name"] = json!("OWUI")));
    assert!(e.contains("duplicate client name"), "{e}");
    let e = err(with(&|c| c["clients"][1]["keyEnv"] = json!("K_OWUI")));
    assert!(e.contains("another client's"), "{e}");
    for reserved in [
        "AUTH_STATIC_API_KEYS",
        "INFERENCE_ROUTER_GATEWAY_KEY",
        "P_IN",
        "P_OUT",
    ] {
        let e = err(with(&|c| c["clients"][0]["keyEnv"] = json!(reserved)));
        assert!(
            e.contains("local key or a peer key variable"),
            "{reserved}: {e}"
        );
    }
    let e = err(with(&|c| c["clients"][0]["listeners"] = json!(["lan"])));
    assert!(e.contains("unknown variant"), "{e}");
    let e = err(with(&|c| {
        c["clients"][0]["sources"] = json!(["198.51.100.0/40"])
    }));
    assert!(e.contains("bad CIDR"), "{e}");
    // Startup: an unset key names the variable; a key equal to the local or a peer key is
    // refused without printing the value.
    let unset = |k: &str| (k != "K_LOOP").then(|| env_all(k)).flatten();
    let e = config::from_json(&base, &unset).unwrap_err();
    assert!(e.contains("K_LOOP is unset or empty"), "{e}");
    for clash in [KEY, PEER_IN] {
        let env = |k: &str| {
            if k == "K_OPEN" {
                Some(clash.to_string())
            } else {
                env_all(k)
            }
        };
        let e = config::from_json(&base, &env).unwrap_err();
        assert!(
            e.contains("equals the local key or a peer key") && !e.contains(clash),
            "{e}"
        );
    }
    // --check-config: secret-free and topology-free, each keyEnv its own placeholder.
    let d = tmpdir("clients-check");
    let p = d.join("c.json");
    std::fs::write(&p, base.to_string()).unwrap();
    let s = config::check_file(p.to_str().unwrap()).unwrap();
    assert_eq!((s.clients.len(), s.bridge_address), (3, None));
    std::fs::write(
        &p,
        with(&|c| c["clients"][2]["keyEnv"] = json!("K_LOOP")).to_string(),
    )
    .unwrap();
    assert!(config::check_file(p.to_str().unwrap()).is_err());
    let _ = std::fs::remove_dir_all(&d);
}

/// Listing and request reach one scope decision per label ref (MO-1): a local ref on a
/// caller-OAuth passthrough provider is out of every client's scope on both sides, a peer ref
/// is judged by its id on both sides.
#[tokio::test]
async fn a_label_is_listed_exactly_when_its_refs_are_in_the_client_scope() {
    let s = stub().await;
    let mut spec = Spec::new(node_config(&s.url()), catalog())
        .env("K_OWUI", OWUI)
        .env("K_LOOP", LOOP)
        .env("K_OPEN", OPEN)
        .env("P_OUT", "peer-key-out")
        .env("P_IN", PEER_IN);
    spec.policy = Some(
        json!({"schema": "serving-policy-v1",
        "models": {"c-g": {"host-c": ["anthropic/claude-x"]}, "q-g": {"p": ["claude-local/pq"]}},
        "labels": {
            "claude-l": {"name": "Claude", "group": "c-g", "effort": null,
                         "targets": [{"node": "host-c", "id": "anthropic/claude-x"}]},
            "pq-l": {"name": "PQ", "group": "q-g", "effort": null,
                     "targets": [{"node": "p", "id": "claude-local/pq"}]}
        }})
        .to_string(),
    );
    let n = start(spec).await;
    let (_, list) = models_with(&reqwest::Client::new(), &n.url, OPEN).await;
    let listed = ids(&list);
    let h = [("x-gateway-key", OPEN)];
    let body = r#"{"model":"claude-l","max_tokens":5,"messages":[]}"#;
    let (st, v) = send(&n.url, &h, body).await;
    assert_eq!(
        (st, &v["error"]["code"]),
        (403, &json!("client_scope")),
        "{v}"
    );
    assert!(!listed.contains(&"claude-l".to_string()), "{listed:?}");
    // The peer ref is in scope (the peer enforces its own targets): listed, and the request
    // passes the scope check (it then fails on the peer, never as client_scope).
    assert!(listed.contains(&"pq-l".to_string()), "{listed:?}");
    let body = r#"{"model":"pq-l","max_tokens":5,"messages":[]}"#;
    let (st, v) = send(&n.url, &h, body).await;
    assert_ne!(v["error"]["code"], "client_scope", "{st} {v}");
    assert!(s.posts().iter().all(|p| !p.path.starts_with("/anthropic")));
}
