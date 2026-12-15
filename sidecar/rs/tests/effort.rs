//! Effort resolution: suffix -> output_config.effort ->
//! thinking disabled -> family default, and never an error.

use codex_sidecar::protocol::{parse_model_id, resolve_effort, Effort, EffortSource};
use codex_sidecar::request::Request;
use serde_json::{json, Value};

fn resolve(id: &str, body: Value) -> Effort {
    resolve_effort(parse_model_id(id).as_ref(), &Request::parse(body).unwrap())
}

fn eff(e: &str, src: &'static str) -> Effort {
    let effort_source = [
        EffortSource::Suffix,
        EffortSource::Request,
        EffortSource::Default,
    ]
    .into_iter()
    .find(|s| s.as_str() == src)
    .expect("known effort source");
    Effort {
        effort: Some(e.into()),
        effort_source,
    }
}

#[test]
fn explicit_suffix_beats_conflicting_output_config_effort() {
    assert_eq!(
        resolve(
            "gpt-5.6-sol-low",
            json!({"output_config": {"effort": "high"}})
        ),
        eff("low", "suffix")
    );
    assert_eq!(
        resolve(
            "gpt-5.6-luna-high",
            json!({"output_config": {"effort": "low"}, "thinking": {"type": "disabled"}})
        ),
        eff("high", "suffix")
    );
    assert_eq!(
        resolve(
            "codex-b/gpt-5.6-sol-low",
            json!({"output_config": {"effort": "max"}})
        ),
        eff("low", "suffix")
    );
}

#[test]
fn bare_id_takes_request_effort_with_max_xhigh_folded() {
    for (want, effort) in [
        ("low", "low"),
        ("medium", "medium"),
        ("high", "high"),
        ("max", "high"),
        ("xhigh", "high"),
    ] {
        assert_eq!(
            resolve("gpt-5.6-sol", json!({"output_config": {"effort": want}})),
            eff(effort, "request"),
            "{want}"
        );
    }
}

#[test]
fn thinking_disabled_floors_bare_id_at_low() {
    assert_eq!(
        resolve("gpt-5.6-sol", json!({"thinking": {"type": "disabled"}})),
        eff("low", "request")
    );
    assert_eq!(
        resolve(
            "gpt-5.6-sol",
            json!({"output_config": {"effort": "high"}, "thinking": {"type": "disabled"}})
        ),
        eff("high", "request")
    );
}

#[test]
fn bare_id_with_no_effort_field_keeps_family_default() {
    assert_eq!(resolve("gpt-5.6-luna", json!({})), eff("low", "default"));
    assert_eq!(resolve("gpt-5.6-sol", json!({})), eff("medium", "default"));
    assert_eq!(resolve("gpt-6-astra", json!({})), eff("medium", "default"));
    assert_eq!(resolve("gpt-6-sol", json!({})), eff("medium", "default"));
    assert_eq!(resolve("gpt-6.1-sol", json!({})), eff("medium", "default"));
    assert_eq!(resolve("gpt-6.2-sol", json!({})), eff("medium", "default"));
    assert_eq!(resolve("gpt-6.2-astra", json!({})), eff("low", "default"));
    assert_eq!(resolve("gpt-6.1-terra", json!({})), eff("low", "default"));
    assert_eq!(resolve("gpt-6-luna", json!({})), eff("low", "default"));
    assert_eq!(
        resolve(
            "gpt-5.6-sol",
            json!({"thinking": {"type": "adaptive", "display": "omitted"}})
        ),
        eff("medium", "default")
    );
}

#[test]
fn unrecognised_effort_value_falls_to_default() {
    for bad in [
        json!("ultra"),
        json!("none"),
        json!(""),
        json!("HIGH"),
        json!(3),
        Value::Null,
        json!({}),
    ] {
        assert_eq!(
            resolve("gpt-5.6-sol", json!({"output_config": {"effort": bad}})),
            eff("medium", "default"),
            "{bad}"
        );
    }
    assert_eq!(
        resolve("gpt-5.6-sol", json!({"output_config": null})),
        eff("medium", "default")
    );
}

#[test]
fn thinking_enabled_budget_falls_to_default() {
    assert_eq!(
        resolve(
            "gpt-5.6-sol",
            json!({"thinking": {"type": "enabled", "budget_tokens": 512}})
        ),
        eff("medium", "default")
    );
    assert_eq!(
        resolve(
            "gpt-5.6-luna",
            json!({"thinking": {"type": "enabled", "budget_tokens": 24000}})
        ),
        eff("low", "default")
    );
    assert_eq!(
        resolve(
            "gpt-5.6-luna",
            json!({"thinking": {"type": "enabled", "budget_tokens": 512}, "output_config": {"effort": "high"}})
        ),
        eff("high", "request")
    );
}

// ---- native effort against a discovered model list ----

use codex_sidecar::protocol::{
    clamp_effort, model_caps_of, parse_model_id_in, resolve_effort_in, ModelCaps, ModelList,
};

