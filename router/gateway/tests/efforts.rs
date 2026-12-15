//! `/v1/models` `efforts` (plan `native-effort-levels` WP-2): local rows from `effortKwargs`,
//! codex rows from the optional codex model file, label rows only where delivery is
//! established, and the peer merge. Fixtures only (gate 6).

mod common;

use common::fed::slow_poll;
use common::*;
use inference_router::effort::Efforts;
use inference_router::peers::PeerModel;
use serde_json::{json, Value};

fn config(stub: &str, peers: Value) -> Value {
    json!({"host": "127.0.0.1", "port": 0, "nodeName": "tower", "peers": peers, "providers": [
        {"name": "claude-local", "type": "openai_chat_completions", "localLeg": "native-messages",
         "apikey": "local-dummy", "baseurl": format!("{stub}/local/v1")},
        {"name": "or-anthropic", "type": "anthropic", "apikey": "ok", "baseurl": format!("{stub}/or")},
        {"name": "codex-x", "type": "anthropic", "apikey": "cx", "baseurl": "http://127.0.0.1:9/codex-x"}
    ]})
}

fn catalog() -> String {
    json!({"schema": "model-catalog-v1", "providers": {
        "claude-local": {"models": [
            {"id": "qwen4", "effortKwargs": {
                "low": {"reasoning_effort": "low"}, "medium": {"reasoning_effort": "low"},
                "high": {"reasoning_effort": "high"}, "xhigh": {"reasoning_effort": "xhigh"},
                "max": {"reasoning_effort": "xhigh"}, "disabled": {"enable_thinking": false}}},
            {"id": "lfm"}]},
        "or-anthropic": {"models": [{"id": "claude-y"}]},
        "codex-x": {"models": [{"id": "gpt-x"}, {"id": "gpt-x-high"}, {"id": "gpt-old"}, {"id": "gpt-old-low"}]}
    }})
    .to_string()
}

fn codex_file(efforts: &[&str]) -> String {
    json!({"schema": "codex-models-v1", "personas": {"codex-x": {
        "models": {"gpt-x": {"displayName": "GPT X", "default": efforts[0], "efforts": efforts}},
        "unlisted": ["gpt-old"]}}})
    .to_string()
}

fn policy() -> String {
    json!({"schema": "serving-policy-v1",
        "models": {"q": {"tower": ["qwen4"]}, "g": {"tower": ["gpt-x", "gpt-old"]}},
        "labels": {
            "q-max": {"name": "Q", "group": "q", "effort": "max", "targets": [{"node": "tower", "id": "qwen4"}]},
            "g-xhigh": {"name": "G", "group": "g", "effort": "xhigh", "targets": [{"node": "tower", "id": "gpt-x"}]},
            "g-max": {"name": "G", "group": "g", "effort": "max", "targets": [{"node": "tower", "id": "gpt-x"}]},
            "o-low": {"name": "O", "group": "g", "effort": "low", "targets": [{"node": "tower", "id": "gpt-old"}]}
        }})
    .to_string()
}

fn entry<'a>(list: &'a Value, id: &str) -> &'a Value {
    list["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["id"] == id)
        .unwrap_or_else(|| panic!("{id} not in {list}"))
}

async fn node(codex: Option<String>, peers: Value) -> (Stub, Node) {
    let s = stub().await;
    let mut spec = Spec::new(config(&s.url(), peers), catalog()).env("OUT", "k-out");
    spec.policy = Some(policy());
    spec.codex_models = codex;
    spec.timing = Some(slow_poll());
    let n = start(spec).await;
    (s, n)
}

#[tokio::test]
async fn efforts_on_local_codex_and_label_rows() {
    let (_s, n) = node(Some(codex_file(&["medium", "high", "xhigh"])), json!([])).await;
    let list = models(&n.url).await;
    assert_eq!(
        entry(&list, "claude-local/qwen4")["efforts"],
        json!({"levels": ["low", "high", "xhigh"], "thinkingOff": true})
    );
    assert_eq!(
        entry(&list, "claude-local/lfm")["efforts"],
        json!({"levels": [], "thinkingOff": false})
    );
    assert_eq!(
        entry(&list, "codex-x/gpt-x")["efforts"],
        json!({"levels": ["medium", "high", "xhigh"], "thinkingOff": false, "default": "medium"})
    );
    assert_eq!(
        entry(&list, "codex-x/gpt-x-high")["efforts"],
        json!({"levels": ["high"], "thinkingOff": false, "effortOf": "codex-x/gpt-x"})
    );
    // Unknown semantics carry no key: an unlisted codex id and a hosted provider.
    assert!(entry(&list, "codex-x/gpt-old").get("efforts").is_none());
    assert!(entry(&list, "or-anthropic/claude-y")
        .get("efforts")
        .is_none());
    // Labels: established (local row, codex set contains the level) vs not.
    assert_eq!(
        entry(&list, "q-max")["efforts"],
        json!({"levels": ["max"], "thinkingOff": false})
    );
    assert_eq!(
        entry(&list, "g-xhigh")["efforts"],
        json!({"levels": ["xhigh"], "thinkingOff": false})
    );
    assert!(entry(&list, "g-max").get("efforts").is_none());
    assert!(entry(&list, "o-low").get("efforts").is_none());
    // The Anthropic list form carries the same object.
    let r = reqwest::Client::new()
        .get(format!("{}/v1/models", n.url))
        .header("x-gateway-key", KEY)
        .header("anthropic-version", "2023-06-01")
        .send()
        .await
        .unwrap();
    let al: Value = serde_json::from_str(&r.text().await.unwrap()).unwrap();
    assert_eq!(entry(&al, "codex-x/gpt-x")["efforts"]["default"], "medium");
}

