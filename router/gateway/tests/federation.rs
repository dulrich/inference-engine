//! Federation (plan `inference-federation` WP-2): paired in-process routers, each with its own
//! stub upstream, peered over ephemeral ports. Both ends run on one host, so the tests use the
//! `app::Seams` classification seam: connections from 127.0.0.2 (`common::OFF`) count as off
//! loopback; production classifies by the socket peer address alone. Fixtures only (gate 6).

mod common;

use common::*;
use inference_router::peers::{PeerModel, Timing};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const KAB: &str = "peer-key-a-to-b";
const KBA: &str = "peer-key-b-to-a";
const KCA: &str = "peer-key-c-to-a";

fn fast() -> Timing {
    Timing {
        poll_interval: Duration::from_millis(100),
        poll_deadline: Duration::from_millis(300),
        stale_after: Duration::from_millis(800),
        preconnect_budget: Duration::from_secs(9),
    }
}

fn slow_poll() -> Timing {
    Timing {
        poll_interval: Duration::from_secs(60),
        poll_deadline: Duration::from_millis(300),
        stale_after: Duration::from_secs(60),
        preconnect_budget: Duration::from_secs(9),
    }
}

/// A tower-like node: its local llama provider, a hosted passthrough provider, two codex-like
/// providers (one allowed to peer `b`) and a provider that is itself a chain.
fn tower(stub: &Stub, peers: Value, extra: Value) -> Value {
    let base = stub.url();
    let mut c = json!({"host": "127.0.0.1", "port": 0, "nodeName": "tower", "peers": peers, "providers": [
        {"name": "claude-local", "type": "openai_chat_completions", "localLeg": "native-messages",
         "apikey": "local-dummy", "baseurl": format!("{base}/local/v1")},
        {"name": "anthropic", "type": "anthropic", "credential": "caller-oauth-passthrough",
         "baseurl": format!("{base}/anthropic")},
        {"name": "codex-x", "type": "anthropic", "apikey": "cx", "baseurl": format!("{base}/codex-x")},
        {"name": "codex-ok", "type": "anthropic", "apikey": "co", "baseurl": format!("{base}/codex-ok")},
        {"name": "chain-y", "type": "anthropic", "credential": "upstream-gateway",
         "apiKeyEnv": "CHAIN_KEY", "baseurl": format!("{base}/chain")}
    ]});
    for (k, v) in extra.as_object().unwrap() {
        c[k] = v.clone();
    }
    c
}

fn tower_catalog() -> String {
    json!({"schema": "model-catalog-v1", "providers": {
        "claude-local": {"models": [{"id": "qwen"}, {"id": "shared"}]},
        "anthropic": {"models": [{"id": "claude-x"}]},
        "codex-x": {"models": [{"id": "gpt-x"}]},
        "codex-ok": {"models": [{"id": "gpt-ok"}]},
        "chain-y": {"models": [{"id": "remote-m"}]}
    }})
    .to_string()
}

fn small(stub: &Stub, peers: Value) -> Value {
    json!({"host": "127.0.0.1", "port": 0, "nodeName": "host-c", "peers": peers, "providers": [
        {"name": "claude-local", "type": "openai_chat_completions", "localLeg": "native-messages",
         "apikey": "local-dummy", "baseurl": format!("{}/local/v1", stub.url())}
    ]})
}

fn small_catalog() -> String {
    json!({"schema": "model-catalog-v1", "providers": {
        "claude-local": {"models": [{"id": "bqwen"}, {"id": "shared"}]}
    }})
    .to_string()
}

fn utility(models: Value) -> String {
    json!({"schema": "model-utility-v1", "providers": {"claude-local": {"models": models}}})
        .to_string()
}

fn peer(name: &str, url: &str, out_env: &str, in_env: &str) -> Value {
    json!({"name": name, "baseurl": url, "outboundKeyEnv": out_env, "inboundKeyEnv": in_env})
}

