//! `inference-router healthcheck` — the image HEALTHCHECK contract (`router/gateway/Dockerfile`,
//! the standalone image; host generations are verified by `install.sh` on `/health`): authenticate to the codex sidecar's
//! `/healthz` with `CODEX_SIDECAR_KEY`, fail unless the JSON body's `status` is `"ok"`, 4 s
//! timeout, no metered turn; additionally fail if this gateway's own `/health` does not answer.
//! The sidecar is probed only when the loaded config routes to it (`probes_sidecar`).

use crate::config::{self, Env, Provider};
use reqwest::Url;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

fn client(timeout: Duration) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(timeout)
        .build()
        .map_err(|e| e.to_string())
}

pub const SIDECAR_URL_ENV: &str = "INFERENCE_ROUTER_HEALTHCHECK_SIDECAR_URL";
pub const DEFAULT_SIDECAR_URL: &str = "http://127.0.0.1:4877/healthz";
pub const TIMEOUT: Duration = Duration::from_secs(4);

async fn status_ok(
    client: &reqwest::Client,
    url: &str,
    bearer: Option<&str>,
) -> Result<(), String> {
    let mut req = client.get(url);
    if let Some(key) = bearer {
        req = req.header("authorization", format!("Bearer {key}"));
    }
    let resp = req.send().await.map_err(|e| format!("{url}: {e}"))?;
    let text = resp.text().await.map_err(|e| format!("{url}: {e}"))?;
    let body: Value =
        serde_json::from_str(&text).map_err(|_| format!("{url}: non-JSON body: {text}"))?;
    if body.get("status").and_then(Value::as_str) == Some("ok") {
        Ok(())
    } else {
        Err(format!("{url}: {text}"))
    }
}

pub async fn check(
    self_url: &str,
    sidecar_url: &str,
    sidecar_key: Option<&str>,
    timeout: Duration,
) -> Result<(), String> {
    let client = client(timeout)?;
    status_ok(&client, self_url, None).await?;
    status_ok(&client, sidecar_url, sidecar_key).await
}

/// The sidecar is probed only when some provider is served by it (`Provider::sidecar`: its
/// `baseurl` shares the sidecar URL's origin, classified at load against the same URL). A
/// config that cannot be read keeps the probe (fail-closed, today's
/// behaviour); a chained node with no local sidecar provider is healthy without one.
pub fn probes_sidecar(providers: Option<&[Arc<Provider>]>, sidecar_url: &str) -> bool {
    let Some(providers) = providers else {
        return true;
    };
    if Url::parse(sidecar_url).is_err() {
        return true;
    }
    providers.iter().any(|p| p.sidecar)
}

/// Whether two URLs share an origin (scheme, host, port); an unparsable one shares none. The
/// one rule that decides a provider is served by the co-located sidecar (`Provider::sidecar`
/// at load, and the node observer against its own sidecar URL, `crate::observe`).
pub fn same_origin(a: &str, b: &str) -> bool {
    match (Url::parse(a), Url::parse(b)) {
        (Ok(a), Ok(b)) => a.origin() == b.origin(),
        _ => false,
    }
}

/// The sidecar `/healthz` URL: `INFERENCE_ROUTER_HEALTHCHECK_SIDECAR_URL`, else the default.
pub fn sidecar_url(env: Env<'_>) -> String {
    env(SIDECAR_URL_ENV)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_SIDECAR_URL.into())
}

pub async fn run(env: Env<'_>) -> Result<(), String> {
    // Same strict `PORT` parse as the server: an invalid value fails the check loudly.
    let port = crate::env::integer::<u16>(env, "PORT")?
        .or_else(|| config::load(env).ok().map(|s| s.port))
        .unwrap_or(3000);
    let sidecar = sidecar_url(env);
    let key = env("CODEX_SIDECAR_KEY");
    let own = format!("http://127.0.0.1:{port}/health");
    let providers = config::load_static_providers(env).ok();
    if !probes_sidecar(providers.as_deref(), &sidecar) {
        return check_self(&own, TIMEOUT).await;
    }
    check(&own, &sidecar, key.as_deref(), TIMEOUT).await
}

/// Own `/health` only (no sidecar provider in the loaded config).
pub async fn check_self(self_url: &str, timeout: Duration) -> Result<(), String> {
    status_ok(&client(timeout)?, self_url, None).await
}