#[tokio::test]
async fn absent_file_leaves_codex_unknown_and_an_invalid_reload_keeps_the_last_good() {
    let (_s, n) = node(None, json!([])).await;
    let list = models(&n.url).await;
    assert!(entry(&list, "codex-x/gpt-x").get("efforts").is_none());
    assert!(entry(&list, "codex-x/gpt-x-high").get("efforts").is_none());
    assert!(entry(&list, "g-xhigh").get("efforts").is_none());
    assert!(entry(&list, "claude-local/qwen4").get("efforts").is_some());

    let (_s, n) = node(Some(codex_file(&["low", "high"])), json!([])).await;
    let path = n.dir.join("codex-models.json");
    std::fs::write(&path, codex_file(&["high", "low"])).unwrap();
    n.holder.poll_once();
    let err = n.holder.error().expect("a rejection");
    assert!(err.contains("canonical order"), "{err}");
    let list = models(&n.url).await;
    assert_eq!(
        entry(&list, "codex-x/gpt-x")["efforts"]["levels"],
        json!(["low", "high"])
    );
    // A valid edit goes live and clears the error.
    std::fs::write(&path, codex_file(&["medium"])).unwrap();
    n.holder.poll_once();
    assert_eq!(n.holder.error(), None);
    let list = models(&n.url).await;
    assert_eq!(
        entry(&list, "codex-x/gpt-x")["efforts"]["levels"],
        json!(["medium"])
    );
}

#[test]
fn an_invalid_or_missing_file_at_startup_is_fatal() {
    let dir = tmpdir("codex-start");
    std::fs::write(dir.join("catalog.json"), catalog()).unwrap();
    std::fs::write(
        dir.join("codex-models.json"),
        "{\"schema\":\"x\",\"personas\":{}}",
    )
    .unwrap();
    let env = |k: &str| (k == "AUTH_STATIC_API_KEYS").then(|| KEY.to_string());
    let settings =
        inference_router::config::from_json(&config("http://127.0.0.1:9", json!([])), &env)
            .unwrap();
    for (file, want) in [
        ("codex-models.json", "schema"),
        ("absent.json", "read codex-models"),
    ] {
        let e = inference_router::catalog::Holder::load(
            settings.providers.clone(),
            inference_router::policy::NodeContext::from_settings(&settings),
            inference_router::catalog::Sources {
                catalog: dir.join("catalog.json"),
                utility: None,
                policy: None,
                codex_models: Some(dir.join(file)),
            },
        )
        .err()
        .expect("fatal");
        assert!(e.contains(want) && e.contains(file), "{e}");
    }
}

fn pm(id: &str, efforts: Option<Value>) -> PeerModel {
    PeerModel {
        id: id.into(),
        kind: None,
        max_input_tokens: None,
        efforts: efforts.as_ref().and_then(Efforts::parse),
    }
}

#[tokio::test]
async fn peer_efforts_are_carried_and_intersected() {
    let peers = json!([
        peer("p0", "http://127.0.0.1:9", "OUT", "IN0"),
        peer("p1", "http://127.0.0.1:9", "OUT", "IN1")
    ]);
    let (_s, n) = node(Some(codex_file(&["low", "medium", "high"])), peers).await;
    let e = |l: &[&str], off: bool, d: Option<&str>, of: Option<&str>| {
        let mut v = json!({"levels": l, "thinkingOff": off});
        if let Some(d) = d {
            v["default"] = json!(d);
        }
        if let Some(o) = of {
            v["effortOf"] = json!(o);
        }
        Some(v)
    };
    n.state.peers.record(
        0,
        Some(vec![
            // Also served here: intersected with the local row.
            pm(
                "codex-x/gpt-x",
                e(&["medium", "high", "xhigh"], false, Some("medium"), None),
            ),
            pm(
                "codex-y/agree",
                e(&["low", "high"], true, Some("high"), Some("codex-y/b")),
            ),
            pm(
                "codex-y/differ",
                e(&["low", "high"], true, Some("high"), Some("codex-y/b")),
            ),
            pm("codex-y/unknown", e(&["low"], false, None, None)),
            pm("codex-y/only", e(&["low"], true, Some("low"), None)),
            // Malformed on the wire: treated as absent.
            pm("codex-y/bad", Some(json!({"levels": "low"}))),
        ]),
    );
    n.state.peers.record(
        1,
        Some(vec![
            pm(
                "codex-y/agree",
                e(&["high", "max"], true, Some("high"), Some("codex-y/b")),
            ),
            pm(
                "codex-y/differ",
                e(&["low", "high"], false, Some("low"), Some("codex-y/c")),
            ),
            pm("codex-y/unknown", None),
        ]),
    );
    let list = models(&n.url).await;
    // The defaults (`low` here, `medium` on p0) disagree: dropped; levels intersect.
    assert_eq!(
        entry(&list, "codex-x/gpt-x")["efforts"],
        json!({"levels": ["medium", "high"], "thinkingOff": false})
    );
    assert_eq!(
        entry(&list, "codex-y/agree")["efforts"],
        json!({"levels": ["high"], "thinkingOff": true, "default": "high", "effortOf": "codex-y/b"})
    );
    assert_eq!(
        entry(&list, "codex-y/differ")["efforts"],
        json!({"levels": ["low", "high"], "thinkingOff": false})
    );
    assert!(entry(&list, "codex-y/unknown").get("efforts").is_none());
    assert!(entry(&list, "codex-y/bad").get("efforts").is_none());
    assert_eq!(
        entry(&list, "codex-y/only")["efforts"],
        json!({"levels": ["low"], "thinkingOff": true, "default": "low"})
    );
}
