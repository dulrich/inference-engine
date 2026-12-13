//! Federation fixtures shared by `federation.rs` and `classifier.rs`: the tower-like node
//! config, its catalog, a utility file, the slow-poll timing and the `/health` reader.
#![allow(dead_code)]

use super::Stub;
use inference_router::peers::Timing;
use serde_json::{json, Value};
use std::time::Duration;

pub const KBA: &str = "peer-key-b-to-a";

pub fn slow_poll() -> Timing {
    Timing {
        poll_interval: Duration::from_secs(60),
        poll_deadline: Duration::from_millis(300),
        stale_after: Duration::from_secs(60),
        preconnect_budget: Duration::from_secs(9),
    }
}

/// A tower-like node: its local llama provider, a hosted passthrough provider, two codex-like
/// providers (one allowed to peer `b`) and a provider that is itself a chain.
pub fn tower(stub: &Stub, peers: Value, extra: Value) -> Value {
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

pub fn tower_catalog() -> String {
    json!({"schema": "model-catalog-v1", "providers": {
        "claude-local": {"models": [{"id": "qwen"}, {"id": "shared"}]},
        "anthropic": {"models": [{"id": "claude-x"}]},
        "codex-x": {"models": [{"id": "gpt-x"}]},
        "codex-ok": {"models": [{"id": "gpt-ok"}]},
        "chain-y": {"models": [{"id": "remote-m"}]}
    }})
    .to_string()
}

pub fn utility(models: Value) -> String {
    json!({"schema": "model-utility-v1", "providers": {"claude-local": {"models": models}}})
        .to_string()
}

pub async fn health(url: &str) -> Value {
    let r = reqwest::get(format!("{url}/health")).await.unwrap();
    serde_json::from_str(&r.text().await.unwrap()).unwrap()
}
