//! Utility routes (`/v1/embeddings`, `/v1/rerank`) and the utility declaration: the gateway on
//! 127.0.0.1:0 against an in-process recording stub. Every fixture (config, catalog, utility
//! file) is built here (root gate 6). `Node` stands up one gateway; a test may stand up several.

mod common;

use common::{models, post, start, stub, tmpdir, Node, Spec, Stub, KEY};
use inference_router::{catalog, config, utility};
use serde_json::{json, Value};

fn config_json(stub: &Stub) -> Value {
    let base = format!("http://{}", stub.addr);
    json!({"host": "127.0.0.1", "port": 0, "providers": [
        {"name": "claude-local", "type": "openai_chat_completions", "localLeg": "native-messages",
         "apikey": "local-dummy", "baseurl": format!("{base}/local/v1")},
        {"name": "anthropic", "type": "anthropic", "credential": "caller-oauth-passthrough",
         "baseurl": format!("{base}/anthropic")}
    ]})
}

fn catalog_json() -> String {
    json!({"schema": "model-catalog-v1", "providers": {
        "claude-local": {"models": [{"id": "qwen"}]},
        "anthropic": {"models": [{"id": "claude-x"}]}
    }})
    .to_string()
}

fn utility_json(models: Value) -> String {
    json!({"schema": "model-utility-v1", "providers": {"claude-local": {"models": models}}})
        .to_string()
}

fn default_utility() -> String {
    utility_json(json!([
        {"id": "emb", "kind": "embedding", "maxInputTokens": 512},
        {"id": "rr", "kind": "rerank"}
    ]))
}

async fn node(stub: &Stub, utility_file: Option<&str>, extra_env: &[(&str, &str)]) -> Node {
    let mut spec = Spec::new(config_json(stub), catalog_json());
    spec.utility = utility_file.map(str::to_string);
    for (k, v) in extra_env {
        spec = spec.env(k, v);
    }
    start(spec).await
}

#[tokio::test]
async fn both_kinds_relay_the_body_unchanged_but_the_model() {
    let up = stub().await;
    let n = node(&up, Some(&default_utility()), &[]).await;
    // Raw text: number spelling and an unknown extra field must reach the stub as sent.
    let sent = r#"{"model":"claude-local/emb","input":["alpha beta"],"x_extra":{"keep":1.50},"encoding_format":"float"}"#;
    let (s, v) = post(&n.url, "/v1/embeddings", Some(KEY), sent).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["data"][0]["embedding"], json!([0.25, -1.0]));
    assert_eq!(v["upstream_path"], "/local/v1/embeddings");
    let (s, v) = post(
        &n.url,
        "/v1/rerank",
        Some(KEY),
        r#"{"model":"rr","query":"q","documents":["d1","d2"],"top_n":1}"#,
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["results"][0]["relevance_score"], json!(0.5));
    let seen = up.seen();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].path, "/local/v1/embeddings");
    assert_eq!(
        std::str::from_utf8(&seen[0].raw).unwrap(),
        r#"{"model":"emb","input":["alpha beta"],"x_extra":{"keep":1.50},"encoding_format":"float"}"#
    );
    assert_eq!(seen[1].path, "/local/v1/rerank");
    assert_eq!(
        std::str::from_utf8(&seen[1].raw).unwrap(),
        r#"{"model":"rr","query":"q","documents":["d1","d2"],"top_n":1}"#
    );
    // The local leg's own key, never the caller's gateway key.
    for s in &seen {
        assert_eq!(s.headers["authorization"], "Bearer local-dummy");
        assert!(s.headers.get("x-gateway-key").is_none());
    }
}