async fn wait_for<F: std::future::Future<Output = bool>>(what: &str, mut f: impl FnMut() -> F) {
    let t0 = Instant::now();
    while !f().await {
        assert!(t0.elapsed() < Duration::from_secs(8), "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn entry<'a>(list: &'a Value, id: &str) -> &'a Value {
    list["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["id"] == id)
        .unwrap_or_else(|| panic!("{id} not in {list}"))
}

async fn health(url: &str) -> Value {
    let r = reqwest::get(format!("{url}/health")).await.unwrap();
    serde_json::from_str(&r.text().await.unwrap()).unwrap()
}

fn last_post(s: &Stub) -> (String, Value) {
    let p = s.posts().pop().expect("a POST");
    (p.path, serde_json::from_slice(&p.raw).unwrap())
}

/// Tower `a` (serve_until) and host-c `b` (serve_generation) peered both ways; `c` is a peer
/// of `a` with no outbound key (unusable) whose inbound key still authenticates.
struct Pair {
    sa: Stub,
    sb: Stub,
    sc: Stub,
    a: Node,
    b: Node,
}

async fn pair() -> Pair {
    let (sa, sb, sc) = (stub().await, stub().await, stub().await);
    let (la, a_url) = prebind();
    let (lb, b_url) = prebind();
    let mut bs = Spec::new(
        small(&sb, json!([peer("a", &a_url, "B_TO_A", "A_TO_B")])),
        small_catalog(),
    )
    .env("A_TO_B", KAB)
    .env("B_TO_A", KBA);
    bs.utility = Some(utility(json!([
        {"id": "emb", "kind": "embedding", "maxInputTokens": 512},
        {"id": "emb-b", "kind": "embedding"},
        {"id": "rr", "kind": "rerank"}
    ])));
    (bs.seams, bs.timing, bs.listener, bs.generation) = (seams(), Some(fast()), Some(lb), true);
    let b = start(bs).await;
    let mut b_peer = peer("b", &b_url, "A_TO_B", "B_TO_A");
    b_peer["allowProviders"] = json!(["codex-ok"]);
    let peers = json!([b_peer, peer("c", &sc.url(), "A_TO_C", "C_TO_A")]);
    let mut as_ = Spec::new(tower(&sa, peers, json!({})), tower_catalog())
        .env("A_TO_B", KAB)
        .env("B_TO_A", KBA)
        .env("C_TO_A", KCA)
        .env("CHAIN_KEY", "chain-k");
    as_.utility = Some(utility(
        json!([{"id": "emb", "kind": "embedding", "maxInputTokens": 8192}]),
    ));
    (as_.seams, as_.timing, as_.listener) = (seams(), Some(fast()), Some(la));
    let a = start(as_).await;
    let url = a.url.clone();
    wait_for("a learns b's ids", || {
        let url = url.clone();
        async move { ids(&models(&url).await).contains(&"claude-local/emb-b".to_string()) }
    })
    .await;
    Pair { sa, sb, sc, a, b }
}

#[tokio::test]
async fn peer_only_ids_relay_on_every_route_and_local_ids_stay_local() {
    let Pair { sa, sb, sc, a, b } = pair().await;
    let h = [("x-gateway-key", KEY)];
    let cl = reqwest::Client::new();
    // Peer-only embedding and rerank: there is no live case for these.
    let (s, v) = post(
        &a.url,
        "/v1/embeddings",
        Some(KEY),
        r#"{"model":"emb-b","input":"x"}"#,
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["data"][0]["embedding"], json!([0.25, -1.0]));
    assert_eq!(last_post(&sb).0, "/local/v1/embeddings");
    assert_eq!(last_post(&sb).1["model"], "emb-b");
    let (s, v) = post(
        &a.url,
        "/v1/rerank",
        Some(KEY),
        r#"{"model":"claude-local/rr","query":"q","documents":["d"]}"#,
    )
    .await;
    assert_eq!(
        (s, &v["results"][0]["relevance_score"]),
        (200, &json!(0.5)),
        "{v}"
    );
    assert_eq!(last_post(&sb).0, "/local/v1/rerank");
    // Peer-only chat on messages, count_tokens and chat, and one streamed turn.
    for (path, body, want) in [
        (
            "/v1/messages",
            json!({"model": "bqwen", "max_tokens": 5, "messages": []}),
            "/local/v1/messages",
        ),
        (
            "/v1/messages/count_tokens",
            json!({"model": "claude-local/bqwen", "messages": []}),
            "/local/v1/messages/count_tokens",
        ),
        (
            "/v1/chat/completions",
            json!({"model": "bqwen", "messages": []}),
            "/local/v1/chat/completions",
        ),
    ] {
        let (s, v) = post(&a.url, path, Some(KEY), &body.to_string()).await;
        assert_eq!(s, 200, "{path}: {v}");
        assert_eq!(v["upstream_path"], want, "{path}: {v}");
        assert_eq!(last_post(&sb).1["model"], "bqwen");
    }
    let body = json!({"model": "bqwen", "max_tokens": 5, "stream": true, "messages": []});
    let (s, v) = post_with(&cl, &a.url, "/v1/messages", &h, &body.to_string()).await;
    assert_eq!(s, 200);
    assert!(
        v["raw"].as_str().unwrap().contains("event: message_stop"),
        "{v}"
    );
    // Local first: an id both nodes serve never leaves the node.
    let before = sb.posts().len();
    let (s, v) = post(
        &a.url,
        "/v1/messages",
        Some(KEY),
        r#"{"model":"shared","max_tokens":5,"messages":[]}"#,
    )
    .await;
    assert_eq!(
        (s, v["upstream_path"].as_str()),
        (200, Some("/local/v1/messages"))
    );
    let (s, _) = post(
        &a.url,
        "/v1/embeddings",
        Some(KEY),
        r#"{"model":"emb","input":"x"}"#,
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(sb.posts().len(), before);
    assert_eq!(sa.posts().len(), 2);
    // A hop-marked request is never relayed onward (local key: the local refusal).
    let marked = [("x-gateway-key", KEY), ("x-inference-hop", "1")];
    let (s, v) = post_with(
        &cl,
        &a.url,
        "/v1/messages",
        &marked,
        r#"{"model":"bqwen","max_tokens":5,"messages":[]}"#,
    )
    .await;
    assert_ne!(s, 200, "{v}");
    assert_eq!(sb.posts().len(), before);
    // The unusable peer is never polled; /health reports both peers without key or address.
    assert_eq!(sc.polls(), 0);
    let hv = health(&a.url).await;
    assert_eq!(hv["peers"][0]["name"], "b");
    assert_eq!(hv["peers"][0]["state"], "ok");
    assert!(hv["peers"][0]["advertised"].as_u64().unwrap() >= 5, "{hv}");
    assert!(hv["peers"][0]["lastSuccessAgeMs"].is_u64());
    assert_eq!(hv["peers"][1]["state"], "unusable");
    let text = hv.to_string();
    for secret in [KAB, KBA, KCA, &b.url[7..]] {
        assert!(!text.contains(secret), "{text}");
    }
    // A health without peers has no `peers` key (checked on a peerless node elsewhere).
    let _ = b;
}

#[tokio::test]
async fn merged_list_names_nodes_keeps_limits_and_never_advertises_transitively() {
    let Pair { a, b, .. } = pair().await;
    let list = models(&a.url).await;
    let got = ids(&list);
    // Local ids first, exactly as before (plus `node`), then peer-only ids.
    assert_eq!(
        got[..7],
        [
            "claude-local/qwen",
            "claude-local/shared",
            "anthropic/claude-x",
            "codex-x/gpt-x",
            "codex-ok/gpt-ok",
            "chain-y/remote-m",
            "claude-local/emb"
        ]
    );
    assert_eq!(
        got[7..],
        [
            "claude-local/bqwen",
            "claude-local/emb-b",
            "claude-local/rr"
        ]
    );
    assert_eq!(
        entry(&list, "claude-local/qwen"),
        &json!({"id": "claude-local/qwen", "object": "model", "created": 0, "owned_by": "claude-local", "node": "tower"})
    );
    // An alias both nodes serve: one entry, routed locally, every node's own limit visible.
    assert_eq!(
        entry(&list, "claude-local/emb")["nodes"],
        json!([{"node": "tower", "max_input_tokens": 8192}, {"node": "b", "max_input_tokens": 512}])
    );
    assert_eq!(entry(&list, "claude-local/emb")["max_input_tokens"], 8192);
    let e = entry(&list, "claude-local/emb-b");
    assert_eq!((&e["node"], &e["kind"]), (&json!("b"), &json!("embedding")));
    assert!(entry(&list, "claude-local/bqwen").get("kind").is_none());
    // The Anthropic list form carries the same fields.
    let r = reqwest::Client::new()
        .get(format!("{}/v1/models", a.url))
        .header("x-gateway-key", KEY)
        .header("anthropic-version", "2023-06-01")
        .send()
        .await
        .unwrap();
    let al: Value = serde_json::from_str(&r.text().await.unwrap()).unwrap();
    assert_eq!(entry(&al, "claude-local/rr")["kind"], "rerank");
    assert_eq!(al["last_id"], "claude-local/rr");
    // No transitive advertising: b learned a's ids, but a's peer view (asked by c, or by b)
    // never holds b's, hosted-passthrough, chain or unallowed codex ids. c (no allowance) sees
    // only what a serves itself; b additionally sees its allowed `codex-ok` provider.
    let off = off_client();
    for (key, want) in [
        (
            KCA,
            &[
                "claude-local/qwen",
                "claude-local/shared",
                "claude-local/emb",
            ][..],
        ),
        (
            KBA,
            &[
                "claude-local/qwen",
                "claude-local/shared",
                "codex-ok/gpt-ok",
                "claude-local/emb",
            ][..],
        ),
    ] {
        let (s, v) = models_with(&off, &a.url, key).await;
        assert_eq!(s, 200);
        assert_eq!(ids(&v), want, "{key}");
        assert_eq!(v["data"][0]["node"], "tower");
        assert_eq!(entry(&v, "claude-local/emb")["kind"], "embedding");
    }
    let burl = b.url.clone();
    wait_for("b learns a's ids", || {
        let u = burl.clone();
        async move { ids(&models(&u).await).contains(&"codex-ok/gpt-ok".to_string()) }
    })
    .await;
    let bl = ids(&models(&b.url).await);
    let codex: Vec<_> = bl.iter().filter(|i| i.starts_with("codex")).collect();
    assert_eq!(codex, ["codex-ok/gpt-ok"], "{bl:?}");
    assert!(!bl
        .iter()
        .any(|i| i.starts_with("anthropic/") || i.starts_with("chain-y/")));
    assert!(bl.contains(&"claude-local/qwen".to_string()));
}

#[tokio::test]
async fn an_allowed_provider_listed_to_a_peer_is_usable_through_it() {
    let Pair { sa, a: _a, b, .. } = pair().await;
    let burl = b.url.clone();
    wait_for("b learns codex-ok", || {
        let u = burl.clone();
        async move { ids(&models(&u).await).contains(&"codex-ok/gpt-ok".to_string()) }
    })
    .await;
    assert_eq!(entry(&models(&b.url).await, "codex-ok/gpt-ok")["node"], "a");
    let body = json!({"model": "codex-ok/gpt-ok", "max_tokens": 5, "messages": []}).to_string();
    let (s, v) = post(&b.url, "/v1/messages", Some(KEY), &body).await;
    assert_eq!(s, 200, "{v}");
    let (path, sent) = last_post(&sa);
    assert!(path.starts_with("/codex-ok"), "{path}");
    assert_eq!(sent["model"], "gpt-ok");
}

#[tokio::test]
async fn a_passthrough_provider_named_in_allow_providers_stays_unlisted_to_the_peer() {
    let sa = stub().await;
    let mut b_peer = peer("b", "http://127.0.0.1:9", "A_TO_B", "B_TO_A");
    b_peer["allowProviders"] = json!(["codex-ok", "anthropic"]);
    let (l, _) = prebind();
    let mut spec = Spec::new(tower(&sa, json!([b_peer]), json!({})), tower_catalog())
        .env("B_TO_A", KBA)
        .env("CHAIN_KEY", "chain-k");
    (spec.seams, spec.listener) = (seams(), Some(l));
    let a = start(spec).await;
    let (s, v) = models_with(&off_client(), &a.url, KBA).await;
    assert_eq!(s, 200);
    let got = ids(&v);
    assert!(got.contains(&"codex-ok/gpt-ok".to_string()), "{got:?}");
    assert!(
        !got.iter()
            .any(|i| i.starts_with("anthropic/") || i.starts_with("codex-x/")),
        "{got:?}"
    );
}

#[tokio::test]
async fn relay_sends_only_the_peer_key_and_the_hop_mark_and_telemetry_names_the_peer() {
    let (sa, sf) = (stub().await, stub().await);
    *sf.models.lock().unwrap() = json!({"data": [
        {"id": "claude-local/fm"},
        {"id": "claude-local/femb", "kind": "embedding", "max_input_tokens": 256}
    ]});
    let dir = tmpdir("fed-tel");
    let d = dir.to_str().unwrap().to_string();
    let mut spec = Spec::new(
        tower(
            &sa,
            json!([peer("f", &sf.url(), "A_TO_F", "F_TO_A")]),
            json!({}),
        ),
        tower_catalog(),
    )
    .env("A_TO_F", "kaf-secret")
    .env("ROUTER_TELEMETRY_ENABLED", "true")
    .env("ROUTER_TELEMETRY_DIR", &d);
    (spec.seams, spec.timing) = (seams(), Some(fast()));
    let a = start(spec).await;
    let url = a.url.clone();
    wait_for("a polls f", || {
        let url = url.clone();
        async move { ids(&models(&url).await).contains(&"claude-local/fm".to_string()) }
    })
    .await;
    let poll = sf.seen().into_iter().find(|s| s.method == "GET").unwrap();
    assert_eq!(poll.headers["x-gateway-key"], "kaf-secret");
    let h = [
        ("x-gateway-key", KEY),
        ("authorization", "Bearer oauth-secret"),
        ("x-api-key", "caller-secret"),
        ("anthropic-beta", "b1"),
    ];
    let body =
        r#"{"model":"fm","max_tokens":5,"messages":[{"role":"user","content":"zz-private"}]}"#;
    let (s, v) = post_with(&reqwest::Client::new(), &a.url, "/v1/messages", &h, body).await;
    assert_eq!(s, 200, "{v}");
    let (s, _) = post(
        &a.url,
        "/v1/embeddings",
        Some(KEY),
        r#"{"model":"femb","input":"x"}"#,
    )
    .await;
    assert_eq!(s, 200);
    let posts = sf.posts();
    assert_eq!(posts[0].path, "/v1/messages");
    assert_eq!(posts[1].path, "/v1/embeddings");
    for p in &posts {
        assert_eq!(p.headers["x-gateway-key"], "kaf-secret");
        assert_eq!(p.headers["x-inference-hop"], "1");
        assert!(p.headers.get("authorization").is_none() && p.headers.get("x-api-key").is_none());
    }
    assert_eq!(posts[0].headers["anthropic-beta"], "b1");
    let sent: Value = serde_json::from_slice(&posts[0].raw).unwrap();
    assert_eq!(sent["model"], "claude-local/fm");
    let sent: Value = serde_json::from_slice(&posts[1].raw).unwrap();
    assert_eq!(sent["model"], "claude-local/femb");
    assert!(sa.posts().is_empty());
    let mut text = String::new();
    for _ in 0..50 {
        text = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| std::fs::read_to_string(e.ok()?.path()).ok())
            .collect();
        if text.matches("\"peer:f\"").count() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(text.contains("\"peer:f\""), "{text}");
    assert!(text.contains("peer://f/v1/messages"), "{text}");
    for secret in [
        "kaf-secret",
        "oauth-secret",
        "caller-secret",
        "zz-private",
        &sf.addr.to_string(),
    ] {
        assert!(!text.contains(secret), "{secret}: {text}");
    }
}

/// Peer-key scope and connection classification, on both serving paths.
#[tokio::test]
async fn peer_key_scope_and_connection_classification_on_both_serving_paths() {
    for generation in [false, true] {
        let sa = stub().await;
        let mut b_peer = peer("b", "http://127.0.0.1:9", "A_TO_B", "B_TO_A");
        b_peer["allowProviders"] = json!(["codex-ok"]);
        let (l, _) = prebind();
        let mut spec = Spec::new(tower(&sa, json!([b_peer]), json!({})), tower_catalog())
            .env("B_TO_A", KBA)
            .env("CHAIN_KEY", "chain-k");
        (spec.seams, spec.listener, spec.generation) = (seams(), Some(l), generation);
        let a = start(spec).await;
        let off = off_client();
        let on = reqwest::Client::new();
        let pk = [("x-gateway-key", KBA)];
        let msg = |m: &str| json!({"model": m, "max_tokens": 5, "messages": []}).to_string();
        // In scope: the node's own llama ids and the explicitly allowed provider.
        for m in ["claude-local/qwen", "qwen", "codex-ok/gpt-ok"] {
            let (s, v) = post_with(&off, &a.url, "/v1/messages", &pk, &msg(m)).await;
            assert_eq!(s, 200, "{generation} {m}: {v}");
        }
        assert_eq!(sa.posts().len(), 3);
        // Out of scope, with and without the hop mark: no upstream call.
        let marked = [("x-gateway-key", KBA), ("x-inference-hop", "1")];
        for (h, path, body) in [
            (&pk[..], "/v1/messages", msg("anthropic/claude-x")),
            (&pk[..], "/v1/messages", msg("claude-x")),
            (&marked[..], "/v1/messages", msg("anthropic/claude-x")),
            (&pk[..], "/v1/messages", msg("codex-x/gpt-x")),
            (&pk[..], "/v1/messages", msg("chain-y/remote-m")),
            (&pk[..], "/v1/messages/count_tokens", msg("codex-x/gpt-x")),
            (&marked[..], "/v1/messages", msg("not-served-here")),
            (
                &pk[..],
                "/v1/systemone",
                json!({"model": "x/y", "state": {}}).to_string(),
            ),
        ] {
            let (s, v) = post_with(&off, &a.url, path, h, &body).await;
            assert_eq!(
                (s, v["error"]["code"].as_str()),
                (403, Some("peer_scope")),
                "{generation} {body}: {v}"
            );
        }
        assert_eq!(sa.posts().len(), 3);
        // Classification: a peer key only off loopback; a wrong key nowhere; the local key on
        // loopback and (default switch) off loopback.
        let (s, v) = post_with(&on, &a.url, "/v1/messages", &pk, &msg("qwen")).await;
        assert_eq!(s, 401, "{v}");
        assert!(v["error"]["message"].as_str().unwrap().contains("loopback"));
        for c in [&on, &off] {
            let (s, _) = post_with(
                c,
                &a.url,
                "/v1/messages",
                &[("x-gateway-key", "wrong")],
                &msg("qwen"),
            )
            .await;
            assert_eq!(s, 401);
            let (s, v) = post_with(
                c,
                &a.url,
                "/v1/messages",
                &[("x-gateway-key", KEY)],
                &msg("qwen"),
            )
            .await;
            assert_eq!(s, 200, "{v}");
        }
        // A header claiming another source changes nothing.
        let spoof = [
            ("x-gateway-key", KBA),
            ("x-forwarded-for", "192.0.2.9"),
            ("forwarded", "for=192.0.2.9"),
        ];
        let (s, _) = post_with(&on, &a.url, "/v1/messages", &spoof, &msg("qwen")).await;
        assert_eq!(s, 401);
        assert_eq!(sa.posts().len(), 5);
        // The switch off: the local key is refused off loopback, still accepted on it.
        let sx = stub().await;
        let (l, _) = prebind();
        let mut spec = Spec::new(
            tower(&sx, json!([]), json!({"localKeyOffLoopback": false})),
            tower_catalog(),
        )
        .env("CHAIN_KEY", "chain-k");
        (spec.seams, spec.listener, spec.generation) = (seams(), Some(l), generation);
        let x = start(spec).await;
        let (s, v) = post_with(
            &off,
            &x.url,
            "/v1/messages",
            &[("x-gateway-key", KEY)],
            &msg("qwen"),
        )
        .await;
        assert_eq!(s, 401, "{v}");
        let (s, _) = models_with(&off, &x.url, KEY).await;
        assert_eq!(s, 401);
        let (s, _) = post_with(
            &on,
            &x.url,
            "/v1/messages",
            &[("x-gateway-key", KEY)],
            &msg("qwen"),
        )
        .await;
        assert_eq!(s, 200);
        assert!(health(&x.url).await.get("peers").is_none());
    }
}

/// A listener whose accept queue is full: a further connect hangs (SYNs are dropped).
fn hanging() -> (socket2::Socket, Vec<std::net::TcpStream>, String) {
    let s = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    s.bind(
        &"127.0.0.1:0"
            .parse::<std::net::SocketAddr>()
            .unwrap()
            .into(),
    )
    .unwrap();
    s.listen(0).unwrap();
    let addr = s.local_addr().unwrap().as_socket().unwrap();
    let mut held = Vec::new();
    for _ in 0..8 {
        match std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(150)) {
            Ok(c) => held.push(c),
            Err(_) => break,
        }
    }
    (s, held, format!("http://{addr}"))
}

/// A peer that accepts, reads the request, and closes without answering.
async fn dying() -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut c, _)) = l.accept().await else {
                return;
            };
            tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                let mut buf = [0u8; 4096];
                let _ = c.read(&mut buf).await;
                drop(c);
            });
        }
    });
    format!("http://{addr}")
}

