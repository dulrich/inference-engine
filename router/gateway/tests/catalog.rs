//! The hot-reloaded model catalog (plans/serving-control-redesign.md WP-2): rename-into-dir
//! reload, validate-then-swap with last-good, in-flight requests on their starting revision,
//! fatal startup, and the `check-catalog` subcommand. 127.0.0.1 only, fake credentials.

mod common;

use common::{get_json, serve, tmpdir, KEY};
use inference_router::catalog::{self, Holder, Sources};
use inference_router::{app, config, telemetry};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn catalog_json(models: &[&str]) -> String {
    let models: Vec<Value> = models.iter().map(|m| json!({"id": m})).collect();
    json!({"schema": "model-catalog-v1", "providers": {"or-anthropic": {"models": models}}})
        .to_string()
}

/// Replace `dir/catalog.json` the way an editor or the dashboard does: write a sibling, rename.
fn replace(dir: &Path, text: &str) {
    let tmp = dir.join(".catalog.json.tmp");
    std::fs::write(&tmp, text).unwrap();
    std::fs::rename(&tmp, dir.join("catalog.json")).unwrap();
}

fn settings(base: &str) -> config::Settings {
    let raw = json!({"host": "127.0.0.1", "port": 0, "providers": [
        {"name": "or-anthropic", "type": "anthropic", "apiKeyEnv": "OR_KEY", "baseurl": format!("{base}/or")}
    ]});
    let env = |k: &str| match k {
        "AUTH_STATIC_API_KEYS" => Some(KEY.to_string()),
        "OR_KEY" => Some("or-secret".to_string()),
        _ => None,
    };
    config::from_json(&raw, &env).unwrap()
}