#[tokio::test]
async fn wrong_route_unknown_and_unauthenticated_are_refused_without_upstream_calls() {
    let up = stub().await;
    let n = node(&up, Some(&default_utility()), &[]).await;
    let cases = [
        (
            "/v1/chat/completions",
            json!({"model": "emb", "messages": []}),
            400,
            "wrong_route",
        ),
        (
            "/v1/chat/completions",
            json!({"model": "claude-local/rr", "messages": []}),
            400,
            "wrong_route",
        ),
        (
            "/v1/messages",
            json!({"model": "claude-local/emb", "max_tokens": 1, "messages": []}),
            400,
            "wrong_route",
        ),
        (
            "/v1/messages/count_tokens",
            json!({"model": "rr", "messages": []}),
            400,
            "wrong_route",
        ),
        (
            "/v1/embeddings",
            json!({"model": "qwen", "input": "x"}),
            400,
            "wrong_route",
        ),
        (
            "/v1/rerank",
            json!({"model": "claude-local/qwen", "query": "q", "documents": []}),
            400,
            "wrong_route",
        ),
        (
            "/v1/rerank",
            json!({"model": "emb", "query": "q", "documents": []}),
            400,
            "wrong_route",
        ),
        (
            "/v1/embeddings",
            json!({"model": "claude-local/rr", "input": "x"}),
            400,
            "wrong_route",
        ),
        (
            "/v1/embeddings",
            json!({"model": "nope", "input": "x"}),
            404,
            "model_not_found",
        ),
        ("/v1/rerank", json!({"query": "q"}), 404, "model_not_found"),
    ];
    for (path, body, status, code) in cases {
        let (s, v) = post(&n.url, path, Some(KEY), &body.to_string()).await;
        assert_eq!(
            (s, v["error"]["code"].as_str()),
            (status, Some(code)),
            "{path} {body}: {v}"
        );
    }
    let (s, v) = post(
        &n.url,
        "/v1/embeddings",
        None,
        r#"{"model":"emb","input":"x"}"#,
    )
    .await;
    assert_eq!(s, 401);
    assert_eq!(
        v["error"]["message"],
        "Missing auth token header: x-gateway-key"
    );
    let (s, v) = post(&n.url, "/v1/rerank", Some("wrong"), r#"{"model":"rr"}"#).await;
    assert_eq!(s, 401, "{v}");
    assert!(up.seen().is_empty(), "{:?}", up.seen());
}

#[tokio::test]
async fn models_lists_utility_ids_with_their_limit_after_the_catalog() {
    let up = stub().await;
    let with = node(&up, Some(&default_utility()), &[]).await;
    let without = node(&up, None, &[]).await;
    let (a, b) = (models(&with.url).await, models(&without.url).await);
    let ids = |v: &Value| -> Vec<String> {
        v["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(ids(&b), ["claude-local/qwen", "anthropic/claude-x"]);
    assert_eq!(
        ids(&a),
        [
            "claude-local/qwen",
            "anthropic/claude-x",
            "claude-local/emb",
            "claude-local/rr"
        ]
    );
    // Existing entries are byte-identical; utility entries carry a declared limit only.
    assert_eq!(a["data"][0], b["data"][0]);
    assert_eq!(
        a["data"][2],
        json!({"id": "claude-local/emb", "object": "model", "created": 0, "owned_by": "claude-local", "max_input_tokens": 512, "kind": "embedding"})
    );
    assert!(a["data"][3].get("max_input_tokens").is_none());
    assert_eq!(a["data"][3]["kind"], "rerank");
    // A catalog (chat) entry carries no kind and, without `nodeName`, no node.
    assert!(a["data"][0].get("kind").is_none() && a["data"][0].get("node").is_none());
}

#[tokio::test]
async fn no_utility_file_behaves_as_before() {
    let up = stub().await;
    let n = node(&up, None, &[]).await;
    assert!(n.holder.snapshot().utility.entries.is_empty());
    let (s, v) = post(
        &n.url,
        "/v1/embeddings",
        Some(KEY),
        r#"{"model":"emb","input":"x"}"#,
    )
    .await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (404, Some("model_not_found"))
    );
    assert!(up.seen().is_empty());
    // A configured but missing utility file is fatal at startup, as a missing catalog is.
    let dir = tmpdir("missing");
    std::fs::write(dir.join("catalog.json"), catalog_json()).unwrap();
    let get = |k: &str| (k == "AUTH_STATIC_API_KEYS").then(|| KEY.to_string());
    let settings = config::from_json(&config_json(&up), &get).unwrap();
    let e = catalog::Holder::load(
        settings.providers.clone(),
        Default::default(),
        catalog::Sources {
            catalog: dir.join("catalog.json"),
            utility: Some(dir.join("utility.json")),
            policy: None,
            codex_models: None,
        },
    )
    .err()
    .unwrap();
    assert!(e.contains("read utility"), "{e}");
    assert!(utility::path_from_env(&|_: &str| None).is_none());
}

#[tokio::test]
async fn utility_reload_swaps_good_and_keeps_last_good_on_bad() {
    let up = stub().await;
    let n = node(&up, Some(&default_utility()), &[]).await;
    let path = n.dir.join("utility.json");
    let ids = |h: &catalog::Holder| -> Vec<String> {
        h.snapshot()
            .utility
            .entries
            .iter()
            .map(|(_, e)| e.id.clone())
            .collect()
    };
    assert_eq!(ids(&n.holder), ["emb", "rr"]);
    let rev = n.holder.snapshot().revision.clone();
    std::fs::write(
        &path,
        utility_json(json!([{"id": "emb2", "kind": "embedding"}])),
    )
    .unwrap();
    n.holder.poll_once();
    assert_eq!(ids(&n.holder), ["emb2"]);
    assert_eq!(n.holder.error(), None);
    // The catalog revision is the catalog file's alone.
    assert_eq!(n.holder.snapshot().revision, rev);
    std::fs::write(&path, utility_json(json!([{"id": "x", "kind": "chat"}]))).unwrap();
    n.holder.poll_once();
    assert_eq!(ids(&n.holder), ["emb2"]);
    assert!(n.holder.error().unwrap().contains("unknown variant"));
    let (s, v) = post(
        &n.url,
        "/v1/embeddings",
        Some(KEY),
        r#"{"model":"emb2","input":"x"}"#,
    )
    .await;
    assert_eq!(s, 200, "{v}");
    let r = reqwest::get(format!("{}/health", n.url)).await.unwrap();
    let h: Value = serde_json::from_str(&r.text().await.unwrap()).unwrap();
    assert!(
        h["catalogError"].as_str().unwrap().contains("utility"),
        "{h}"
    );
    // A catalog reload keeps the live utility declaration.
    let mut cat: Value = serde_json::from_str(&catalog_json()).unwrap();
    cat["providers"]["anthropic"]["models"] = json!([{"id": "claude-y"}]);
    std::fs::write(n.dir.join("catalog.json"), cat.to_string()).unwrap();
    std::fs::write(&path, default_utility()).unwrap();
    n.holder.poll_once();
    assert_eq!(ids(&n.holder), ["emb", "rr"]);
    assert_ne!(n.holder.snapshot().revision, rev);
    assert_eq!(n.holder.error(), None);
}

/// The catalog + utility pair reloads as one (SR-2): a step that would make the pair invalid
/// keeps the last good pair live, whichever file changed.
#[tokio::test]
async fn pair_reload_is_atomic_and_keeps_the_last_good_pair() {
    let up = stub().await;
    let n = node(&up, Some(&default_utility()), &[]).await;
    let (cpath, upath) = (n.dir.join("catalog.json"), n.dir.join("utility.json"));
    let ids = |h: &catalog::Holder| -> (Vec<String>, Vec<String>) {
        let s = h.snapshot();
        (
            s.providers.iter().flat_map(|p| p.models.clone()).collect(),
            s.utility
                .entries
                .iter()
                .map(|(_, e)| e.id.clone())
                .collect(),
        )
    };
    let health = || async {
        let r = reqwest::get(format!("{}/health", n.url)).await.unwrap();
        serde_json::from_str::<Value>(&r.text().await.unwrap()).unwrap()
    };
    let good = ids(&n.holder);
    let rev = n.holder.snapshot().revision.clone();
    let colliding = json!({"schema": "model-catalog-v1", "providers": {
        "claude-local": {"models": [{"id": "qwen"}, {"id": "emb"}]},
        "anthropic": {"models": [{"id": "claude-x"}]}
    }})
    .to_string();
    // A catalog edit adding a chat id that collides with a live utility id: rejected.
    std::fs::write(&cpath, &colliding).unwrap();
    n.holder.poll_once();
    assert_eq!(ids(&n.holder), good);
    assert_eq!(n.holder.snapshot().revision, rev);
    let h = health().await;
    assert_eq!(h["status"], "ok", "{h}");
    assert_eq!(h["catalogRevision"], json!(rev), "{h}");
    assert!(
        h["catalogError"]
            .as_str()
            .unwrap()
            .contains("already a catalog chat id"),
        "{h}"
    );
    // The same rejected pair is not re-checked; the error stays.
    n.holder.poll_once();
    assert!(n.holder.error().is_some());
    // The pair edited together (utility drops the colliding id): one swap, both live.
    std::fs::write(
        &upath,
        utility_json(json!([{"id": "rr", "kind": "rerank"}])),
    )
    .unwrap();
    n.holder.poll_once();
    assert_eq!(n.holder.error(), None);
    let (chat, util) = ids(&n.holder);
    assert!(chat.contains(&"emb".to_string()), "{chat:?}");
    assert_eq!(util, ["rr"]);
    assert_ne!(n.holder.snapshot().revision, rev);
    let rev2 = n.holder.snapshot().revision.clone();
    // A utility edit valid against the live catalog goes live; the catalog revision is unchanged.
    std::fs::write(
        &upath,
        utility_json(json!([{"id": "rr2", "kind": "rerank"}])),
    )
    .unwrap();
    n.holder.poll_once();
    assert_eq!(n.holder.error(), None);
    assert_eq!(ids(&n.holder).1, ["rr2"]);
    assert_eq!(n.holder.snapshot().revision, rev2);
    // A read error on either file is a rejection; the last good pair stays live.
    let live = ids(&n.holder);
    std::fs::remove_file(&upath).unwrap();
    n.holder.poll_once();
    assert!(n.holder.error().unwrap().contains("read utility"));
    assert_eq!(ids(&n.holder), live);
    std::fs::write(
        &upath,
        utility_json(json!([{"id": "rr2", "kind": "rerank"}])),
    )
    .unwrap();
    let cat_text = std::fs::read(&cpath).unwrap();
    std::fs::remove_file(&cpath).unwrap();
    n.holder.poll_once();
    assert!(n.holder.error().unwrap().contains("read catalog"));
    assert_eq!(ids(&n.holder), live);
    // The files return to the live good pair: the error clears without a swap.
    std::fs::write(&cpath, cat_text).unwrap();
    n.holder.poll_once();
    assert_eq!(n.holder.error(), None);
    assert_eq!(ids(&n.holder), live);
    assert_eq!(health().await["catalogError"], Value::Null);
}

#[tokio::test]
async fn telemetry_records_the_route_without_body_content() {
    let up = stub().await;
    let dir = tmpdir("tel");
    let d = dir.to_str().unwrap().to_string();
    let n = node(
        &up,
        Some(&default_utility()),
        &[
            ("ROUTER_TELEMETRY_ENABLED", "true"),
            ("ROUTER_TELEMETRY_DIR", &d),
        ],
    )
    .await;
    let secret = "zz-private-input-text";
    let body = json!({"model": "emb", "input": [secret]}).to_string();
    assert_eq!(
        post(&n.url, "/v1/embeddings", Some(KEY), &body).await.0,
        200
    );
    let body = json!({"model": "rr", "query": secret, "documents": [secret]}).to_string();
    assert_eq!(post(&n.url, "/v1/rerank", Some(KEY), &body).await.0, 200);
    let mut text = String::new();
    for _ in 0..50 {
        text = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| std::fs::read_to_string(e.ok()?.path()).ok())
            .collect();
        if text.contains("\"/v1/rerank\"") && text.contains("\"/v1/embeddings\"") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(text.contains("\"/v1/embeddings\""), "{text}");
    assert!(text.contains("\"/v1/rerank\""), "{text}");
    assert!(!text.contains(secret), "{text}");
}