fn closed_port() -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    drop(l);
    url
}

/// Tower with peers `p0..` at `urls`, all seeded as advertising `claude-local/x`.
async fn failover_node(sa: &Stub, urls: &[String], timing: Timing, connect_ms: &str) -> Node {
    let peers: Vec<Value> = urls
        .iter()
        .enumerate()
        .map(|(i, u)| peer(&format!("p{i}"), u, "OUT", &format!("IN{i}")))
        .collect();
    let mut spec = Spec::new(tower(sa, json!(peers), json!({})), tower_catalog())
        .env("OUT", "k-out")
        .env("CHAIN_KEY", "chain-k")
        .env("UPSTREAM_CONNECT_TIMEOUT_MS", connect_ms);
    (spec.seams, spec.timing) = (seams(), Some(timing));
    let a = start(spec).await;
    let x = vec![PeerModel {
        id: "claude-local/x".into(),
        kind: None,
        max_input_tokens: None,
    }];
    for i in 0..urls.len() {
        a.state.peers.record(i, Some(x.clone()));
    }
    a
}

fn x_models() -> Value {
    json!({"data": [{"id": "claude-local/x"}]})
}

#[tokio::test]
async fn next_peer_only_before_a_connection_or_on_a_cap_refusal_within_the_budget() {
    let sa = stub().await;
    let msg = r#"{"model":"x","max_tokens":5,"messages":[]}"#;
    let good = stub().await;
    *good.models.lock().unwrap() = x_models();
    // A connection refused: the next peer serves.
    let a = failover_node(&sa, &[closed_port(), good.url()], slow_poll(), "300").await;
    let (s, v) = post(&a.url, "/v1/messages", Some(KEY), msg).await;
    assert_eq!(
        (s, v["upstream_path"].as_str()),
        (200, Some("/v1/messages")),
        "{v}"
    );
    assert_eq!(good.posts().len(), 1);
    // An explicit cap refusal: the next peer serves.
    let capped = stub().await;
    *capped.models.lock().unwrap() = x_models();
    capped.cap.store(true, std::sync::atomic::Ordering::SeqCst);
    let a = failover_node(&sa, &[capped.url(), good.url()], slow_poll(), "300").await;
    let (s, v) = post(&a.url, "/v1/messages", Some(KEY), msg).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!((capped.posts().len(), good.posts().len()), (1, 2));
    // Both capped: the standard envelope, the cap stage last, still retryable 503.
    let a = failover_node(&sa, &[capped.url(), capped.url()], slow_poll(), "300").await;
    let (s, v) = post(&a.url, "/v1/messages", Some(KEY), msg).await;
    assert_eq!(
        (s, &v["error"]["message"]),
        (503, &json!("All target providers failed.")),
        "{v}"
    );
    assert_eq!(v["error"]["attempts"][1]["stage"], "peer_cap");
    // An established connection that dies: no next peer.
    let a = failover_node(&sa, &[dying().await, good.url()], slow_poll(), "300").await;
    let (s, v) = post(&a.url, "/v1/messages", Some(KEY), msg).await;
    assert_eq!(s, 502, "{v}");
    assert!(!v.to_string().contains("127.0.0.1"), "{v}");
    assert_eq!(good.posts().len(), 2);
    // The pre-connect budget: two silent connects cost one connect bound each; with a 500 ms
    // budget and 300 ms connects only the first is tried, then the envelope.
    let (_h1, _c1, u1) = hanging();
    let (_h2, _c2, u2) = hanging();
    let t = Timing {
        preconnect_budget: Duration::from_millis(500),
        ..slow_poll()
    };
    let a = failover_node(&sa, &[u1, u2, good.url()], t, "300").await;
    let t0 = Instant::now();
    let (s, v) = post(&a.url, "/v1/messages", Some(KEY), msg).await;
    let took = t0.elapsed();
    assert_eq!(s, 504, "{v}");
    assert_eq!(v["error"]["attempts"][0]["stage"], "peer_connect", "{v}");
    assert_eq!(v["error"]["attempts"][1]["stage"], "peer_budget", "{v}");
    assert!(took < Duration::from_millis(1500), "{took:?}");
    assert_eq!(good.posts().len(), 2);
    assert!(sa.posts().is_empty());
}

