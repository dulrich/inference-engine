//! The id classifier (R1): declared ids stay local, peer advertisements win only for ids the
//! node does not declare, peer-caller scope, wildcard providers and the peer-origin mark. Paired
//! in-process routers over stub upstreams; fixtures only (gate 6).

mod common;

use common::fed::*;
use common::*;
use serde_json::{json, Value};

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
