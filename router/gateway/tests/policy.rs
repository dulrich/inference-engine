//! The serving policy (`serving-policy-v1`, plan `inference-console-serving-views` WP-1): the
//! shared fixtures, the triple reload, `/health`, `check-catalog`/`--check-config`, fleet mode,
//! the ratchet and unknown top-level sections as warnings. Behaviour runs on fixtures built here
//! or in
//! `router/test/fixtures/serving-policy-v1/`; shipped files are asserted loadable, never their contents
//! (root gate 6).

mod common;

use common::{get_json, tmpdir};
use inference_router::catalog::{self, CatalogFile, Holder};
use inference_router::{app, config, policy, telemetry};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fixtures() -> PathBuf {
    repo().join("router/test/fixtures/serving-policy-v1")
}

fn ctx_files() -> (PathBuf, PathBuf, PathBuf) {
    let c = fixtures().join("context");
    (
        c.join("gateway.config.json"),
        c.join("catalog.json"),
        c.join("utility.json"),
    )
}

fn check_fixture(policy: &Path) -> Result<(), String> {
    let (cfg, cat, util) = ctx_files();
    app::check_config(
        &cfg.to_string_lossy(),
        &cat,
        Some(&util),
        Some(policy),
        None,
    )
}

fn json_files(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    v.sort();
    v
}