#[tokio::test]
async fn peer_cap_refuses_the_second_request_and_releases_on_disconnect() {
    let sb = stub().await;
    let mut spec = Spec::new(
        {
            let mut c = small(
                &sb,
                json!([peer("a", "http://127.0.0.1:9", "B_TO_A", "A_TO_B")]),
            );
            c["peerConcurrencyCap"] = json!(1);
            c
        },
        small_catalog(),
    )
    .env("A_TO_B", KAB);
    spec.seams = seams();
    let b = start(spec).await;
    let off = off_client();
    let held = off
        .post(format!("{}/v1/messages", b.url))
        .header("x-gateway-key", KAB)
        .body(r#"{"model":"bqwen","max_tokens":5,"stream":true,"hold":true,"messages":[]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(held.status().as_u16(), 200);
    assert_eq!(b.state.peers.in_flight(), 1);
    let pk = [("x-gateway-key", KAB)];
    let msg = r#"{"model":"bqwen","max_tokens":5,"messages":[]}"#;
    let r = off
        .post(format!("{}/v1/messages", b.url))
        .header("x-gateway-key", KAB)
        .body(msg)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 503);
    assert_eq!(r.headers()["retry-after"], "1");
    let v: Value = serde_json::from_str(&r.text().await.unwrap()).unwrap();
    assert_eq!(v["error"]["code"], "peer_cap");
    assert_eq!(v["error"]["type"], "overloaded_error");
    // Discovery is exempt; local clients are never counted.
    let (s, v) = models_with(&off, &b.url, KAB).await;
    assert_eq!((s, ids(&v).len()), (200, 2));
    let (s, _) = post(&b.url, "/v1/messages", Some(KEY), msg).await;
    assert_eq!(s, 200);
    assert_eq!(b.state.peers.in_flight(), 1);
    // A client disconnect mid-stream releases the slot.
    drop(held);
    let st = b.state.clone();
    wait_for("cap slot released", || {
        let st = st.clone();
        async move { st.peers.in_flight() == 0 }
    })
    .await;
    let (s, v) = post_with(&off, &b.url, "/v1/messages", &pk, msg).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(b.state.peers.in_flight(), 0);
}

