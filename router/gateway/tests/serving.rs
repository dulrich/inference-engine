//! Request-time enforcement (plan `inference-console-serving-views` WP-3): consumer labels,
//! per-principal permission, and eligibility-aware federation. In-process routers over stub
//! upstreams on ephemeral ports (the `tests/federation.rs` pattern), temp lock files only, every
//! catalog and policy built here (gate 6).

mod common;

use common::*;
use inference_router::peers::{PeerModel, Timing};
use inference_router::utility::UtilityKind;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const KAB: &str = "serving-peer-a-to-b";
const KBA: &str = "serving-peer-b-to-a";
const LAPTOP: &str = "serving-laptop-peer-key";

fn fast() -> Timing {
    Timing {
        poll_interval: Duration::from_millis(100),
        poll_deadline: Duration::from_millis(300),
        stale_after: Duration::from_millis(800),
        preconnect_budget: Duration::from_secs(9),
    }
}

async fn wait_for<F: std::future::Future<Output = bool>>(what: &str, mut f: impl FnMut() -> F) {
    let t0 = Instant::now();
    while !f().await {
        assert!(t0.elapsed() < Duration::from_secs(8), "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn peer(name: &str, url: &str, out_env: &str, in_env: &str) -> Value {
    json!({"name": name, "baseurl": url, "outboundKeyEnv": out_env, "inboundKeyEnv": in_env})
}

/// A tower-like node: its local llama provider, the hosted OAuth passthrough and a codex-like
/// provider.
fn tower(stub: &str, peers: Value) -> Value {
    json!({"host": "127.0.0.1", "port": 0, "nodeName": "tower", "peers": peers, "providers": [
        {"name": "claude-local", "type": "openai_chat_completions", "localLeg": "native-messages",
         "apikey": "local-dummy", "baseurl": format!("{stub}/local/v1")},
        {"name": "anthropic", "type": "anthropic", "credential": "caller-oauth-passthrough",
         "baseurl": format!("{stub}/anthropic")},
        {"name": "codex-x", "type": "anthropic", "apikey": "cx", "baseurl": format!("{stub}/codex-x")}
    ]})
}

fn tower_catalog() -> String {
    json!({"schema": "model-catalog-v1", "providers": {
        "claude-local": {"models": [
            {"id": "qwen", "effortKwargs": {
                "low": {"reasoning_effort": "low"}, "high": {"reasoning_effort": "high"}}},
            {"id": "shared"}]},
        "anthropic": {"models": [{"id": "claude-x"}]},
        "codex-x": {"models": [{"id": "gpt-x"}]}
    }})
    .to_string()
}

fn host-c(stub: &str, peers: Value) -> Value {
    json!({"host": "127.0.0.1", "port": 0, "nodeName": "host-c", "peers": peers, "providers": [
        {"name": "claude-local", "type": "openai_chat_completions", "localLeg": "native-messages",
         "apikey": "local-dummy", "baseurl": format!("{stub}/local/v1")}
    ]})
}

fn host-c_catalog() -> String {
    json!({"schema": "model-catalog-v1", "providers": {
        "claude-local": {"models": [{"id": "bqwen"}, {"id": "shared"}]}
    }})
    .to_string()
}

fn policy(v: Value) -> String {
    let mut p = json!({"schema": "serving-policy-v1"});
    for (k, x) in v.as_object().unwrap() {
        p[k] = x.clone();
    }
    p.to_string()
}

/// The tower's label policy: `qwen-low` (local, effort low) and a tombstoned `old-l`.
fn label_policy(extra: Value) -> Value {
    let mut v = json!({
        "models": {"qwen-g": {"tower": ["qwen"]}},
        "labels": {
            "qwen-low": {"name": "Qwen · low", "group": "qwen-g", "effort": "low",
                         "targets": [{"node": "tower", "id": "qwen"}]},
            "old-l": {"name": "Old", "group": "qwen-g", "effort": "low", "targets": [], "tombstone": true}
        }
    });
    for (k, x) in extra.as_object().unwrap() {
        v[k] = x.clone();
    }
    v
}

fn last_post(s: &Stub) -> Seen {
    s.posts().pop().expect("a POST")
}

fn msg(model: &str) -> String {
    json!({"model": model, "max_tokens": 5, "messages": []}).to_string()
}

fn entry<'a>(list: &'a Value, id: &str) -> Option<&'a Value> {
    list["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["id"] == id)
}

async fn lone_tower(pol: Value) -> (Stub, Node) {
    let s = stub().await;
    let mut spec = Spec::new(tower(&s.url(), json!([])), tower_catalog());
    spec.policy = Some(policy(pol));
    let n = start(spec).await;
    (s, n)
}

#[tokio::test]
async fn a_label_resolves_locally_with_its_effort_authoritative() {
    let (s, a) = lone_tower(label_policy(json!({}))).await;
    let body = json!({"model": "qwen-low", "max_tokens": 5, "messages": [],
        "thinking": {"type": "disabled"}, "output_config": {"effort": "high"},
        "chat_template_kwargs": {"reasoning_effort": "caller", "keep": 1}});
    let (st, v) = post(&a.url, "/v1/messages", Some(KEY), &body.to_string()).await;
    assert_eq!(st, 200, "{v}");
    let p = last_post(&s);
    assert_eq!(p.path, "/local/v1/messages");
    assert_eq!(
        p.body["model"], "qwen",
        "the relayed model is the resolved id"
    );
    // The label's row wins over the derivation (`thinking: disabled`, client effort) and over
    // the caller's kwargs; other caller kwargs are kept, `output_config.effort` stripped.
    assert_eq!(p.body["chat_template_kwargs"]["reasoning_effort"], "low");
    assert_eq!(p.body["chat_template_kwargs"]["keep"], 1);
    assert!(p.body.get("output_config").is_none(), "{}", p.body);
    // Raw-id semantics are unchanged: the client's `thinking: disabled` still wins there.
    let mut raw = body.clone();
    raw["model"] = json!("qwen");
    let (st, _) = post(&a.url, "/v1/messages", Some(KEY), &raw.to_string()).await;
    assert_eq!(st, 200);
    assert_eq!(
        last_post(&s).body["chat_template_kwargs"]["reasoning_effort"],
        "caller"
    );
    // count_tokens resolves chat labels too.
    let (st, v) = post(
        &a.url,
        "/v1/messages/count_tokens",
        Some(KEY),
        &msg("qwen-low"),
    )
    .await;
    assert_eq!(st, 200, "{v}");
    let p = last_post(&s);
    assert_eq!(
        (p.path.as_str(), &p.body["model"]),
        ("/local/v1/messages/count_tokens", &json!("qwen"))
    );
}

#[tokio::test]
async fn label_ids_off_the_label_routes_get_the_unknown_id_answer() {
    let (s, a) = lone_tower(label_policy(json!({}))).await;
    for (path, body) in [
        (
            "/v1/chat/completions",
            json!({"model": "qwen-low", "messages": []}),
        ),
        ("/v1/systemone", json!({"model": "qwen-low"})),
        ("/v1/embeddings", json!({"model": "qwen-low", "input": "x"})),
    ] {
        let (st, v) = post(&a.url, path, Some(KEY), &body.to_string()).await;
        let mut never = body.clone();
        never["model"] = json!("zz-never");
        let (st2, v2) = post(&a.url, path, Some(KEY), &never.to_string()).await;
        if path != "/v1/embeddings" {
            assert_eq!(st, st2, "{path}: {v} vs {v2}");
        }
        let same = v.to_string().replace("qwen-low", "zz-never");
        if path == "/v1/embeddings" {
            // A chat label on a utility route: its ref's own wrong-route answer.
            assert_eq!(v["error"]["code"], "wrong_route", "{path}");
        } else {
            assert_eq!(same, v2.to_string(), "{path}");
        }
    }
    assert!(s.posts().is_empty());
}

#[tokio::test]
async fn a_tombstoned_label_is_a_typed_404_and_labels_are_listed_additively() {
    let (_s, a) = lone_tower(label_policy(json!({}))).await;
    let (st, v) = post(&a.url, "/v1/messages", Some(KEY), &msg("old-l")).await;
    assert_eq!(st, 404, "{v}");
    assert_eq!(v["error"]["code"], "label_tombstoned");
    let list = models(&a.url).await;
    let l = entry(&list, "qwen-low").expect("the label is listed");
    assert_eq!((&l["label"], &l["effort"]), (&json!(true), &json!("low")));
    assert!(entry(&list, "old-l").is_none());
    // Raw ids keep their shape (no label fields).
    let raw = entry(&list, "claude-local/qwen").unwrap();
    assert!(raw.get("label").is_none());
    let ids = ids(&list);
    assert_eq!(ids.last().map(String::as_str), Some("qwen-low"));
}

#[tokio::test]
async fn an_allow_row_narrows_requests_and_the_listing() {
    let pol = label_policy(json!({"allow": {"tower": {"local": ["qwen-low", "claude-x"]}}}));
    let (s, a) = lone_tower(pol).await;
    let (st, v) = post(&a.url, "/v1/messages", Some(KEY), &msg("qwen")).await;
    assert_eq!(
        (st, &v["error"]["code"]),
        (403, &json!("policy_scope")),
        "{v}"
    );
    let (st, _) = post(&a.url, "/v1/messages", Some(KEY), &msg("qwen-low")).await;
    assert_eq!(st, 200);
    // An unknown id keeps its unknown-id answer under an allow row.
    let (st, v) = post(&a.url, "/v1/messages", Some(KEY), &msg("zz-never")).await;
    assert_eq!(st, 400, "{v}");
    assert_ne!(v["error"]["code"], "policy_scope");
    let h = [
        ("x-gateway-key", KEY),
        ("authorization", "Bearer oauth-tok"),
    ];
    let (st, _) = post_with(
        &reqwest::Client::new(),
        &a.url,
        "/v1/messages",
        &h,
        &msg("claude-x"),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(last_post(&s).path, "/anthropic/v1/messages");
    assert_eq!(
        ids(&models(&a.url).await),
        vec!["anthropic/claude-x".to_string(), "qwen-low".to_string()]
    );
}

/// The allow check decides on the (provider, model) pair routing resolves: bare, provider-
/// qualified (case-folded prefix), slash-bearing bare and ambiguous ids.
#[tokio::test]
async fn an_allow_entry_names_the_resolved_provider_and_model() {
    let s = stub().await;
    let u = s.url();
    let cfg = json!({"host": "127.0.0.1", "port": 0, "nodeName": "tower", "peers": [], "providers": [
        {"name": "alpha", "type": "anthropic", "apikey": "a", "baseurl": format!("{u}/alpha")},
        {"name": "beta", "type": "anthropic", "apikey": "b", "baseurl": format!("{u}/beta")}]});
    let cat = json!({"schema": "model-catalog-v1", "providers": {
        "alpha": {"models": [{"id": "m"}, {"id": "qwen/qwen3.8-flash"}]},
        "beta": {"models": [{"id": "m"}, {"id": "qwen3.8-flash"}]}}})
    .to_string();
    let run = |allow: Value, cases: Vec<(&'static str, u16)>| {
        let (cfg, cat) = (cfg.clone(), cat.clone());
        async move {
            let mut spec = Spec::new(cfg, cat);
            spec.policy = Some(policy(json!({"allow": {"tower": {"local": allow}}})));
            let a = start(spec).await;
            for (id, want) in cases {
                let (st, v) = post(&a.url, "/v1/messages", Some(KEY), &msg(id)).await;
                assert_eq!(st, want, "{id}: {v}");
            }
        }
    };
    // A case-folded provider prefix admits that provider's id, bare or qualified; another
    // provider's id and a slash-bearing id by its tail (here another provider's id) are not.
    run(
        json!(["ALPHA/m", "qwen3.8-flash"]),
        vec![
            ("alpha/m", 200),
            ("m", 200),
            ("beta/m", 403),
            ("qwen/qwen3.8-flash", 403),
        ],
    )
    .await;
    // Ambiguous `m` resolves to `alpha` (first default route), so `beta/m` does not admit it; a
    // slash-bearing bare id matches whole or under its provider's prefix.
    run(
        json!(["beta/m", "qwen/qwen3.8-flash"]),
        vec![
            ("m", 403),
            ("BETA/m", 200),
            ("qwen/qwen3.8-flash", 200),
            ("alpha/qwen/qwen3.8-flash", 200),
        ],
    )
    .await;
}

#[tokio::test]
async fn a_named_client_is_its_ceiling_and_its_allow_row() {
    let s = stub().await;
    let mut cfg = tower(&s.url(), json!([]));
    cfg["clients"] = json!([{"name": "owui", "keyEnv": "OWUI_KEY", "listeners": ["loopback"],
                              "allowProviders": ["claude-local"]}]);
    let mut spec = Spec::new(cfg, tower_catalog()).env("OWUI_KEY", "owui-k");
    spec.policy = Some(policy(label_policy(
        json!({"allow": {"tower": {"owui": ["shared", "gpt-x"]}}}),
    )));
    let a = start(spec).await;
    // In the allow row and in the ceiling: served.
    let (st, _) = post(
        &a.url,
        "/v1/messages",
        Some("owui-k"),
        &msg("claude-local/shared"),
    )
    .await;
    assert_eq!(st, 200);
    // In the ceiling, not in the row: the policy refusal.
    let (st, v) = post(
        &a.url,
        "/v1/messages",
        Some("owui-k"),
        &msg("claude-local/qwen"),
    )
    .await;
    assert_eq!(
        (st, &v["error"]["code"]),
        (403, &json!("policy_scope")),
        "{v}"
    );
    // In the row, outside the ceiling: the policy never widens it.
    let (st, v) = post(
        &a.url,
        "/v1/messages",
        Some("owui-k"),
        &msg("codex-x/gpt-x"),
    )
    .await;
    assert_eq!(
        (st, &v["error"]["code"]),
        (403, &json!("client_scope")),
        "{v}"
    );
    let (_, list) = models_with(&reqwest::Client::new(), &a.url, "owui-k").await;
    assert_eq!(ids(&list), vec!["claude-local/shared".to_string()]);
}

/// Tower `a` and host-c `b` peered both ways, each with its own policy.
async fn pair(a_pol: Value, b_pol: Value, timing: Timing) -> (Stub, Stub, Node, Node) {
    pair_utility(a_pol, b_pol, timing, None, None).await
}

/// `pair` with a `model-utility-v1` file per node (each `None` = no utility declarations).
async fn pair_utility(
    a_pol: Value,
    b_pol: Value,
    timing: Timing,
    a_util: Option<String>,
    b_util: Option<String>,
) -> (Stub, Stub, Node, Node) {
    let (sa, sb) = (stub().await, stub().await);
    let (la, a_url) = prebind();
    let (lb, b_url) = prebind();
    let mut bs = Spec::new(
        host-c(
            &sb.url(),
            json!([peer("tower", &a_url, "B_TO_A", "A_TO_B")]),
        ),
        host-c_catalog(),
    )
    .env("A_TO_B", KAB)
    .env("B_TO_A", KBA);
    bs.utility = b_util;
    bs.policy = Some(policy(b_pol));
    (bs.seams, bs.timing, bs.listener) = (seams(), Some(fast()), Some(lb));
    let b = start(bs).await;
    let mut as_ = Spec::new(
        tower(
            &sa.url(),
            json!([peer("host-c", &b_url, "A_TO_B", "B_TO_A")]),
        ),
        tower_catalog(),
    )
    .env("A_TO_B", KAB)
    .env("B_TO_A", KBA);
    as_.utility = a_util;
    as_.policy = Some(policy(a_pol));
    (as_.seams, as_.timing, as_.listener) = (seams(), Some(timing), Some(la));
    let a = start(as_).await;
    let st = a.state.clone();
    wait_for("a learns b's ids and view", || {
        let st = st.clone();
        async move {
            !st.peers.advertisers("bqwen", None).is_empty()
                && st.peers.views()[0].state.name() == "ok"
        }
    })
    .await;
    (sa, sb, a, b)
}

#[tokio::test]
async fn an_ineligible_local_target_falls_to_a_peer_else_the_typed_503() {
    let (sa, sb, a, b) = pair(
        json!({"enablement": {"tower": {"shared": false, "qwen": false}}}),
        json!({"enablement": {"host-c": {"bqwen": false}}}),
        fast(),
    )
    .await;
    // Declared here but disabled, advertised by the peer: served there.
    let (st, v) = post(&a.url, "/v1/messages", Some(KEY), &msg("shared")).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(last_post(&sb).body["model"], "shared");
    // Declared here, disabled, no peer: the typed 503 with the local reason.
    let (st, v) = post(&a.url, "/v1/messages", Some(KEY), &msg("qwen")).await;
    assert_eq!(st, 503, "{v}");
    assert_eq!(v["error"]["code"], "target_unavailable");
    assert_eq!(v["error"]["reason"], "disabled");
    assert!(sa.posts().is_empty(), "never sent to a disabled target");
    // Peer-only and disabled on its peer: the peer's fresh view is advisory, so `a` skips it
    // and answers the typed 503 (never the unknown-id 404/400).
    let before = sb.posts().len();
    let (st, v) = post(&a.url, "/v1/messages", Some(KEY), &msg("bqwen")).await;
    assert_eq!(
        (st, &v["error"]["reason"]),
        (503, &json!("disabled")),
        "{v}"
    );
    assert_eq!(sb.posts().len(), before);
    // The peer enforces its own targets (an old→new caller sends a peer-key request): 503.
    let h = [("x-gateway-key", KAB)];
    let (st, v) = post_with(&off_client(), &b.url, "/v1/messages", &h, &msg("bqwen")).await;
    assert_eq!(
        (st, &v["error"]["code"]),
        (503, &json!("target_unavailable")),
        "{v}"
    );
    // Peer advertisement stays declaration-based: the disabled id is still listed to peers.
    let (_, list) = models_with(&off_client(), &b.url, KAB).await;
    assert!(ids(&list).contains(&"claude-local/bqwen".to_string()));
    // M4: the hosted passthrough is not observed; enabled, it forwards exactly as today.
    let h = [
        ("x-gateway-key", KEY),
        ("authorization", "Bearer oauth-tok"),
    ];
    let (st, _) = post_with(
        &reqwest::Client::new(),
        &a.url,
        "/v1/messages",
        &h,
        &msg("claude-x"),
    )
    .await;
    assert_eq!(st, 200);
    let p = last_post(&sa);
    assert_eq!(p.path, "/anthropic/v1/messages");
    assert_eq!(p.header("authorization"), Some("Bearer oauth-tok"));
}

fn utility_file(models: Value) -> String {
    json!({"schema": "model-utility-v1", "providers": {"claude-local": {"models": models}}})
        .to_string()
}

#[tokio::test]
async fn a_disabled_utility_id_falls_to_the_advertising_peer_else_the_typed_503() {
    // Tower declares four ungrouped utility ids and disables each under one enablement key:
    // the Console's provider-qualified spelling for the embedding ids, the bare id for the
    // rerank ids. The peer node `b` declares (and serves) only the two `peer-*` ids.
    let (sa, sb, a, _b) = pair_utility(
        json!({"enablement": {"tower": {
            "claude-local/peer-emb": false, "peer-rr": false,
            "claude-local/solo-emb": false, "solo-rr": false}}}),
        json!({}),
        fast(),
        Some(utility_file(json!([
            {"id": "peer-emb", "kind": "embedding"}, {"id": "peer-rr", "kind": "rerank"},
            {"id": "solo-emb", "kind": "embedding"}, {"id": "solo-rr", "kind": "rerank"}]))),
        Some(utility_file(json!([
            {"id": "peer-emb", "kind": "embedding"}, {"id": "peer-rr", "kind": "rerank"}]))),
    )
    .await;
    let st = a.state.clone();
    wait_for("a learns b's utility ids", || {
        let st = st.clone();
        async move {
            !st.peers
                .advertisers("peer-emb", Some(UtilityKind::Embedding))
                .is_empty()
        }
    })
    .await;
    // Disabled here, advertised by the peer: served there, never by the local target.
    let emb = json!({"model": "claude-local/peer-emb", "input": "x"}).to_string();
    let (s, v) = post(&a.url, "/v1/embeddings", Some(KEY), &emb).await;
    assert_eq!(s, 200, "{v}");
    let p = last_post(&sb);
    assert_eq!(
        (p.path.as_str(), &p.body["model"]),
        ("/local/v1/embeddings", &json!("peer-emb"))
    );
    let rr = json!({"model": "peer-rr", "query": "q", "documents": ["d"]}).to_string();
    let (s, v) = post(&a.url, "/v1/rerank", Some(KEY), &rr).await;
    assert_eq!(s, 200, "{v}");
    let p = last_post(&sb);
    assert_eq!(
        (p.path.as_str(), &p.body["model"]),
        ("/local/v1/rerank", &json!("peer-rr"))
    );
    // Disabled here, no advertising peer: the typed 503, nothing sent anywhere.
    let before = sb.posts().len();
    for (path, body) in [
        (
            "/v1/embeddings",
            json!({"model": "claude-local/solo-emb", "input": "x"}),
        ),
        (
            "/v1/rerank",
            json!({"model": "solo-rr", "query": "q", "documents": ["d"]}),
        ),
    ] {
        let (s, v) = post(&a.url, path, Some(KEY), &body.to_string()).await;
        assert_eq!(s, 503, "{path}: {v}");
        assert_eq!(v["error"]["code"], "target_unavailable", "{path}: {v}");
        assert_eq!(v["error"]["reason"], "disabled", "{path}: {v}");
    }
    assert_eq!(sb.posts().len(), before);
    assert!(
        sa.posts().is_empty(),
        "never sent to a disabled local target"
    );
}

#[tokio::test]
async fn a_stale_view_is_tried_and_expired_feeds_keep_known_ids_503() {
    let timing = Timing {
        poll_interval: Duration::from_secs(60),
        poll_deadline: Duration::from_millis(300),
        stale_after: Duration::from_millis(400),
        preconnect_budget: Duration::from_secs(9),
    };
    let (_sa, sb, a, _b) = pair(
        json!({}),
        json!({"enablement": {"host-c": {"bqwen": false}}}),
        timing,
    )
    .await;
    tokio::time::sleep(Duration::from_millis(450)).await;
    // Fresh discovery, stale view: the peer is tried, and its own 503 is returned.
    let ad = vec![PeerModel {
        id: "claude-local/bqwen".into(),
        kind: None,
        max_input_tokens: None,
    }];
    a.state.peers.record(0, Some(ad));
    assert_eq!(a.state.peers.views()[0].state.name(), "stale");
    let (st, v) = post(&a.url, "/v1/messages", Some(KEY), &msg("bqwen")).await;
    assert_eq!(
        (st, &v["error"]["reason"]),
        (503, &json!("disabled")),
        "{v}"
    );
    assert!(sb.posts().is_empty(), "the peer refused before its backend");
    // Both feeds expire (B2): a last-known id is 503 host-unreachable, a never-seen id keeps
    // the route's unknown-id answer.
    tokio::time::sleep(Duration::from_millis(450)).await;
    assert!(a.state.peers.advertisers("bqwen", None).is_empty());
    let (st, v) = post(&a.url, "/v1/messages", Some(KEY), &msg("bqwen")).await;
    assert_eq!(st, 503, "{v}");
    assert_eq!(v["error"]["code"], "target_unavailable");
    assert_eq!(v["error"]["reason"], "host-unreachable");
    let (st, v) = post(&a.url, "/v1/messages", Some(KEY), &msg("zz-never")).await;
    assert_eq!(st, 400, "{v}");
    assert_ne!(v["error"]["code"], "target_unavailable");
}

#[tokio::test]
async fn an_old_peer_without_a_node_view_is_still_tried() {
    let mut script = Script::new();
    script.insert("/v1/serving/node", (404, "application/json", "{}"));
    script.insert(
        "/v1/models",
        (
            200,
            "application/json",
            r#"{"data":[{"id":"claude-local/oldm"}]}"#,
        ),
    );
    script.insert("/v1/messages", (200, "application/json", r#"{"old":true}"#));
    let old = scripted(script).await;
    let s = stub().await;
    let mut spec = Spec::new(
        tower(
            &s.url(),
            json!([peer("old", &old.url(), "A_TO_O", "O_TO_A")]),
        ),
        tower_catalog(),
    )
    .env("A_TO_O", "a-to-old")
    .env("O_TO_A", "old-to-a");
    spec.policy = Some(policy(json!({})));
    (spec.seams, spec.timing) = (seams(), Some(fast()));
    let a = start(spec).await;
    let st = a.state.clone();
    wait_for("the old peer is status-unsupported", || {
        let st = st.clone();
        async move {
            st.peers.views()[0].state.name() == "status-unsupported"
                && !st.peers.advertisers("oldm", None).is_empty()
        }
    })
    .await;
    let (code, v) = post(&a.url, "/v1/messages", Some(KEY), &msg("oldm")).await;
    assert_eq!((code, &v["old"]), (200, &json!(true)), "{v}");
    let p = last_post(&old);
    assert_eq!(p.path, "/v1/messages");
    assert_eq!(p.header("x-gateway-key"), Some("a-to-old"));
}

#[tokio::test]
async fn a_lock_taken_between_ticks_blocks_the_llama_tier_and_falls_to_a_peer() {
    use std::os::fd::AsRawFd;
    let mut script = Script::new();
    script.insert(
        "/running",
        (
            200,
            "application/json",
            include_str!("../../test/fixtures/fleet-status-v1/llama-swap/running-empty.json"),
        ),
    );
    script.insert(
        "/v1/models",
        (
            200,
            "application/json",
            include_str!("../../test/fixtures/fleet-status-v1/llama-swap/models.json"),
        ),
    );
    let sa = scripted(script).await;
    let sb = stub().await;
    let dir = tmpdir("serving-lock");
    let lock = dir.join("cron.lock");
    std::fs::write(&lock, "").unwrap();
    let (lb, b_url) = prebind();
    let mut bs = Spec::new(
        host-c(
            &sb.url(),
            json!([peer("tower", "http://127.0.0.1:9", "B_TO_A", "A_TO_B")]),
        ),
        host-c_catalog(),
    )
    .env("A_TO_B", KAB)
    .env("B_TO_A", KBA);
    (bs.seams, bs.timing, bs.listener) = (seams(), Some(fast()), Some(lb));
    let _b = start(bs).await;
    let mut spec = Spec::new(
        tower(
            &sa.url(),
            json!([peer("host-c", &b_url, "A_TO_B", "B_TO_A")]),
        ),
        tower_catalog(),
    )
    .env("A_TO_B", KAB)
    .env("B_TO_A", KBA)
    .env("INFERENCE_ROUTER_OBSERVE_LLAMA_URL", &sa.url())
    .env("INFERENCE_ROUTER_EXCLUSIVE_LOCK", lock.to_str().unwrap())
    .env("INFERENCE_ROUTER_OBSERVE_INTERVAL_MS", "100");
    (spec.seams, spec.timing) = (seams(), Some(fast()));
    let a = start(spec).await;
    let st = a.state.clone();
    wait_for("an unlocked observation and b's ids", || {
        let st = st.clone();
        async move {
            let held = st
                .observer
                .latest()
                .and_then(|o| o.lock.as_ref().and_then(|l| l.held));
            held == Some(false) && !st.peers.advertisers("shared", None).is_empty()
        }
    })
    .await;
    let (code, v) = post(&a.url, "/v1/messages", Some(KEY), &msg("qwen")).await;
    assert_eq!(code, 200, "{v}");
    let holder = std::fs::File::open(&lock).unwrap();
    // SAFETY: a valid fd owned by `holder`.
    assert_eq!(
        unsafe { libc::flock(holder.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    let st = a.state.clone();
    wait_for("the next tick sees the lock", || {
        let st = st.clone();
        async move {
            st.observer
                .latest()
                .and_then(|o| o.lock.as_ref().and_then(|l| l.held))
                == Some(true)
        }
    })
    .await;
    let (code, v) = post(&a.url, "/v1/messages", Some(KEY), &msg("qwen")).await;
    assert_eq!(code, 503, "{v}");
    assert_eq!(v["error"]["reason"], "exclusive-inference");
    let (code, v) = post(&a.url, "/v1/messages", Some(KEY), &msg("shared")).await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(last_post(&sb).body["model"], "shared");
    // Hosted legs are never lock-covered.
    let (code, _) = post(&a.url, "/v1/messages", Some(KEY), &msg("codex-x/gpt-x")).await;
    assert_eq!(code, 200);
    drop(holder);
}

#[tokio::test]
async fn a_local_connect_failure_falls_to_a_peer_advertising_the_id() {
    let sb = stub().await;
    let (lb, b_url) = prebind();
    let mut bs = Spec::new(
        host-c(
            &sb.url(),
            json!([peer("tower", "http://127.0.0.1:9", "B_TO_A", "A_TO_B")]),
        ),
        host-c_catalog(),
    )
    .env("A_TO_B", KAB)
    .env("B_TO_A", KBA);
    (bs.seams, bs.timing, bs.listener) = (seams(), Some(fast()), Some(lb));
    let _b = start(bs).await;
    // The tower's llama tier is down (nothing listens on its baseurl).
    let (dead, dead_url) = prebind();
    drop(dead);
    let mut spec = Spec::new(
        tower(
            &dead_url,
            json!([peer("host-c", &b_url, "A_TO_B", "B_TO_A")]),
        ),
        tower_catalog(),
    )
    .env("A_TO_B", KAB)
    .env("B_TO_A", KBA);
    (spec.seams, spec.timing) = (seams(), Some(fast()));
    let a = start(spec).await;
    let st = a.state.clone();
    wait_for("a learns b's ids", || {
        let st = st.clone();
        async move { !st.peers.advertisers("shared", None).is_empty() }
    })
    .await;
    let (code, v) = post(&a.url, "/v1/messages", Some(KEY), &msg("shared")).await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(last_post(&sb).body["model"], "shared");
    // An id no peer advertises keeps today's connect-failure envelope.
    let (code, v) = post(&a.url, "/v1/messages", Some(KEY), &msg("qwen")).await;
    assert_ne!(code, 200, "{v}");
    assert_eq!(v["error"]["message"], "All target providers failed.");
    assert_eq!(v["error"]["attempts"][0]["stage"], "upstream_connect");
}

#[tokio::test]
async fn a_laptop_resolves_chat_and_utility_labels_through_its_chain() {
    let mut script = Script::new();
    script.insert(
        "/v1/serving/node",
        (
            200,
            "application/json",
            r#"{"schema":"node-status-v1","node":"tower","targets":[]}"#,
        ),
    );
    script.insert(
        "/v1/embeddings",
        (
            503,
            "application/json",
            r#"{"error":{"message":"held","type":"api_error","code":"target_unavailable","reason":"exclusive-inference"}}"#,
        ),
    );
    script.insert(
        "/v1/messages",
        (200, "application/json", r#"{"tower":true}"#),
    );
    let t = scripted(script).await;
    let cfg = json!({"host": "127.0.0.1", "port": 0, "nodeName": "laptop", "providers": [
        {"name": "claude-local", "type": "anthropic", "credential": "upstream-gateway",
         "apiKeyEnv": "LAPTOP_PEER", "baseurl": t.url()}
    ]});
    let cat = json!({"schema": "model-catalog-v1", "providers": {
        "claude-local": {"models": [{"id": "qwen"}]}}})
    .to_string();
    let mut spec = Spec::new(cfg, cat).env("LAPTOP_PEER", LAPTOP);
    spec.policy = Some(policy(json!({
        "models": {"qwen-g": {"tower": ["qwen"]}, "bge": {"tower": ["claude-local/emb"]}},
        "labels": {
            "qwen-ws-low": {"name": "Qwen · workstation", "group": "qwen-g", "effort": "low",
                            "targets": [{"node": "tower", "id": "qwen"}]},
            "bge-ws": {"name": "BGE-M3 · workstation", "group": "bge", "effort": null,
                       "targets": [{"node": "tower", "id": "claude-local/emb"}]}
        }
    })));
    spec.timing = Some(fast());
    let laptop = start(spec).await;
    let st = laptop.state.clone();
    wait_for("the chain's destination node is learned", || {
        let st = st.clone();
        async move { st.chains.destination(0).as_deref() == Some("tower") }
    })
    .await;
    let probe = t
        .seen()
        .into_iter()
        .find(|s| s.path == "/v1/serving/node")
        .unwrap();
    assert_eq!(probe.header("x-gateway-key"), Some(LAPTOP));
    // M2: a utility label through the chain is dispatched on the same route, peer key, and
    // the tower's 503 is returned to the caller.
    let (code, v) = post(
        &laptop.url,
        "/v1/embeddings",
        Some(KEY),
        r#"{"model":"bge-ws","input":"x"}"#,
    )
    .await;
    assert_eq!(code, 503, "{v}");
    assert_eq!(v["error"]["reason"], "exclusive-inference");
    let p = last_post(&t);
    assert_eq!(p.path, "/v1/embeddings");
    assert_eq!(p.header("x-gateway-key"), Some(LAPTOP));
    assert_eq!(p.body["model"], "claude-local/emb");
    // A chained chat ref: the Messages relay, the resolved id, the label's effort.
    let body = json!({"model": "qwen-ws-low", "max_tokens": 5, "messages": [],
                      "output_config": {"effort": "max"}});
    let (code, v) = post(&laptop.url, "/v1/messages", Some(KEY), &body.to_string()).await;
    assert_eq!((code, &v["tower"]), (200, &json!(true)), "{v}");
    let p = last_post(&t);
    assert_eq!(p.path, "/v1/messages");
    assert_eq!(p.header("x-gateway-key"), Some(LAPTOP));
    assert_eq!(p.body["model"], "qwen");
    assert_eq!(p.body["output_config"]["effort"], "low");
}

#[tokio::test]
async fn a_label_falls_through_its_refs_on_a_connect_failure() {
    let s = stub().await;
    let (dead, dead_url) = prebind();
    drop(dead);
    // Two local targets of one group: the first one's backend is down.
    let cfg = json!({"host": "127.0.0.1", "port": 0, "nodeName": "tower", "providers": [
        {"name": "claude-local", "type": "openai_chat_completions", "localLeg": "native-messages",
         "apikey": "local-dummy", "baseurl": format!("{dead_url}/local/v1")},
        {"name": "codex-x", "type": "anthropic", "apikey": "cx", "baseurl": format!("{}/codex-x", s.url())}
    ]});
    let cat = json!({"schema": "model-catalog-v1", "providers": {
        "claude-local": {"models": [{"id": "qwen", "effortKwargs": {"high": {"t": "h"}}}]},
        "codex-x": {"models": [{"id": "gpt-x"}]}}})
    .to_string();
    let mut spec = Spec::new(cfg, cat);
    spec.policy = Some(policy(json!({
        "models": {"g": {"tower": ["qwen", "codex-x/gpt-x"]}},
        "labels": {"g-high": {"name": "G", "group": "g", "effort": "high", "targets": [
            {"node": "tower", "id": "qwen"}, {"node": "tower", "id": "codex-x/gpt-x"}]}}
    })));
    let a = start(spec).await;
    let (code, v) = post(&a.url, "/v1/messages", Some(KEY), &msg("g-high")).await;
    assert_eq!(code, 200, "{v}");
    let p = last_post(&s);
    assert_eq!(p.path, "/codex-x/v1/messages");
    assert_eq!(p.body["model"], "gpt-x");
    assert_eq!(p.body["output_config"]["effort"], "high");
}

#[tokio::test]
async fn a_label_skips_a_disabled_ref() {
    let (s, a) = lone_tower(json!({
        "models": {"qwen-g": {"tower": ["qwen"]}, "shared-g": {"tower": ["shared"]}},
        "enablement": {"tower": {"qwen-g": false}},
        "labels": {"q": {"name": "Q", "group": "qwen-g", "effort": "low",
                         "targets": [{"node": "tower", "id": "qwen"}]}}
    }))
    .await;
    let (code, v) = post(&a.url, "/v1/messages", Some(KEY), &msg("q")).await;
    assert_eq!(
        (code, &v["error"]["reason"]),
        (503, &json!("disabled")),
        "{v}"
    );
    assert!(s.posts().is_empty());
}

#[tokio::test]
async fn a_policy_only_reload_moves_local_eligibility_without_a_catalog_change() {
    // The snapshot's target index carries declarations and groups only; a reload that changes
    // just the policy (regrouping `qwen` and disabling the new group) must take effect at once.
    let (s, a) = lone_tower(json!({
        "models": {"qwen-g": {"tower": ["qwen"]}},
        "enablement": {"tower": {"qwen-g": true}}
    }))
    .await;
    let (code, v) = post(&a.url, "/v1/messages", Some(KEY), &msg("qwen")).await;
    assert_ne!(v["error"]["code"], "target_unavailable", "{code} {v}");
    assert_eq!(s.posts().len(), 1);
    let rev = a.holder.snapshot().revision.clone();
    std::fs::write(
        a.dir.join("serving-policy.json"),
        policy(json!({
            "models": {"qwen-moved": {"tower": ["qwen"]}},
            "enablement": {"tower": {"qwen-moved": false}}
        })),
    )
    .unwrap();
    a.holder.poll_once();
    assert_eq!(
        a.holder.snapshot().revision,
        rev,
        "the catalog is unchanged"
    );
    let (code, v) = post(&a.url, "/v1/messages", Some(KEY), &msg("qwen")).await;
    assert_eq!(
        (code, &v["error"]["reason"]),
        (503, &json!("disabled")),
        "{v}"
    );
    assert_eq!(s.posts().len(), 1);
}