async fn model_ids(gw: &str) -> Vec<String> {
    get_json(format!("{gw}/v1/models")).await["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap().to_string())
        .collect()
}

/// Poll `/health` until `pred` holds, failing after 5 s.
async fn health_until(gw: &str, pred: impl Fn(&Value) -> bool) -> (Value, Duration) {
    let t0 = Instant::now();
    loop {
        let h = get_json(format!("{gw}/health")).await;
        if pred(&h) {
            return (h, t0.elapsed());
        }
        assert!(t0.elapsed() < Duration::from_secs(5), "not within 5 s: {h}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
async fn rename_into_directory_reloads_and_invalid_keeps_last_good() {
    let dir = tmpdir("reload");
    replace(&dir, &catalog_json(&["a"]));
    let path = dir.join("catalog.json").display().to_string();
    let env: HashMap<&str, String> = [
        ("GATEWAY_CATALOG_PATH", path),
        ("ROUTER_TELEMETRY_ENABLED", "false".into()),
    ]
    .into_iter()
    .collect();
    let get = move |k: &str| env.get(k).cloned();
    let gw = serve(app::state(settings("http://127.0.0.1:9"), &get).unwrap()).await;

    let h = get_json(format!("{gw}/health")).await;
    let rev1 = h["catalogRevision"].as_str().unwrap().to_string();
    assert_eq!(rev1, catalog::revision(catalog_json(&["a"]).as_bytes()));
    assert_eq!(h["catalogError"], Value::Null);
    assert_eq!(h["status"], "ok");
    // Telemetry off (env above): the object is present with the pinned shape.
    assert_eq!(
        h["telemetry"],
        json!({"state": "off", "lastError": null, "droppedLines": 0})
    );
    assert_eq!(model_ids(&gw).await, ["or-anthropic/a"]);

    replace(&dir, &catalog_json(&["a", "b"]));
    let (h, _) = health_until(&gw, |h| h["catalogRevision"] != rev1.as_str()).await;
    let rev2 = h["catalogRevision"].as_str().unwrap().to_string();
    assert_eq!(h["catalogError"], Value::Null);
    assert_eq!(model_ids(&gw).await, ["or-anthropic/a", "or-anthropic/b"]);

    // Invalid: an empty list on a credentialed provider would be a wildcard.
    replace(&dir, &catalog_json(&[]));
    let (h, _) = health_until(&gw, |h| !h["catalogError"].is_null()).await;
    assert!(h["catalogError"]
        .as_str()
        .unwrap()
        .contains("empty on a credentialed provider"));
    assert_eq!(h["catalogRevision"], rev2.as_str());
    assert_eq!(model_ids(&gw).await, ["or-anthropic/a", "or-anthropic/b"]);

    // Restoring the live content clears the error without a swap.
    replace(&dir, &catalog_json(&["a", "b"]));
    let (h, _) = health_until(&gw, |h| h["catalogError"].is_null()).await;
    assert_eq!(h["catalogRevision"], rev2.as_str());
    let _ = std::fs::remove_dir_all(&dir);
}

struct Recorder(Arc<Mutex<Vec<String>>>);
struct NoopReq;
impl telemetry::RequestTelemetry for NoopReq {
    fn resolved(&mut self, _r: &telemetry::Resolution<'_>) {}
    fn upstream_chunk(&mut self, _chunk: &[u8]) {}
    fn finalize(self: Box<Self>, _o: &telemetry::Outcome) {}
}
impl telemetry::Telemetry for Recorder {
    fn request_start(
        &self,
        s: &telemetry::RequestStart<'_>,
    ) -> Box<dyn telemetry::RequestTelemetry> {
        self.0.lock().unwrap().push(s.catalog_revision.to_string());
        Box::new(NoopReq)
    }
}

async fn post_model(gw: &str, model: &str) -> (u16, String) {
    let r = reqwest::Client::new()
        .post(format!("{gw}/v1/messages"))
        .header("x-gateway-key", KEY)
        .body(json!({"model": model, "max_tokens": 1, "messages": []}).to_string())
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}

#[tokio::test]
async fn in_flight_request_finishes_on_the_catalog_it_started_with() {
    let stub = common::stub().await;
    stub.delay.store(1500, std::sync::atomic::Ordering::SeqCst);
    let up = stub.url();
    let dir = tmpdir("inflight");
    replace(&dir, &catalog_json(&["a"]));
    let s = settings(&up);
    let holder = Arc::new(
        Holder::load(
            s.providers.clone(),
            Default::default(),
            Sources::catalog(dir.join("catalog.json")),
        )
        .unwrap(),
    );
    let revs = Arc::new(Mutex::new(Vec::new()));
    let state = app::state_with(s, holder.clone(), Arc::new(Recorder(revs.clone()))).unwrap();
    let gw = serve(state).await;
    let rev1 = holder.snapshot().revision.clone();

    let gw2 = gw.clone();
    let in_flight = tokio::spawn(async move { post_model(&gw2, "or-anthropic/a").await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    // The new catalog drops `a` while the request for it is still waiting on the upstream.
    replace(&dir, &catalog_json(&["b"]));
    holder.poll_once();
    let rev2 = holder.snapshot().revision.clone();
    assert_ne!(rev1, rev2);
    assert_eq!(holder.error(), None);

    let (status, _) = in_flight.await.unwrap();
    assert_eq!(
        status, 200,
        "the in-flight request finished on its starting catalog"
    );
    let (status, body) = post_model(&gw, "or-anthropic/a").await;
    assert_eq!(status, 400, "{body}");
    assert!(
        body.contains("is not configured for target provider or-anthropic"),
        "{body}"
    );
    assert_eq!(*revs.lock().unwrap(), [rev1, rev2]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn missing_or_invalid_catalog_at_startup_is_fatal() {
    let dir = tmpdir("startup");
    let path = dir.join("catalog.json");
    let e = Holder::load(
        settings("http://x").providers,
        Default::default(),
        Sources::catalog(path.clone()),
    )
    .err()
    .unwrap();
    assert!(e.starts_with("read catalog"), "{e}");
    std::fs::write(&path, catalog_json(&[])).unwrap();
    let e = Holder::load(
        settings("http://x").providers,
        Default::default(),
        Sources::catalog(path),
    )
    .err()
    .unwrap();
    assert!(e.contains("empty on a credentialed provider"), "{e}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn exposure_records_never_route_or_list() {
    let mut v: Value = serde_json::from_str(&catalog_json(&["a"])).unwrap();
    v["exposures"] =
        json!({"some-llama-key": {"consumers": ["openwebui"]}, "a": {"consumers": []}});
    let s = settings("http://127.0.0.1:9");
    let cat = catalog::check(&s.providers, v.to_string().as_bytes()).unwrap();
    assert_eq!(cat.exposures.len(), 2);
    let holder = Arc::new(Holder::fixed(s.providers.clone(), cat));
    let state = app::state_with(s, holder, Arc::new(Recorder(Arc::default()))).unwrap();
    let gw = serve(state).await;
    assert_eq!(model_ids(&gw).await, ["or-anthropic/a"]);
    let (status, body) = post_model(&gw, "or-anthropic/some-llama-key").await;
    assert_eq!(status, 400, "{body}");
    let (status, _) = post_model(&gw, "some-llama-key").await;
    assert_ne!(status, 200);
}

#[test]
fn check_catalog_exit_codes() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let committed = root.join("test/fixtures/catalog.router.fixture.json");
    let run = |path: &Path| {
        std::process::Command::new(env!("CARGO_BIN_EXE_inference-router"))
            .arg("check-catalog")
            .arg(path)
            // No gateway or provider keys: only the static config path.
            .env_clear()
            .env(
                "GATEWAY_CONFIG_PATH",
                root.join("test/fixtures/gateway.config.fixture.json"),
            )
            .output()
            .unwrap()
    };
    let ok = run(&committed);
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let expected = catalog::revision(&std::fs::read(&committed).unwrap());
    assert_eq!(String::from_utf8_lossy(&ok.stdout).trim(), expected);

    let dir = tmpdir("check");
    let bad = dir.join("catalog.json");
    let mut v: Value = serde_json::from_slice(&std::fs::read(&committed).unwrap()).unwrap();
    v["providers"]["claude-local"]["models"] = json!([{"id": "@preset/x"}]);
    std::fs::write(&bad, v.to_string()).unwrap();
    let out = run(&bad);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("accepted only on"));
    assert!(!run(&dir.join("absent.json")).status.success());
    let _ = std::fs::remove_dir_all(&dir);
}

fn utility_file(dir: &Path, ids: &[&str]) -> std::path::PathBuf {
    let models: Vec<Value> = ids
        .iter()
        .map(|i| json!({"id": i, "kind": "embedding"}))
        .collect();
    let p = dir.join(format!("utility-{}.json", ids.join("-")));
    std::fs::write(
        &p,
        json!({"schema": "model-utility-v1", "providers": {"claude-local": {"models": models}}})
            .to_string(),
    )
    .unwrap();
    p
}

/// A chat id of the committed fixture catalog's `claude-local` provider (read, not pinned).
fn fixture_chat_id(committed: &Path) -> String {
    let v: Value = serde_json::from_slice(&std::fs::read(committed).unwrap()).unwrap();
    v["providers"]["claude-local"]["models"][0]["id"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn check_catalog_validates_against_the_utility_selection() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let committed = root.join("test/fixtures/catalog.router.fixture.json");
    let dir = tmpdir("check-u");
    let good = utility_file(&dir, &["emb-only"]);
    let clash = utility_file(&dir, &[&fixture_chat_id(&committed)]);
    let run = |utility: Option<&Path>| {
        let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_inference-router"));
        c.arg("check-catalog").arg(&committed).env_clear().env(
            "GATEWAY_CONFIG_PATH",
            root.join("test/fixtures/gateway.config.fixture.json"),
        );
        if let Some(u) = utility {
            c.env("GATEWAY_UTILITY_PATH", u);
        }
        c.output().unwrap()
    };
    let expected = catalog::revision(&std::fs::read(&committed).unwrap());
    // Unset (catalog only), set-empty (no utility file) and a valid utility: same stdout.
    for out in [run(None), run(Some(Path::new(""))), run(Some(&good))] {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), expected);
    }
    let out = run(Some(&clash));
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("already a catalog chat id"));
    let out = run(Some(&dir.join("absent.json")));
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("read utility"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn check_config_validates_the_triple_without_binding() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let config = root.join("test/fixtures/gateway.config.fixture.json");
    let committed = root.join("test/fixtures/catalog.router.fixture.json");
    let dir = tmpdir("check-config");
    let good = utility_file(&dir, &["emb-only"]);
    let clash = utility_file(&dir, &[&fixture_chat_id(&committed)]);
    let run = |config: &Path, utility: &Path| {
        std::process::Command::new(env!("CARGO_BIN_EXE_inference-router"))
            .arg("--check-config")
            .arg("--config")
            .arg(config)
            .arg("--catalog")
            .arg(&committed)
            .arg("--utility")
            .arg(utility)
            // No credential and no port: the placeholder environment supplies the keys, and
            // PORT names the fixture's own port, which must stay unbound.
            .env_clear()
            .output()
            .unwrap()
    };
    let ok = |o: &std::process::Output| {
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    };
    ok(&run(&config, Path::new("")));
    ok(&run(&config, &good));
    let fail = |o: std::process::Output, want: &str| {
        assert_eq!(o.status.code(), Some(1));
        let e = String::from_utf8_lossy(&o.stderr);
        assert!(e.contains(want), "{want}: {e}");
    };
    fail(run(&config, &clash), "already a catalog chat id");
    fail(run(&config, &dir.join("absent.json")), "read utility");
    fail(run(&dir.join("absent.json"), &good), "read ");
    let bad_schema = dir.join("bad-schema.json");
    std::fs::write(
        &bad_schema,
        r#"{"schema":"model-utility-v0","providers":{}}"#,
    )
    .unwrap();
    fail(run(&config, &bad_schema), "schema");
    // A credential the config needs but names no variable for.
    let mut raw: Value = serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
    raw["peers"] = json!([{"name": "p", "baseurl": "http://127.0.0.1:1", "outboundKeyEnv": "",
        "inboundKeyEnv": "IN"}]);
    let no_env = dir.join("no-env.json");
    std::fs::write(&no_env, raw.to_string()).unwrap();
    fail(run(&no_env, &good), "name environment variables");
    // Named peer key variables resolve to distinct placeholders, never the gateway key's.
    raw["peers"][0]["outboundKeyEnv"] = json!("OUT");
    std::fs::write(&no_env, raw.to_string()).unwrap();
    ok(&run(&no_env, &good));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn shutdown_trigger_lets_serve_return_and_finishes_idle_cleanly() {
    let dir = tmpdir("shutdown");
    replace(&dir, &catalog_json(&["a"]));
    let path = dir.join("catalog.json").display().to_string();
    let env: HashMap<&str, String> = [
        ("GATEWAY_CATALOG_PATH", path),
        ("ROUTER_TELEMETRY_ENABLED", "false".into()),
    ]
    .into_iter()
    .collect();
    let get = move |k: &str| env.get(k).cloned();
    let state = app::state(settings("http://127.0.0.1:9"), &get).unwrap();
    let sd = fleetkit::shutdown::Shutdown::without_watchdog();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(app::serve_until(state, sd.clone(), move |a| {
        tx.send(a).unwrap()
    }));
    let gw = format!("http://{}", rx.await.unwrap());
    assert_eq!(get_json(format!("{gw}/health")).await["status"], "ok");
    assert!(!task.is_finished());
    sd.trigger();
    let res = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("serve returns after the trigger")
        .unwrap();
    assert!(res.is_ok());
}