#[tokio::test]
async fn a_peer_that_goes_silent_ages_out_of_the_list() {
    let (sa, ss) = (stub().await, stub().await);
    *ss.models.lock().unwrap() = json!({"data": [{"id": "claude-local/sx"}]});
    let mut spec = Spec::new(
        tower(&sa, json!([peer("s", &ss.url(), "OUT", "IN")]), json!({})),
        tower_catalog(),
    )
    .env("OUT", "k-out")
    .env("CHAIN_KEY", "chain-k");
    (spec.seams, spec.timing) = (seams(), Some(fast()));
    let a = start(spec).await;
    let url = a.url.clone();
    let has = |url: String| async move {
        ids(&models(&url).await).contains(&"claude-local/sx".to_string())
    };
    wait_for("listed", || has(url.clone())).await;
    // It still accepts connections but never answers discovery.
    ss.silent.store(true, std::sync::atomic::Ordering::SeqCst);
    let t0 = Instant::now();
    wait_for("aged out", || {
        let url = url.clone();
        async move { !has(url).await }
    })
    .await;
    // Within the staleness bound plus one poll round and its deadline.
    assert!(
        t0.elapsed() < Duration::from_millis(800 + 100 + 300 + 500),
        "{:?}",
        t0.elapsed()
    );
    let hv = health(&a.url).await;
    assert_eq!(hv["peers"][0]["state"], "failed", "{hv}");
    assert_eq!(hv["peers"][0]["advertised"], 0);
    let (s, _) = post(
        &a.url,
        "/v1/messages",
        Some(KEY),
        r#"{"model":"sx","max_tokens":5,"messages":[]}"#,
    )
    .await;
    assert_ne!(s, 200);
    assert!(ss.posts().is_empty());
}