#[test]
fn every_valid_fixture_loads_and_every_invalid_one_is_rejected_with_its_reason() {
    let valid = json_files(&fixtures().join("valid"));
    assert!(!valid.is_empty());
    for p in &valid {
        check_fixture(p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    }
    let expected: HashMap<String, String> =
        serde_json::from_slice(&std::fs::read(fixtures().join("expected-errors.json")).unwrap())
            .unwrap();
    let invalid = json_files(&fixtures().join("invalid"));
    assert_eq!(invalid.len(), expected.len(), "one expected error per file");
    for p in &invalid {
        let name = p.file_name().unwrap().to_string_lossy().to_string();
        let want = expected
            .get(&name)
            .unwrap_or_else(|| panic!("{name}: no expectation"));
        let e = check_fixture(p).expect_err(&name);
        assert!(e.contains(want.as_str()), "{name}: {e}");
    }
}

fn ctx_catalog() -> (config::Settings, catalog::Catalog) {
    let (cfg, cat, util) = ctx_files();
    let s = config::check_file(&cfg.to_string_lossy()).unwrap();
    let c = catalog::load(
        &s.providers,
        &Default::default(),
        &catalog::Sources {
            catalog: cat,
            utility: Some(util),
            policy: None,
            codex_models: None,
        },
    )
    .unwrap();
    (s, c)
}

#[test]
fn warnings_cover_unknown_sections_and_unreachable_refs() {
    let (s, cat) = ctx_catalog();
    let ctx = policy::NodeContext::from_settings(&s);
    let bytes = std::fs::read(fixtures().join("valid/unknown-section.json")).unwrap();
    let p = policy::check(&bytes, &ctx, &cat).unwrap();
    assert_eq!(p.warnings.len(), 1, "{:?}", p.warnings);
    assert!(p.warnings[0].contains("\"reservations\""));
    let far = json!({"schema": "serving-policy-v1",
        "models": {"g": {"node-a": ["qwen-a"], "node-z": ["x"]}},
        "labels": {"g-high": {"name": "n", "group": "g", "effort": "high",
            "targets": [{"node": "node-z", "id": "x"}, {"node": "node-a", "id": "qwen-a"}]}}});
    let p = policy::check(far.to_string().as_bytes(), &ctx, &cat).unwrap();
    assert!(p
        .warnings
        .iter()
        .any(|w| w.contains("unreachable from this node")));
    let mut chained = ctx.clone();
    chained.chained = true;
    let p = policy::check(far.to_string().as_bytes(), &chained, &cat).unwrap();
    assert!(p
        .warnings
        .iter()
        .any(|w| w.contains("destination is undeclared")));
    chained.chains = vec!["node-z".into()];
    let p = policy::check(far.to_string().as_bytes(), &chained, &cat).unwrap();
    assert!(p.warnings.is_empty(), "{:?}", p.warnings);
}

#[test]
fn another_nodes_slice_is_not_checked_here_but_an_own_slice_entry_must_exist() {
    let (s, cat) = ctx_catalog();
    let ctx = policy::NodeContext::from_settings(&s);
    let other = json!({"schema": "serving-policy-v1", "allow": {"node-b": {"owui": ["nope"]}},
        "enablement": {"node-b": {"nope": false}}});
    assert!(policy::check(other.to_string().as_bytes(), &ctx, &cat).is_ok());
    let own = json!({"schema": "serving-policy-v1", "allow": {"node-a": {"local": ["nope"]}}});
    let e = policy::check(own.to_string().as_bytes(), &ctx, &cat).unwrap_err();
    assert!(e.contains("neither a label nor an id"), "{e}");
    let en = json!({"schema": "serving-policy-v1", "enablement": {"node-a": {"nope": false}}});
    let e = policy::check(en.to_string().as_bytes(), &ctx, &cat).unwrap_err();
    assert!(e.contains("neither a models group"), "{e}");
}

fn label_policy(effort: &str, tomb: bool) -> Value {
    json!({"schema": "serving-policy-v1", "models": {"g": {"n": ["a"]}, "h": {"n": ["b"]}},
        "labels": {"l": {"name": "x", "group": "g", "effort": effort, "targets": [], "tombstone": tomb}}})
}

#[test]
fn ratchet_keeps_group_effort_and_tombstones() {
    let p = |v: Value| policy::parse(v.to_string().as_bytes()).unwrap();
    let base = p(label_policy("high", false));
    assert!(policy::ratchet(&base, &base).is_ok());
    let mut retarget = label_policy("high", false);
    retarget["labels"]["l"]["targets"] = json!([{"node": "n", "id": "a"}]);
    assert!(policy::ratchet(&base, &p(retarget)).is_ok());
    let e = policy::ratchet(&base, &p(label_policy("low", false))).unwrap_err();
    assert!(e.contains("group or effort"), "{e}");
    let mut regroup = label_policy("high", false);
    regroup["labels"]["l"]["group"] = json!("h");
    assert!(policy::ratchet(&base, &p(regroup)).is_err());
    let mut gone = label_policy("high", false);
    gone["labels"] = json!({});
    assert!(policy::ratchet(&base, &p(gone))
        .unwrap_err()
        .contains("removed"));
    let tomb = p(label_policy("high", true));
    assert!(policy::ratchet(&base, &tomb).is_ok());
    assert!(policy::ratchet(&tomb, &base)
        .unwrap_err()
        .contains("un-tombstoned"));
}

// ---------------------------------------------------------------- the triple reload

struct Triple {
    dir: PathBuf,
    holder: Arc<Holder>,
    settings: config::Settings,
}

fn triple(policy_text: &str) -> Triple {
    let (cfg, cat, util) = ctx_files();
    let dir = tmpdir("policy-triple");
    std::fs::copy(&cat, dir.join("catalog.json")).unwrap();
    std::fs::write(dir.join("serving-policy.json"), policy_text).unwrap();
    let settings = config::check_file(&cfg.to_string_lossy()).unwrap();
    let holder = Holder::load(
        settings.providers.clone(),
        policy::NodeContext::from_settings(&settings),
        catalog::Sources {
            catalog: dir.join("catalog.json"),
            utility: Some(util),
            policy: Some(dir.join("serving-policy.json")),
            codex_models: None,
        },
    )
    .unwrap();
    Triple {
        dir,
        holder: Arc::new(holder),
        settings,
    }
}

fn fixture_text(rel: &str) -> String {
    std::fs::read_to_string(fixtures().join(rel)).unwrap()
}

#[test]
fn an_invalid_policy_keeps_the_last_good_triple_live() {
    let t = triple(&fixture_text("valid/labels-retarget.json"));
    let good = t.holder.snapshot();
    let good_rev = good.policy.as_ref().unwrap().revision.clone();
    assert_eq!(good.policy.as_ref().unwrap().labels.len(), 5);
    std::fs::write(
        t.dir.join("serving-policy.json"),
        fixture_text("invalid/cross-group-ref.json"),
    )
    .unwrap();
    t.holder.poll_once();
    let live = t.holder.snapshot();
    assert_eq!(live.policy.as_ref().unwrap().revision, good_rev);
    assert_eq!(live.revision, good.revision);
    let e = t.holder.policy_error().expect("policy error");
    assert!(e.contains("is not a member of group"), "{e}");
    assert_eq!(t.holder.error().as_deref(), Some(e.as_str()));
    // A catalog edit that breaks the policy (removes a member) is rejected as a triple too.
    std::fs::write(
        t.dir.join("serving-policy.json"),
        fixture_text("valid/labels-retarget.json"),
    )
    .unwrap();
    t.holder.poll_once();
    assert_eq!(t.holder.error(), None);
    assert_eq!(t.holder.policy_error(), None);
    let mut cat: Value =
        serde_json::from_slice(&std::fs::read(t.dir.join("catalog.json")).unwrap()).unwrap();
    cat["providers"]["claude-local"]["models"]
        .as_array_mut()
        .unwrap()
        .retain(|m| m["id"] != "qwen-b");
    std::fs::write(t.dir.join("catalog.json"), cat.to_string()).unwrap();
    t.holder.poll_once();
    assert_eq!(t.holder.snapshot().revision, good.revision);
    assert!(t.holder.policy_error().is_some());
    // A new valid policy goes live.
    std::fs::copy(ctx_files().1, t.dir.join("catalog.json")).unwrap();
    std::fs::write(
        t.dir.join("serving-policy.json"),
        fixture_text("valid/empty-equivalent.json"),
    )
    .unwrap();
    t.holder.poll_once();
    assert_eq!(t.holder.error(), None);
    assert_ne!(
        t.holder.snapshot().policy.as_ref().unwrap().revision,
        good_rev
    );
    let _ = std::fs::remove_dir_all(&t.dir);
}

/// The rejection's stage drives `policyError`: a policy read failure and a policy validation
/// failure set it; a catalog failure (read or validation) clears it while `catalogError` is set.
#[test]
fn policy_error_follows_the_rejected_stage() {
    let t = triple(&fixture_text("valid/labels-retarget.json"));
    let ppath = t.dir.join("serving-policy.json");
    let cpath = t.dir.join("catalog.json");
    let good_cat = std::fs::read(&cpath).unwrap();
    // Policy read failure.
    std::fs::remove_file(&ppath).unwrap();
    t.holder.poll_once();
    let e = t.holder.policy_error().expect("policy read error");
    assert!(e.starts_with("read serving policy"), "{e}");
    assert_eq!(t.holder.error().as_deref(), Some(e.as_str()));
    // Policy validation failure.
    std::fs::write(&ppath, fixture_text("invalid/cross-group-ref.json")).unwrap();
    t.holder.poll_once();
    let e = t.holder.policy_error().expect("policy validation error");
    assert!(e.contains("is not a member of group"), "{e}");
    // Catalog validation failure: catalogError only.
    std::fs::write(&ppath, fixture_text("valid/labels-retarget.json")).unwrap();
    std::fs::write(&cpath, "{").unwrap();
    t.holder.poll_once();
    assert!(t.holder.error().is_some());
    assert_eq!(t.holder.policy_error(), None);
    // Catalog read failure: catalogError only.
    std::fs::remove_file(&cpath).unwrap();
    t.holder.poll_once();
    assert!(t.holder.error().unwrap().starts_with("read catalog"));
    assert_eq!(t.holder.policy_error(), None);
    std::fs::write(&cpath, good_cat).unwrap();
    t.holder.poll_once();
    assert_eq!(t.holder.error(), None);
    let _ = std::fs::remove_dir_all(&t.dir);
}

#[test]
fn a_selected_but_missing_or_invalid_policy_is_fatal_at_startup() {
    let (cfg, cat, util) = ctx_files();
    let s = config::check_file(&cfg.to_string_lossy()).unwrap();
    let ctx = policy::NodeContext::from_settings(&s);
    let dir = tmpdir("policy-startup");
    let e = Holder::load(
        s.providers.clone(),
        ctx.clone(),
        catalog::Sources {
            catalog: cat.clone(),
            utility: Some(util.clone()),
            policy: Some(dir.join("absent.json")),
            codex_models: None,
        },
    )
    .err()
    .unwrap();
    assert!(e.starts_with("read serving policy"), "{e}");
    let e = Holder::load(
        s.providers.clone(),
        ctx,
        catalog::Sources {
            catalog: cat,
            utility: Some(util),
            policy: Some(fixtures().join("invalid/foreign-principal.json")),
            codex_models: None,
        },
    )
    .err()
    .unwrap();
    assert!(e.contains("clients[] name"), "{e}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The observer's probe target for a gateway started from the context fixture (discard port).
const DEAD_SIDECAR: &str = "http://127.0.0.1:9/healthz";

async fn serve(state: Arc<app::AppState>) -> String {
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(app::serve(state, move |a| tx.send(a).unwrap()));
    format!("http://{}", rx.await.unwrap())
}

#[tokio::test]
async fn health_reports_the_policy_only_when_one_is_selected() {
    let t = triple(&fixture_text("valid/unknown-section.json"));
    let rev = t
        .holder
        .snapshot()
        .policy
        .as_ref()
        .unwrap()
        .revision
        .clone();
    let env = |k: &str| (k == "ROUTER_TELEMETRY_ENABLED").then(|| "0".to_string());
    let mut settings = t.settings;
    settings.host = "127.0.0.1".into();
    settings.port = 0;
    // The fixture's `codex-x` sits at the sidecar origin; probe a dead port, never the host's.
    settings.observe.sidecar_url = DEAD_SIDECAR.into();
    let state = app::state_with(settings, t.holder.clone(), telemetry::from_env(&env)).unwrap();
    let gw = serve(state).await;
    let h = get_json(format!("{gw}/health")).await;
    assert_eq!(h["policyRevision"], json!(rev));
    assert_eq!(h["policyError"], Value::Null);
    assert_eq!(h["policyWarnings"].as_array().unwrap().len(), 1);
    std::fs::write(t.dir.join("serving-policy.json"), "{").unwrap();
    t.holder.poll_once();
    let h = get_json(format!("{gw}/health")).await;
    assert_eq!(h["policyRevision"], json!(rev), "the last good stays live");
    assert!(h["policyError"].is_string());
    assert!(h["catalogError"].is_string());

    // No policy selected: none of the fields (today's body).
    let (cfg, cat, util) = ctx_files();
    let mut s = config::check_file(&cfg.to_string_lossy()).unwrap();
    s.port = 0;
    s.host = "127.0.0.1".into();
    s.observe.sidecar_url = DEAD_SIDECAR.into();
    let holder = Holder::load(
        s.providers.clone(),
        Default::default(),
        catalog::Sources {
            catalog: cat,
            utility: Some(util),
            policy: None,
            codex_models: None,
        },
    )
    .unwrap();
    let state = app::state_with(s, Arc::new(holder), telemetry::from_env(&env)).unwrap();
    let gw = serve(state).await;
    let h = get_json(format!("{gw}/health")).await;
    for k in ["policyRevision", "policyError", "policyWarnings"] {
        assert!(h.get(k).is_none(), "{k}: {h}");
    }
    let _ = std::fs::remove_dir_all(&t.dir);
}

// ---------------------------------------------------------------- CLI

fn bin() -> std::process::Command {
    let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_inference-router"));
    c.env_clear();
    c
}

#[test]
fn check_catalog_and_check_config_take_the_policy() {
    let (cfg, cat, util) = ctx_files();
    let run = |pol: &Path, flag: bool| {
        let mut c = bin();
        c.arg("check-catalog")
            .arg(&cat)
            .env("GATEWAY_CONFIG_PATH", &cfg)
            .env("GATEWAY_UTILITY_PATH", &util);
        if flag {
            c.arg("--policy").arg(pol);
        } else {
            c.env("GATEWAY_POLICY_PATH", pol);
        }
        c.output().unwrap()
    };
    let good = fixtures().join("valid/labels-retarget.json");
    for flag in [true, false] {
        let out = run(&good, flag);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let rev = catalog::revision(&std::fs::read(&good).unwrap());
        assert!(String::from_utf8_lossy(&out.stdout).contains(&format!("policy {rev}")));
    }
    // The names-only loader sees clients: the foreign principal is refused, a client is not.
    let out = run(&fixtures().join("invalid/foreign-principal.json"), true);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("clients[] name"));
    let out = bin()
        .args(["--check-config", "--config"])
        .arg(&cfg)
        .arg("--catalog")
        .arg(&cat)
        .arg("--utility")
        .arg(&util)
        .arg("--policy")
        .arg(fixtures().join("invalid/undeliverable-effort.json"))
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("is not deliverable"));
}

/// A two-node checkout under `dir/router/`: node-a (local llama, client webui, peer node-b) and
/// node-b (its own catalog, client only it has, peer node-a).
fn fleet_repo(tag: &str) -> PathBuf {
    let dir = tmpdir(tag);
    let r = dir.join("router");
    std::fs::create_dir_all(r.join("nodes")).unwrap();
    std::fs::create_dir_all(r.join("catalog")).unwrap();
    let (cfg, cat, util) = ctx_files();
    std::fs::copy(&cat, r.join("catalog/catalog.json")).unwrap();
    std::fs::copy(&util, r.join("catalog/utility.json")).unwrap();
    std::fs::copy(&cfg, r.join("nodes/node-a.gateway.config.json")).unwrap();
    let b = json!({"host": "127.0.0.1", "port": 0, "nodeName": "node-b",
        "providers": [{"name": "claude-local", "type": "openai_chat_completions",
            "localLeg": "native-messages", "apikey": "d", "baseurl": "http://127.0.0.1:9/v1"}],
        "peers": [{"name": "node-a", "baseurl": "http://127.0.0.3:4813",
            "outboundKeyEnv": "PK_B", "inboundKeyEnv": "PK_A"}],
        "clients": [{"name": "bonly", "keyEnv": "CK_BONLY", "listeners": ["loopback"]}]});
    std::fs::write(r.join("nodes/node-b.gateway.config.json"), b.to_string()).unwrap();
    let bcat = json!({"schema": "model-catalog-v1", "providers": {"claude-local": {"models": [
        {"id": "qwen-a", "modelKey": "qwen-a", "consumers": [], "effortKwargs": {"high": {"t": 1}}}]}}});
    std::fs::write(r.join("nodes/node-b.catalog.json"), bcat.to_string()).unwrap();
    let butil = json!({"schema": "model-utility-v1", "providers": {}});
    std::fs::write(r.join("nodes/node-b.utility.json"), butil.to_string()).unwrap();
    dir
}

fn fleet(dir: &Path, pol: &Value) -> std::process::Output {
    let p = dir.join("candidate.json");
    std::fs::write(&p, pol.to_string()).unwrap();
    bin()
        .args(["check-catalog", "--fleet", "--repo"])
        .arg(dir)
        .arg("--policy")
        .arg(&p)
        .output()
        .unwrap()
}

#[test]
fn fleet_mode_checks_every_node_slice_and_every_ref_against_its_owner() {
    let dir = fleet_repo("policy-fleet");
    let base = json!({"schema": "serving-policy-v1",
        "models": {"qwen": {"node-a": ["qwen-a"], "node-b": ["qwen-a"]}},
        "labels": {"qwen-high": {"name": "x", "group": "qwen", "effort": "high",
            "targets": [{"node": "node-b", "id": "qwen-a"}, {"node": "node-a", "id": "qwen-a"}]}},
        "allow": {"node-a": {"webui": ["qwen-high"]}, "node-b": {"bonly": ["qwen-a"], "local": []}}});
    let out = fleet(&dir, &base);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("node node-a ok") && stdout.contains("node node-b ok"),
        "{stdout}"
    );
    // A tower-side retarget to a node-b ref that cannot deliver the effort is rejected.
    let mut low = base.clone();
    low["labels"]["qwen-low"] = json!({"name": "x", "group": "qwen", "effort": "low",
        "targets": [{"node": "node-b", "id": "qwen-a"}]});
    let out = fleet(&dir, &low);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(
        err.contains("node node-b:") && err.contains("is not deliverable"),
        "{err}"
    );
    // A host-c-only principal in the wrong node's slice is refused there.
    let mut foreign = base.clone();
    foreign["allow"]["node-a"]["bonly"] = json!([]);
    let out = fleet(&dir, &foreign);
    assert!(String::from_utf8_lossy(&out.stderr).contains("node node-a:"));
    // A ref to a node outside the fleet, and a label no node can reach.
    let mut ghost = base.clone();
    ghost["models"]["ghost"] = json!({"node-z": ["m"]});
    ghost["labels"]["ghost-high"] = json!({"name": "x", "group": "ghost", "effort": "high", "targets": [{"node": "node-z", "id": "m"}]});
    let out = fleet(&dir, &ghost);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("not a fleet node") && err.contains("no target reachable"),
        "{err}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fleet_mode_maps_a_chain_to_its_destination_by_peer_baseurl() {
    let dir = fleet_repo("policy-chain");
    // node-c: chained (upstream-gateway at node-a's address as node-b's config names it).
    let c = json!({"host": "127.0.0.1", "port": 0, "nodeName": "node-c",
        "providers": [{"name": "claude-local", "type": "anthropic", "credential": "upstream-gateway",
            "apiKeyEnv": "PK_C", "baseurl": "http://127.0.0.3:4813"}]});
    let r = dir.join("router/nodes");
    std::fs::write(r.join("node-c.gateway.config.json"), c.to_string()).unwrap();
    let ccat = json!({"schema": "model-catalog-v1", "providers": {"claude-local": {"models": [{"id": "qwen-a"}]}}});
    std::fs::write(r.join("node-c.catalog.json"), ccat.to_string()).unwrap();
    std::fs::write(
        r.join("node-c.utility.json"),
        json!({"schema": "model-utility-v1", "providers": {}}).to_string(),
    )
    .unwrap();
    let pol = json!({"schema": "serving-policy-v1",
        "models": {"qwen": {"node-a": ["qwen-a"]}},
        "labels": {"qwen-high": {"name": "x", "group": "qwen", "effort": "high",
            "targets": [{"node": "node-a", "id": "qwen-a"}]}}});
    let out = fleet(&dir, &pol);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------- shipped files (shape only)

#[test]
fn shipped_catalogs_parse_with_the_unchanged_catalog_schema_and_the_shipped_policy_is_fleet_valid()
{
    let r = repo().join("router");
    let mut cats = vec![r.join("catalog/catalog.json")];
    cats.extend(
        json_files(&r.join("nodes"))
            .into_iter()
            .filter(|p| p.to_string_lossy().ends_with(".catalog.json")),
    );
    for c in cats {
        let f: Result<CatalogFile, _> = serde_json::from_slice(&std::fs::read(&c).unwrap());
        assert!(f.is_ok(), "{}: {:?}", c.display(), f.err());
    }
    let shipped = r.join("catalog/serving-policy.json");
    let lines = policy::check_fleet(&repo(), &shipped).unwrap();
    assert_eq!(lines.len(), policy::fleet_nodes(&repo()).unwrap().len());
}