fn caps(default: &'static str, efforts: &[&'static str]) -> ModelCaps {
    ModelCaps {
        default,
        efforts: efforts.to_vec(),
    }
}

fn with_caps(id: &str, c: &ModelCaps, body: Value) -> (Effort, Option<String>) {
    let mut l = ModelList::new();
    l.insert(
        id.rsplit_once('/')
            .map_or(id, |(_, b)| b)
            .trim_end_matches("-low")
            .into(),
        c.clone(),
    );
    let p = parse_model_id_in(id, Some(&l));
    resolve_effort_in(p.as_ref(), &Request::parse(body).unwrap(), Some(c))
}

#[test]
fn discovered_xhigh_and_max_pass_through() {
    let c = caps("medium", &["low", "medium", "high", "xhigh", "max"]);
    for e in ["xhigh", "max", "low"] {
        assert_eq!(
            with_caps("gpt-6.2-sol", &c, json!({"output_config": {"effort": e}})),
            (eff(e, "request"), None)
        );
    }
}

#[test]
fn discovered_set_clamps_down_never_up() {
    let c = caps("medium", &["low", "medium", "high"]);
    assert_eq!(
        with_caps(
            "gpt-6-luna",
            &c,
            json!({"output_config": {"effort": "max"}})
        ),
        (eff("high", "request"), Some("max".into()))
    );
    let gap = caps("high", &["high", "max"]);
    assert_eq!(clamp_effort("xhigh", &gap), "high");
    assert_eq!(
        clamp_effort("medium", &gap),
        "high",
        "none below: the lowest listed level"
    );
    let suffixed = with_caps(
        "gpt-6-luna-low",
        &caps("high", &["medium", "high"]),
        json!({}),
    );
    assert_eq!(suffixed, (eff("medium", "suffix"), Some("low".into())));
}

#[test]
fn discovered_default_replaces_the_table_default() {
    // the table says gpt-6-luna is low; the listed default is medium
    let c = caps("medium", &["low", "medium", "high", "xhigh", "max"]);
    assert_eq!(
        with_caps("gpt-6-luna", &c, json!({})),
        (eff("medium", "default"), None)
    );
    // thinking disabled stays low
    assert_eq!(
        with_caps("gpt-6-luna", &c, json!({"thinking": {"type": "disabled"}})),
        (eff("low", "request"), None)
    );
}

#[test]
fn no_discovered_list_is_the_fallback_exactly() {
    for (e, want) in [("xhigh", "high"), ("max", "high"), ("medium", "medium")] {
        let body = json!({"output_config": {"effort": e}});
        let p = parse_model_id("gpt-6.2-sol");
        assert_eq!(
            resolve_effort_in(p.as_ref(), &Request::parse(body.clone()).unwrap(), None),
            (eff(want, "request"), None)
        );
        assert_eq!(resolve("gpt-6.2-sol", body), eff(want, "request"));
    }
    assert_eq!(resolve("gpt-6-luna", json!({})), eff("low", "default"));
    assert_eq!(resolve("gpt-6.3-astra", json!({})), eff("low", "default"));
}

#[test]
fn model_list_entries_filter_to_the_request_vocabulary() {
    let e = json!({"id": "gpt-6.3-astra", "defaultReasoningEffort": "low", "supportedReasoningEfforts": [
        {"reasoningEffort": "persistent"}, {"reasoningEffort": "max"}, {"reasoningEffort": "low"}, {"reasoningEffort": "ultra"}, {"reasoningEffort": "none"}]});
    assert_eq!(
        model_caps_of(&e).unwrap(),
        Some(("gpt-6.3-astra".into(), caps("low", &["low", "max"])))
    );
    let off = json!({"id": "m", "defaultReasoningEffort": "ultra", "supportedReasoningEfforts": [{"reasoningEffort": "low"}]});
    assert_eq!(
        model_caps_of(&off).unwrap(),
        None,
        "a default outside the set leaves it unlisted"
    );
    let empty = json!({"id": "m", "defaultReasoningEffort": "ultra", "supportedReasoningEfforts": [{"reasoningEffort": "ultra"}]});
    assert_eq!(model_caps_of(&empty).unwrap(), None);
    assert!(model_caps_of(&json!({"id": 3})).is_err());
    // a discovered-only id parses, with and without a suffix; an unknown one does not
    let mut l = ModelList::new();
    l.insert("gpt-7-nova".into(), caps("medium", &["low", "medium"]));
    assert_eq!(
        parse_model_id_in("codex-a/gpt-7-nova", Some(&l))
            .unwrap()
            .effort,
        "medium"
    );
    assert_eq!(
        parse_model_id_in("gpt-7-nova-low", Some(&l))
            .unwrap()
            .effort_source,
        EffortSource::Suffix
    );
    assert!(parse_model_id_in("gpt-7-other", Some(&l)).is_none());
    assert!(parse_model_id("gpt-7-nova").is_none());
}