// ---------------------------------------------------------------- the id classifier (R1)

/// A node with one peer `p0` (stub `peer`) advertising `ads`, plus a non-default OpenAI-kind
/// provider (`openrouter`), a `systemone` provider and a utility embedding id `emb`.
async fn classifier_node(local: &Stub, peer: &Stub, ads: Value) -> Node {
    let base = local.url();
    let config = json!({"host": "127.0.0.1", "port": 0, "nodeName": "tower",
        "peers": [{"name": "p0", "baseurl": peer.url(), "outboundKeyEnv": "OUT", "inboundKeyEnv": "IN0"}],
        "providers": [
        {"name": "claude-local", "type": "openai_chat_completions", "localLeg": "native-messages",
         "apikey": "local-dummy", "baseurl": format!("{base}/local/v1")},
        {"name": "anthropic", "type": "anthropic", "credential": "caller-oauth-passthrough",
         "baseurl": format!("{base}/anthropic")},
        {"name": "openrouter", "type": "openai_chat_completions", "apikey": "or",
         "baseurl": format!("{base}/or")},
        {"name": "decide", "type": "systemone", "apikey": "d", "baseurl": format!("{base}/decide")}
    ]});
    let catalog = json!({"schema": "model-catalog-v1", "providers": {
        "claude-local": {"models": [{"id": "qwen"}]},
        "anthropic": {"models": [{"id": "claude-x"}]},
        "openrouter": {"models": [{"id": "or-only"}]},
        "decide": {"models": [{"id": "m"}]}
    }})
    .to_string();
    *peer.models.lock().unwrap() = json!({"data": ads});
    let mut spec = Spec::new(config, catalog)
        .env("OUT", "k-out")
        .env("IN0", "k-in0");
    spec.utility = Some(utility(json!([{"id": "emb", "kind": "embedding"}])));
    (spec.seams, spec.timing) = (seams(), Some(slow_poll()));
    let a = start(spec).await;
    let url = a.url.clone();
    wait_for("the peer's ids are learned", || {
        let url = url.clone();
        async move { !models(&url).await["data"].as_array().unwrap().is_empty() }
    })
    .await;
    wait_for("the poll lands", || {
        let st = a.state.clone();
        async move { !st.peers.advertised().is_empty() }
    })
    .await;
    a
}

fn msg(model: &str) -> String {
    json!({"model": model, "max_tokens": 5, "messages": []}).to_string()
}

#[tokio::test]
async fn declared_ids_stay_local_even_when_they_refuse_and_a_peer_advertises_them() {
    let (local, peer) = (stub().await, stub().await);
    // The peer advertises every id below, as chat.
    let ads =
        json!([{"id": "x/emb"}, {"id": "openrouter/or-only"}, {"id": "x/fed"}, {"id": "x/m"}]);
    let a = classifier_node(&local, &peer, ads).await;
    // A utility id on a chat route: the local `wrong_route` 400.
    let (s, v) = post(&a.url, "/v1/messages", Some(KEY), &msg("emb")).await;
    assert_eq!(
        (s, &v["error"]["code"]),
        (400, &json!("wrong_route")),
        "{v}"
    );
    // A protocol mismatch: the local 400.
    let (s, v) = post(
        &a.url,
        "/v1/messages",
        Some(KEY),
        &msg("openrouter/or-only"),
    )
    .await;
    assert_eq!(
        (s, &v["error"]["code"]),
        (400, &json!("protocol_mismatch")),
        "{v}"
    );
    // A bare id only the non-default `openrouter` declares: still the `model_resolution` 400
    // envelope on this route, now naming the `provider/model` form.
    let (s, v) = post(&a.url, "/v1/messages", Some(KEY), &msg("or-only")).await;
    assert_eq!(s, 400, "{v}");
    assert_eq!(v["error"]["message"], "All target providers failed.");
    let attempts = v["error"]["attempts"].as_array().unwrap();
    assert!(!attempts.is_empty());
    for at in attempts {
        assert_eq!(at["stage"], "model_resolution", "{v}");
        let m = at["message"].as_str().unwrap();
        assert!(m.contains("request it as \"openrouter/or-only\""), "{m}");
    }
    // A `/v1/systemone` miss: the local 404, never a peer call.
    let (s, v) = post(&a.url, "/v1/systemone", Some(KEY), r#"{"model":"fed"}"#).await;
    assert_eq!(
        (s, &v["error"]["code"]),
        (404, &json!("model_not_found")),
        "{v}"
    );
    let (s, _) = post(&a.url, "/v1/systemone", Some(KEY), r#"{"model":"x/m"}"#).await;
    assert_eq!(s, 404);
    assert!(peer.posts().is_empty(), "no declared id left the node");
    assert!(
        local.posts().is_empty(),
        "every refusal made no upstream call"
    );
    // An undeclared id federates.
    let (s, v) = post(&a.url, "/v1/messages", Some(KEY), &msg("fed")).await;
    assert_eq!((s, &v["model"]), (200, &json!("x/fed")), "{v}");
    assert_eq!(peer.posts().len(), 1);
}

#[tokio::test]
async fn a_mixed_case_provider_prefix_matches_a_peer_advertisement() {
    let (local, peer) = (stub().await, stub().await);
    let a = classifier_node(&local, &peer, json!([{"id": "claude-local/fed2"}])).await;
    let (s, v) = post(&a.url, "/v1/messages", Some(KEY), &msg("CLAUDE-Local/fed2")).await;
    assert_eq!((s, &v["model"]), (200, &json!("claude-local/fed2")), "{v}");
    assert_eq!(peer.posts().len(), 1);
}

#[tokio::test]
async fn a_peer_caller_outside_the_scope_is_refused_on_both_route_families() {
    let (local, peer) = (stub().await, stub().await);
    let a = classifier_node(&local, &peer, json!([])).await;
    let cl = off_client();
    let h = [("x-gateway-key", "k-in0")];
    for (path, body) in [
        // A declared id with no peer-usable target, and an undeclared id: Messages family.
        ("/v1/messages", msg("claude-x")),
        ("/v1/messages", msg("undeclared")),
        ("/v1/messages/count_tokens", msg("undeclared")),
        // A catalog id and an undeclared id on a utility route.
        (
            "/v1/embeddings",
            r#"{"model":"qwen","input":"x"}"#.to_string(),
        ),
        (
            "/v1/embeddings",
            r#"{"model":"undeclared","input":"x"}"#.to_string(),
        ),
    ] {
        let (s, v) = post_with(&cl, &a.url, path, &h, &body).await;
        assert_eq!(
            (s, &v["error"]["code"]),
            (403, &json!("peer_scope")),
            "{path} {body}: {v}"
        );
    }
    // In scope: the local llama id, and a utility id on its own route.
    let (s, v) = post_with(&cl, &a.url, "/v1/messages", &h, &msg("qwen")).await;
    assert_eq!(s, 200, "{v}");
    let (s, v) = post_with(
        &cl,
        &a.url,
        "/v1/embeddings",
        &h,
        r#"{"model":"emb","input":"x"}"#,
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(local.posts().len(), 2);
    assert!(peer.posts().is_empty());
}

/// A node whose default OpenAI-kind provider is an uncredentialed empty-`models[]` provider:
/// it routes any id locally, yet declares nothing.
async fn wildcard_node(local: &Stub, peer: &Stub, ads: Value) -> Node {
    let config = json!({"host": "127.0.0.1", "port": 0,
        "peers": [{"name": "p0", "baseurl": peer.url(), "outboundKeyEnv": "OUT", "inboundKeyEnv": "IN0"}],
        "providers": [
        {"name": "wild", "type": "openai_chat_completions", "baseurl": format!("{}/wild/v1", local.url())}
    ]});
    let catalog =
        json!({"schema": "model-catalog-v1", "providers": {"wild": {"models": []}}}).to_string();
    *peer.models.lock().unwrap() = json!({"data": ads});
    let mut spec = Spec::new(config, catalog)
        .env("OUT", "k-out")
        .env("IN0", "k-in0");
    (spec.seams, spec.timing) = (seams(), Some(slow_poll()));
    let a = start(spec).await;
    wait_for("the poll lands", || {
        let st = a.state.clone();
        async move { st.peers.health()[0]["state"] == "ok" }
    })
    .await;
    a
}

#[tokio::test]
async fn an_empty_models_provider_routes_locally_but_an_advertiser_goes_first() {
    let (local, peer) = (stub().await, stub().await);
    let a = wildcard_node(&local, &peer, json!([{"id": "p/adv"}])).await;
    // Resolves as today: the wildcard provider is the target for any id with no advertiser,
    // and (uncredentialed) fails locally at `provider_config` with no upstream call.
    let chat = |m: &str| json!({"model": m, "messages": []}).to_string();
    let (s, v) = post(&a.url, "/v1/chat/completions", Some(KEY), &chat("anything")).await;
    assert_eq!(s, 503, "{v}");
    let at = &v["error"]["attempts"][0];
    assert_eq!(
        (&at["provider_name"], &at["stage"]),
        (&json!("wild"), &json!("provider_config")),
        "{v}"
    );
    assert!(local.posts().is_empty() && peer.posts().is_empty());
    // Undeclared, so an advertising peer is consulted first.
    let (s, v) = post(&a.url, "/v1/chat/completions", Some(KEY), &chat("adv")).await;
    assert_eq!((s, &v["model"]), (200, &json!("p/adv")), "{v}");
    assert_eq!((local.posts().len(), peer.posts().len()), (0, 1));
}

/// The peer-origin mark (`x-inference-peer-origin`): set toward the loopback codex provider for
/// a peer caller, absent for a local caller (even one that sends its own copy) and never sent
/// to a provider that is not a loopback provider-key one.
#[tokio::test]
async fn peer_origin_mark_reaches_only_the_loopback_codex_provider_for_peer_callers() {
    let sa = stub().await;
    let mut b_peer = peer("b", "http://127.0.0.1:9", "A_TO_B", "B_TO_A");
    b_peer["allowProviders"] = json!(["codex-ok"]);
    let (l, _) = prebind();
    let mut spec = Spec::new(tower(&sa, json!([b_peer]), json!({})), tower_catalog())
        .env("B_TO_A", KBA)
        .env("CHAIN_KEY", "chain-k");
    (spec.seams, spec.listener) = (seams(), Some(l));
    let a = start(spec).await;
    let off = off_client();
    let on = reqwest::Client::new();
    let msg = |m: &str| json!({"model": m, "max_tokens": 5, "messages": []}).to_string();
    let mark = |i: usize| {
        sa.posts()[i]
            .headers
            .get("x-inference-peer-origin")
            .map(|v| v.to_str().unwrap().to_string())
    };
    // Peer caller, loopback provider-key provider: marked.
    let (s, v) = post_with(
        &off,
        &a.url,
        "/v1/messages",
        &[("x-gateway-key", KBA)],
        &msg("codex-ok/gpt-ok"),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(mark(0).as_deref(), Some("1"));
    // Local caller: absent, and an inbound copy is not forwarded.
    let forged = [("x-gateway-key", KEY), ("x-inference-peer-origin", "1")];
    let (s, v) = post_with(
        &on,
        &a.url,
        "/v1/messages",
        &forged,
        &msg("codex-ok/gpt-ok"),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(mark(1), None);
    // Local caller, OAuth passthrough to anthropic: absent.
    let h = [
        ("x-gateway-key", KEY),
        ("authorization", "Bearer t"),
        ("x-inference-peer-origin", "1"),
    ];
    let (s, v) = post_with(&on, &a.url, "/v1/messages", &h, &msg("anthropic/claude-x")).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(mark(2), None);
    assert_eq!(sa.posts().len(), 3);
}
