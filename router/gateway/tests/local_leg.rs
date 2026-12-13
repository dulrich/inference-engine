//! Local leg: the 0007/0009/0010 cases, the system-merge edge cases, a paused-time keepalive
//! test, and the context-overflow exception to 0003 (pure functions, then gateway cases against
//! a raw-socket loopback upstream that writes each scripted chunk as its own TCP write).

mod common;

use bytes::Bytes;
use common::{start, Spec, KEY};
use futures_util::StreamExt;
use inference_router::config::{
    Credential, EffortKwargs, Kind, MaxOutputTokens, NativeEffort, Provider,
};
use inference_router::local_leg::{
    apply_effort_kwargs, apply_max_tokens_clamp, derive_effort_level, keepalive,
    merge_system_messages, transform_body, transform_body_with, wrap_stream, LocalLegContext,
    KEEPALIVE_INTERVAL, PING_FRAME,
};
use inference_router::local_leg::{overflow_from_body, overflow_from_error, FrameGate};
use inference_router::relay::{ByteStream, Route};
use serde_json::{json, Value};
use std::io;
use std::sync::Arc;
use std::time::Duration;

const M: &str = "qwen38-27b-iq3s";

fn typed(v: Value) -> EffortKwargs {
    serde_json::from_value(v).unwrap()
}

fn four_rows() -> EffortKwargs {
    typed(json!({ M: {
        "low": {"reasoning_effort": "low"},
        "medium": {"reasoning_effort": "medium"},
        "high": {"reasoning_effort": "high"},
        "disabled": {"enable_thinking": false}
    }}))
}

fn six_rows() -> EffortKwargs {
    typed(json!({ M: {
        "low": {"reasoning_effort": "low"},
        "medium": {"reasoning_effort": "low"},
        "high": {"reasoning_effort": "medium"},
        "xhigh": {"reasoning_effort": "xhigh"},
        "max": {"reasoning_effort": "xhigh"},
        "disabled": {"enable_thinking": false}
    }}))
}

fn effort(map: &EffortKwargs, body: Value) -> Value {
    let mut b = body;
    apply_effort_kwargs(&mut b, map, M);
    b
}

fn clamp(body: Value, cap: Value) -> Value {
    let mut b = body;
    apply_max_tokens_clamp(
        &mut b,
        &MaxOutputTokens::from([(M.into(), cap.as_u64().unwrap())]),
        M,
    );
    b
}

fn ctx(route: Route, streaming: bool) -> LocalLegContext {
    LocalLegContext {
        provider: Arc::new(Provider {
            name: "claude-local".into(),
            kind: Kind::OpenAiChat,
            credential: Credential::ProviderKey,
            apikey: None,
            baseurl: None,
            models: vec![M.into()],
            native_messages: true,
            credentialed: true,
            effort_kwargs: six_rows(),
            native_effort: NativeEffort::new(),
            max_output_tokens: MaxOutputTokens::from([(M.into(), 32000)]),
            sidecar: false,
        }),
        model: M.into(),
        route,
        streaming,
    }
}

fn eff(e: &str) -> Value {
    json!({"output_config": {"effort": e}})
}

// ---- 0007 / 0009 derivation ---------------------------------------------------------------

#[test]
fn maps_output_config_effort_low_medium_high_onto_themselves() {
    for l in ["low", "medium", "high"] {
        assert_eq!(derive_effort_level(&eff(l)), Some(l));
    }
}

#[test]
fn derives_max_and_xhigh_as_their_own_levels_case_and_whitespace_insensitively() {
    assert_eq!(derive_effort_level(&eff(" MAX ")), Some("max"));
    assert_eq!(derive_effort_level(&eff("XHigh")), Some("xhigh"));
}

#[test]
fn derives_disabled_from_thinking_type_ahead_of_any_effort() {
    let b = json!({"thinking": {"type": "disabled"}, "output_config": {"effort": "high"}});
    assert_eq!(derive_effort_level(&b), Some("disabled"));
}

#[test]
fn derives_no_level_from_adaptive_absent_or_unknown_intent() {
    assert_eq!(
        derive_effort_level(&json!({"thinking": {"type": "adaptive"}})),
        None
    );
    assert_eq!(derive_effort_level(&json!({})), None);
    assert_eq!(derive_effort_level(&eff("none")), None);
}

#[test]
fn maps_thinking_budget_tokens_at_the_documented_cut_points() {
    let b = |n: i64| json!({"thinking": {"type": "enabled", "budget_tokens": n}});
    assert_eq!(derive_effort_level(&b(1024)), Some("low"));
    assert_eq!(derive_effort_level(&b(2047)), Some("low"));
    assert_eq!(derive_effort_level(&b(2048)), Some("medium"));
    assert_eq!(derive_effort_level(&b(8191)), Some("medium"));
    assert_eq!(derive_effort_level(&b(8192)), Some("high"));
    assert_eq!(derive_effort_level(&b(64000)), Some("high"));
}

#[test]
fn ignores_a_non_numeric_or_absent_budget_on_thinking_enabled() {
    let b = json!({"thinking": {"type": "enabled", "budget_tokens": "1024"}});
    assert_eq!(derive_effort_level(&b), None);
    assert_eq!(
        derive_effort_level(&json!({"thinking": {"type": "enabled"}})),
        None
    );
}

#[test]
fn prefers_an_explicit_effort_over_the_budget_table() {
    let b = json!({"thinking": {"type": "enabled", "budget_tokens": 1024}, "output_config": {"effort": "high"}});
    assert_eq!(derive_effort_level(&b), Some("high"));
}

// ---- 0007 / 0009 application ----------------------------------------------------------------

#[test]
fn merges_the_mapped_kwargs_for_each_level() {
    let m = four_rows();
    assert_eq!(
        effort(&m, eff("low"))["chat_template_kwargs"],
        json!({"reasoning_effort": "low"})
    );
    assert_eq!(
        effort(&m, eff("high"))["chat_template_kwargs"],
        json!({"reasoning_effort": "high"})
    );
    let d = effort(&m, json!({"thinking": {"type": "disabled"}}));
    assert_eq!(d["chat_template_kwargs"], json!({"enable_thinking": false}));
}

#[test]
fn leaves_the_rest_of_the_body_including_the_model_id_untouched() {
    let b = transform_body(
        json!({"model": M, "max_tokens": 9, "output_config": {"effort": "low"}}),
        &ctx(Route::Messages, false),
    );
    assert_eq!(b["model"], M);
    assert_eq!(b["max_tokens"], 9);
    assert!(b.get("output_config").is_none());
}

#[test]
fn is_a_no_op_without_a_map_for_an_unmapped_model_and_for_an_omitted_level() {
    let b = eff("low");
    assert_eq!(effort(&EffortKwargs::new(), b.clone()), b);
    let mut c = b.clone();
    apply_effort_kwargs(&mut c, &four_rows(), "other-model");
    assert_eq!(c, b);
    let partial = typed(json!({ M: {"high": {"reasoning_effort": "high"}}}));
    assert_eq!(effort(&partial, b.clone()), b);
}

#[test]
fn lets_keys_already_on_the_body_win_deeply() {
    let m = typed(json!({ M: {"low": {"reasoning_effort": "low", "nested": {"a": 1, "b": 2}}}}));
    let b = json!({"output_config": {"effort": "low"}, "chat_template_kwargs": {"reasoning_effort": "medium", "nested": {"b": 9}}});
    assert_eq!(
        effort(&m, b)["chat_template_kwargs"],
        json!({"reasoning_effort": "medium", "nested": {"a": 1, "b": 9}})
    );
}

#[test]
fn uses_the_exact_xhigh_and_max_rows_when_the_model_declares_them() {
    let m = typed(
        json!({ M: {"high": {"reasoning_effort": "high"}, "xhigh": {"reasoning_effort": "xhigh"}, "max": {"reasoning_effort": "max"}}}),
    );
    assert_eq!(
        effort(&m, eff("xhigh"))["chat_template_kwargs"]["reasoning_effort"],
        "xhigh"
    );
    assert_eq!(
        effort(&m, eff("max"))["chat_template_kwargs"]["reasoning_effort"],
        "max"
    );
}

#[test]
fn falls_back_to_the_high_row_for_xhigh_max_on_a_map_that_declares_neither() {
    let m = four_rows();
    assert_eq!(
        effort(&m, eff("xhigh"))["chat_template_kwargs"]["reasoning_effort"],
        "high"
    );
    assert_eq!(
        effort(&m, eff("max"))["chat_template_kwargs"]["reasoning_effort"],
        "high"
    );
}

#[test]
fn never_falls_back_for_a_level_that_is_not_xhigh_max() {
    let m = typed(json!({ M: {"high": {"reasoning_effort": "high"}}}));
    for l in ["low", "medium"] {
        assert!(effort(&m, eff(l)).get("chat_template_kwargs").is_none());
    }
    assert!(effort(&m, json!({"thinking": {"type": "disabled"}}))
        .get("chat_template_kwargs")
        .is_none());
}

#[test]
fn is_still_a_passthrough_for_xhigh_max_when_the_map_declares_no_high_row_either() {
    let m = typed(json!({ M: {"low": {"reasoning_effort": "low"}}}));
    assert_eq!(effort(&m, eff("max")), eff("max"));
}

#[test]
fn carries_the_six_row_total_map_through() {
    let m = six_rows();
    let want = [
        ("low", "low"),
        ("medium", "low"),
        ("high", "medium"),
        ("xhigh", "xhigh"),
        ("max", "xhigh"),
    ];
    for (l, kw) in want {
        assert_eq!(
            effort(&m, eff(l))["chat_template_kwargs"]["reasoning_effort"],
            kw,
            "{l}"
        );
    }
}

// ---- 0010 clamp ------------------------------------------------------------------------------

#[test]
fn clamps_a_request_above_the_declared_cap() {
    assert_eq!(
        clamp(json!({"max_tokens": 32000}), json!(8192))["max_tokens"],
        8192
    );
}

#[test]
fn passes_a_budget_at_or_below_the_cap_through_and_never_raises_it() {
    assert_eq!(
        clamp(json!({"max_tokens": 256}), json!(8192)),
        json!({"max_tokens": 256})
    );
    assert_eq!(
        clamp(json!({"max_tokens": 8192}), json!(8192)),
        json!({"max_tokens": 8192})
    );
}

#[test]
fn sends_the_declared_cap_when_the_request_carries_no_budget() {
    assert_eq!(clamp(json!({}), json!(8192))["max_tokens"], 8192);
    assert_eq!(
        clamp(json!({"max_tokens": null}), json!(8192))["max_tokens"],
        8192
    );
}

#[test]
fn leaves_a_present_but_unreadable_budget_alone() {
    assert_eq!(
        clamp(json!({"max_tokens": "32000"}), json!(8192))["max_tokens"],
        "32000"
    );
    assert_eq!(
        clamp(json!({"max_tokens": -5}), json!(8192))["max_tokens"],
        -5
    );
}

#[test]
fn clamp_is_idempotent_and_leaves_other_keys_untouched() {
    let once = clamp(
        json!({"max_tokens": 64000, "stream": true, "model": M}),
        json!(8192),
    );
    assert_eq!(clamp(once.clone(), json!(8192)), once);
    assert_eq!(
        once,
        json!({"max_tokens": 8192, "stream": true, "model": M})
    );
}

#[test]
fn clamp_is_a_no_op_without_a_map_or_for_an_omitted_model() {
    let b = json!({"max_tokens": 64000});
    let mut c = b.clone();
    apply_max_tokens_clamp(&mut c, &MaxOutputTokens::new(), M);
    assert_eq!(c, b);
    apply_max_tokens_clamp(&mut c, &MaxOutputTokens::from([("other".into(), 10)]), M);
    assert_eq!(c, b);
}

// ---- system-message merge --------------------------------------------------------------------

fn merged(body: Value) -> Value {
    let mut b = body;
    merge_system_messages(&mut b);
    b
}

#[test]
fn trailing_system_folds_into_the_preceding_user_turn_in_order() {
    let b = merged(
        json!({"system": "top", "messages": [{"role": "user", "content": "question"}, {"role": "system", "content": "late reminder"}]}),
    );
    assert_eq!(b["system"], "top");
    assert_eq!(
        b["messages"],
        json!([{"role": "user", "content": [{"type": "text", "text": "question"}, {"type": "text", "text": "late reminder"}]}])
    );
}

#[test]
fn consecutive_system_messages_all_land_in_order_with_block_content() {
    let b = merged(json!({"messages": [
        {"role": "user", "content": [{"type": "text", "text": "q"}]},
        {"role": "system", "content": [{"type": "text", "text": "s1"}]},
        {"role": "system", "content": "s2"}
    ]}));
    let texts: Vec<&str> = b["messages"][0]["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, ["q", "s1", "s2"]);
    assert_eq!(b["messages"].as_array().unwrap().len(), 1);
}

#[test]
fn leading_system_messages_fold_into_top_level_system() {
    let b = merged(
        json!({"system": "top", "messages": [{"role": "system", "content": "a"}, {"role": "system", "content": "b"}, {"role": "user", "content": "q"}]}),
    );
    assert_eq!(b["system"], "top\n\na\n\nb");
    assert_eq!(b["messages"], json!([{"role": "user", "content": "q"}]));
    let c = merged(
        json!({"messages": [{"role": "system", "content": "only"}, {"role": "user", "content": "q"}]}),
    );
    assert_eq!(c["system"], "only");
    let d = merged(
        json!({"system": [{"type": "text", "text": "t"}], "messages": [{"role": "system", "content": "x"}, {"role": "user", "content": "q"}]}),
    );
    assert_eq!(
        d["system"],
        json!([{"type": "text", "text": "t"}, {"type": "text", "text": "x"}])
    );
}

#[test]
fn system_after_an_assistant_turn_prepends_to_the_next_user_turn() {
    let b = merged(json!({"messages": [
        {"role": "user", "content": "q"}, {"role": "assistant", "content": "a"},
        {"role": "system", "content": "s"}, {"role": "user", "content": "q2"}
    ]}));
    assert_eq!(
        b["messages"][2],
        json!({"role": "user", "content": [{"type": "text", "text": "s"}, {"type": "text", "text": "q2"}]})
    );
    assert_eq!(b["messages"].as_array().unwrap().len(), 3);
}

#[test]
fn trailing_system_after_an_assistant_turn_becomes_a_user_turn() {
    let b = merged(
        json!({"messages": [{"role": "user", "content": "q"}, {"role": "assistant", "content": "a"}, {"role": "system", "content": "s"}]}),
    );
    assert_eq!(
        b["messages"][2],
        json!({"role": "user", "content": [{"type": "text", "text": "s"}]})
    );
}

#[test]
fn a_body_without_inner_system_messages_is_untouched() {
    let b = json!({"system": "x", "messages": [{"role": "user", "content": "q"}]});
    assert_eq!(merged(b.clone()), b);
}

// ---- body transform --------------------------------------------------------------------------

#[test]
fn transform_applies_merge_effort_and_clamp_on_messages() {
    let b = json!({"model": M, "max_tokens": 64000, "output_config": {"effort": "max"}, "messages": [{"role": "user", "content": "q"}, {"role": "system", "content": "s"}]});
    let out = transform_body(b, &ctx(Route::Messages, false));
    assert_eq!(out["max_tokens"], 32000);
    assert_eq!(
        out["chat_template_kwargs"],
        json!({"reasoning_effort": "xhigh"})
    );
    assert_eq!(out["messages"].as_array().unwrap().len(), 1);
}

#[test]
fn count_tokens_gets_merge_and_effort_but_not_the_clamp() {
    let b = json!({"model": M, "thinking": {"type": "disabled"}, "messages": [{"role": "user", "content": "q"}, {"role": "system", "content": "s"}]});
    let out = transform_body(b, &ctx(Route::CountTokens, false));
    assert!(out.get("max_tokens").is_none());
    assert_eq!(
        out["chat_template_kwargs"],
        json!({"enable_thinking": false})
    );
    assert_eq!(out["messages"].as_array().unwrap().len(), 1);
}

// ---- output_config.effort removal -----------------------------------------------------------

const ROUTES: [Route; 2] = [Route::Messages, Route::CountTokens];

fn no_row_ctx(route: Route) -> LocalLegContext {
    let mut c = ctx(route, false);
    let mut p = (*c.provider).clone();
    p.effort_kwargs = EffortKwargs::new();
    c.provider = Arc::new(p);
    c
}

#[test]
fn effort_with_a_mapped_row_merges_kwargs_and_drops_the_field() {
    for r in ROUTES {
        let out = transform_body(eff("low"), &ctx(r, false));
        assert_eq!(
            out["chat_template_kwargs"],
            json!({"reasoning_effort": "low"})
        );
        assert!(out.get("output_config").is_none(), "{r:?}");
    }
}

#[test]
fn effort_without_a_row_still_drops_the_field() {
    for r in ROUTES {
        let out = transform_body(eff("high"), &no_row_ctx(r));
        assert!(out.get("chat_template_kwargs").is_none(), "{r:?}");
        assert!(out.get("output_config").is_none(), "{r:?}");
    }
}

#[test]
fn an_unknown_effort_level_adds_no_kwargs_and_drops_the_field() {
    for r in ROUTES {
        let out = transform_body(eff("ludicrous"), &ctx(r, false));
        assert!(out.get("chat_template_kwargs").is_none(), "{r:?}");
        assert!(out.get("output_config").is_none(), "{r:?}");
    }
}

#[test]
fn other_output_config_keys_survive_and_thinking_is_forwarded() {
    for r in ROUTES {
        let thinking = json!({"type": "enabled", "budget_tokens": 1024});
        let b = json!({"thinking": thinking, "output_config": {"effort": "high", "format": {"type": "json"}}});
        let out = transform_body(b, &ctx(r, false));
        assert_eq!(
            out["output_config"],
            json!({"format": {"type": "json"}}),
            "{r:?}"
        );
        assert_eq!(out["thinking"], thinking, "{r:?}");
    }
}

// ---- keepalive -------------------------------------------------------------------------------

// Real time with a scaled-down interval (tokio `test-util` is a dev-dependency, but this test
// keeps the real clock). 15 s itself is pinned by the harness case.
// ---- effortDelivery: output_config (native fields) ---------------------------------------

/// A synthesized native map whose words differ from the caller's (audit E1): a pass-through
/// implementation delivers the caller's word and fails.
fn native_ctx(route: Route) -> LocalLegContext {
    let rows = typed(json!({ M: {
        "low": {"reasoning_effort": "medium"},
        "medium": {"reasoning_effort": "low"},
        "high": {"reasoning_effort": "max"},
        "xhigh": {"reasoning_effort": "high"},
        "max": {"reasoning_effort": "xhigh"},
        "disabled": {"enable_thinking": false}
    }}));
    let mut c = ctx(route, false);
    let mut p = (*c.provider).clone();
    p.effort_kwargs = rows;
    p.native_effort = NativeEffort::from([M.to_string()]);
    c.provider = Arc::new(p);
    c
}

/// Messages and CountTokens upstream bodies, asserted identical apart from the clamp.
fn native_pair(body: Value, forced: Option<&str>) -> (Value, Option<&'static str>) {
    let kwargs = body.get("chat_template_kwargs").cloned();
    let (m, d) = transform_body_with(body.clone(), &native_ctx(Route::Messages), forced);
    let (mut c, dc) = transform_body_with(body, &native_ctx(Route::CountTokens), forced);
    assert_eq!(d, dc);
    c["max_tokens"] = m["max_tokens"].clone();
    assert_eq!(m, c, "messages and count_tokens differ beyond the clamp");
    assert_eq!(
        m.get("chat_template_kwargs").cloned(),
        kwargs,
        "never injected: {m}"
    );
    (m, d)
}

fn adaptive(e: &str) -> Value {
    json!({"model": M, "max_tokens": 64000, "thinking": {"type": "adaptive"}, "output_config": {"effort": e}})
}

fn enabled(e: &str) -> Value {
    json!({"model": M, "thinking": {"type": "enabled", "budget_tokens": 31999}, "output_config": {"effort": e}})
}

#[test]
fn native_mode_translates_derived_levels_through_the_row_on_the_adaptive_shape() {
    for (caller, word) in [
        ("medium", "low"),
        ("max", "xhigh"),
        ("low", "medium"),
        ("high", "max"),
    ] {
        let (b, d) = native_pair(adaptive(caller), None);
        assert_eq!(b["output_config"], json!({"effort": word}), "{caller}");
        assert_eq!(b["thinking"], json!({"type": "adaptive"}));
        assert_eq!(b["max_tokens"], json!(32000));
        assert_eq!(d, None, "derived levels are not telemetry-delivered");
    }
}

#[test]
fn native_mode_keeps_the_31999_budget_on_the_enabled_shape() {
    for (caller, word) in [("medium", "low"), ("max", "xhigh")] {
        let (b, _) = native_pair(enabled(caller), None);
        assert_eq!(b["output_config"], json!({"effort": word}));
        assert_eq!(
            b["thinking"],
            json!({"type": "enabled", "budget_tokens": 31999})
        );
    }
    // Budget-derived level (31999 -> high) is delivered explicitly; the budget survives.
    let (b, _) = native_pair(
        json!({"thinking": {"type": "enabled", "budget_tokens": 31999}}),
        None,
    );
    assert_eq!(b["output_config"], json!({"effort": "max"}));
    assert_eq!(b["thinking"]["budget_tokens"], json!(31999));
}

#[test]
fn native_mode_label_level_wins_over_caller_fields_and_reports_delivery() {
    let mut body = enabled("low");
    body["chat_template_kwargs"] = json!({"enable_thinking": true});
    let (b, d) = native_pair(body, Some("medium"));
    assert_eq!(d, Some("medium"));
    assert_eq!(b["output_config"], json!({"effort": "low"}));
    assert_eq!(b["thinking"]["budget_tokens"], json!(31999));
    // Caller kwargs are left as is (the native route ignores them); nothing is injected.
    let mut body = adaptive("max");
    body["chat_template_kwargs"] = json!({"x": 1});
    let (m, _) = transform_body_with(body, &native_ctx(Route::Messages), Some("max"));
    assert_eq!(m["chat_template_kwargs"], json!({"x": 1}));
    assert_eq!(m["output_config"], json!({"effort": "xhigh"}));
}

#[test]
fn native_mode_level_row_overrides_a_caller_thinking_disabled() {
    let body =
        json!({"thinking": {"type": "disabled"}, "output_config": {"effort": "high", "other": 1}});
    let (b, d) = native_pair(body, Some("xhigh"));
    assert_eq!(d, Some("xhigh"));
    assert!(b.get("thinking").is_none(), "{b}");
    assert_eq!(b["output_config"], json!({"effort": "high", "other": 1}));
}

#[test]
fn native_mode_disabled_row_sets_thinking_disabled_and_drops_effort() {
    let body = json!({"thinking": {"type": "Disabled", "budget_tokens": 31999}, "output_config": {"effort": "max"}});
    let (b, _) = native_pair(body, None);
    assert_eq!(b["thinking"], json!({"type": "disabled"}));
    assert!(b.get("output_config").is_none(), "{b}");
}

#[test]
fn native_mode_without_a_level_strips_caller_effort_and_an_underived_budget() {
    let (b, _) = native_pair(
        json!({"thinking": {"type": "adaptive"}, "output_config": {"effort": "maximum"}}),
        None,
    );
    assert!(b.get("output_config").is_none(), "{b}");
    assert_eq!(b["thinking"], json!({"type": "adaptive"}));
    for t in [
        json!({"type": "enabled", "budget_tokens": "9000"}),
        json!({"type": "adaptive", "budget_tokens": 9000}),
    ] {
        let (b, _) = native_pair(json!({"thinking": t}), None);
        assert!(b["thinking"].get("budget_tokens").is_none(), "{b}");
        assert!(b.get("output_config").is_none(), "{b}");
    }
    let (b, _) = native_pair(json!({"messages": []}), None);
    assert!(
        b.get("thinking").is_none() && b.get("output_config").is_none(),
        "{b}"
    );
}

#[test]
fn default_mode_still_merges_kwargs_on_both_routes() {
    let (m, _) = transform_body_with(adaptive("medium"), &ctx(Route::Messages, false), None);
    let (c, _) = transform_body_with(adaptive("medium"), &ctx(Route::CountTokens, false), None);
    for b in [&m, &c] {
        assert_eq!(
            b["chat_template_kwargs"],
            json!({"reasoning_effort": "low"})
        );
        assert!(b.get("output_config").is_none());
    }
}

#[tokio::test]
async fn keepalive_pings_after_silence_repeating_and_passes_bytes_through() {
    let tick = Duration::from_millis(100);
    let a = futures_util::stream::iter(vec![Ok::<_, io::Error>(Bytes::from_static(b"a"))]);
    let b = futures_util::stream::once(async move {
        tokio::time::sleep(tick * 2 + tick / 2).await;
        Ok(Bytes::from_static(b"b"))
    });
    let upstream: ByteStream = Box::pin(a.chain(b));
    let s = keepalive(upstream, tick);
    let got: Vec<Bytes> = s.map(|r| r.unwrap()).collect().await;
    let ping = Bytes::from_static(PING_FRAME);
    let want = vec![
        Bytes::from_static(b"a"),
        ping.clone(),
        ping,
        Bytes::from_static(b"b"),
    ];
    assert_eq!(got, want);
    assert_eq!(PING_FRAME, b"event: ping\ndata: {\"type\":\"ping\"}\n\n");
    assert_eq!(KEEPALIVE_INTERVAL, Duration::from_secs(15));
    // Non-streaming and count_tokens are never wrapped.
    let quiet: ByteStream = Box::pin(futures_util::stream::once(async move {
        tokio::time::sleep(tick * 2).await;
        Ok(Bytes::from_static(b"z"))
    }));
    let n = wrap_stream(quiet, &ctx(Route::Messages, false))
        .count()
        .await;
    assert_eq!(n, 1);
    // Fast frames never ping.
    let fast: ByteStream = Box::pin(futures_util::stream::iter(
        (0..3).map(|_| Ok(Bytes::from_static(b"x"))),
    ));
    let all: Vec<_> = keepalive(fast, Duration::from_secs(15)).collect().await;
    assert_eq!(all.len(), 3);
}

// ---- context overflow -> prompt-too-long (named exception to 0003) ------------------------

/// The wire bytes captured from the serving llama (`nemotron-4b`, n_ctx 131072, 2026-12-12):
/// HTTP 200 + application/json for both the plain and the `stream:true` request (status as
/// served; the source pins 400, which the gateway also handles).
const CAPTURED: &str = r#"{"error":{"code":400,"message":"request (240018 tokens) exceeds the available context size (131072 tokens), try increasing it","type":"exceed_context_size_error","n_prompt_tokens":240018,"n_ctx":131072}}"#;
const PTL: &str = "prompt is too long: 240018 tokens > 131072 maximum";

fn overflow_obj(n: u64, m: u64) -> String {
    format!(
        r#"{{"error":{{"code":400,"message":"request ({n} tokens) exceeds the available context size ({m} tokens), try increasing it","type":"exceed_context_size_error","n_prompt_tokens":{n},"n_ctx":{m}}}}}"#
    )
}

#[test]
fn overflow_numbers_prefer_structure_floor_n_at_m_plus_one_and_fall_back_to_the_message() {
    let msg = |b: &str| overflow_from_body(b.as_bytes()).unwrap().message;
    assert_eq!(msg(CAPTURED), PTL);
    // llama rejects at equality: N == M is reported as M+1.
    assert_eq!(
        msg(&overflow_obj(4096, 4096)),
        "prompt is too long: 4097 tokens > 4096 maximum"
    );
    // Message-only counts (no structured fields).
    let only_text = r#"{"error":{"type":"exceed_context_size_error","message":"request (900 tokens) exceeds the available context size (800 tokens), try increasing it"}}"#;
    assert_eq!(
        msg(only_text),
        "prompt is too long: 900 tokens > 800 maximum"
    );
    // No counts at all: the prefix shape over the kept message.
    let none = r#"{"error":{"type":"exceed_context_size_error","message":"too big"}}"#;
    assert_eq!(msg(none), "prompt is too long: too big");
    // Matching is by type, never by message text.
    let lookalike = r#"{"error":{"type":"invalid_request_error","message":"exceeds the available context size (8 tokens)"}}"#;
    assert!(overflow_from_body(lookalike.as_bytes()).is_none());
    assert!(overflow_from_error(&json!({"message": "x"})).is_none());
}

#[test]
fn frame_gate_rewrites_only_the_overflow_frame_across_any_split() {
    let frame = format!(
        "event: error\ndata: {}\n\n",
        r#"{"code":400,"message":"m","type":"exceed_context_size_error","n_prompt_tokens":10,"n_ctx":10}"#
    );
    let stream = format!("event: ping\ndata: {{}}\n\n{frame}");
    let want = format!(
        "event: ping\ndata: {{}}\n\nevent: error\ndata: {}\n\n",
        ptl_body("prompt is too long: 11 tokens > 10 maximum")
    );
    for cut in 1..stream.len() {
        let mut g = FrameGate::default();
        let (a, _) = g.feed(&stream.as_bytes()[..cut]);
        let (b, found) = g.feed(&stream.as_bytes()[cut..]);
        assert_eq!(
            String::from_utf8([a, b].concat()).unwrap(),
            want,
            "cut {cut}"
        );
        assert!(found.is_some(), "cut {cut}");
    }
    // A non-overflow error frame and a half frame at the end pass through untouched.
    let other = "event: error\ndata: {\"type\":\"api_error\"}\n\nevent: error\nda";
    let mut g = FrameGate::default();
    let (a, found) = g.feed(other.as_bytes());
    assert!(found.is_none());
    assert_eq!([a, g.flush()].concat(), other.as_bytes());
}

/// Raw loopback upstream: every request gets `status`, `content_type` and `chunks`, each chunk
/// its own TCP write, then a clean chunked end. Returns the address.
async fn upstream(
    status: u16,
    content_type: &'static str,
    chunks: Vec<Vec<u8>>,
) -> std::net::SocketAddr {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (mut sock, _) = l.accept().await.unwrap();
            let chunks = chunks.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let (head_end, want) = loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..p]).to_ascii_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        break (p + 4, len);
                    }
                };
                while buf.len() < head_end + want {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                let head = format!("HTTP/1.1 {status} X\r\ncontent-type: {content_type}\r\ntransfer-encoding: chunked\r\n\r\n");
                let _ = sock.write_all(head.as_bytes()).await;
                for c in chunks {
                    let _ = sock
                        .write_all(format!("{:x}\r\n", c.len()).as_bytes())
                        .await;
                    let _ = sock.write_all(&c).await;
                    let _ = sock.write_all(b"\r\n").await;
                    let _ = sock.flush().await;
                    tokio::time::sleep(Duration::from_millis(30)).await;
                }
                let _ = sock.write_all(b"0\r\n\r\n").await;
            });
        }
    });
    addr
}

/// A gateway with one local-leg provider (`claude-local/qwen`) and one hosted anthropic-kind
/// provider (`side/m`) on the same upstream, telemetry into `tel`. Returns the gateway URL.
async fn gateway(up: std::net::SocketAddr, tel: &std::path::Path) -> String {
    let base = format!("http://{up}");
    let config = json!({"host": "127.0.0.1", "port": 0, "providers": [
        {"name": "claude-local", "type": "openai_chat_completions", "localLeg": "native-messages",
         "apikey": "k", "baseurl": format!("{base}/v1")},
        {"name": "side", "type": "anthropic", "apikey": "k", "baseurl": format!("{base}/a")}]});
    let cat = json!({"schema": "model-catalog-v1", "providers": {
        "claude-local": {"models": [{"id": "qwen"}]}, "side": {"models": [{"id": "m"}]}}});
    let spec = Spec::new(config, cat.to_string())
        .env("ROUTER_TELEMETRY_ENABLED", "true")
        .env("ROUTER_TELEMETRY_DIR", tel.to_str().unwrap());
    start(spec).await.url
}

async fn post(gw: &str, model: &str, stream: bool) -> (u16, String, String) {
    let r = reqwest::Client::new()
        .post(format!("{gw}/v1/messages"))
        .header("x-gateway-key", KEY)
        .body(
            json!({"model": model, "stream": stream, "max_tokens": 8, "messages": []}).to_string(),
        )
        .send()
        .await
        .unwrap();
    let ct = r
        .headers()
        .get("content-type")
        .map(|v| v.to_str().unwrap().to_string())
        .unwrap_or_default();
    (r.status().as_u16(), ct, r.text().await.unwrap())
}

fn ptl_body(msg: &str) -> String {
    json!({"type": "error", "error": {"type": "invalid_request_error", "message": msg}}).to_string()
}

/// The telemetry rows written so far, joined.
async fn rows(dir: &std::path::Path) -> String {
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let mut out = String::new();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        out.push_str(&std::fs::read_to_string(e.path()).unwrap_or_default());
    }
    out
}

#[tokio::test]
async fn local_overflow_as_json_body_becomes_prompt_too_long_and_the_row_keeps_the_original() {
    // As captured (HTTP 200 + JSON), as the source pins it (400), and for stream:true (the same
    // JSON body, not SSE): all three answer 400 prompt-too-long.
    for (status, stream) in [(200, false), (400, false), (200, true)] {
        let tel = common::tmpdir("tel");
        let gw = gateway(
            upstream(status, "application/json", vec![CAPTURED.into()]).await,
            &tel,
        )
        .await;
        let (s, ct, body) = post(&gw, "claude-local/qwen", stream).await;
        assert_eq!(
            (s, body.as_str()),
            (400, ptl_body(PTL).as_str()),
            "{status} {stream}"
        );
        assert!(ct.starts_with("application/json"), "{ct}");
        let rows = rows(&tel).await;
        assert!(
            rows.contains("exceeds the available context size (131072 tokens)"),
            "{rows}"
        );
    }
}

#[tokio::test]
async fn local_overflow_in_an_sse_frame_split_across_two_writes_is_one_terminal_error() {
    let frame = br#"event: error
data: {"code":400,"message":"m","type":"exceed_context_size_error","n_prompt_tokens":131072,"n_ctx":131072}

"#;
    let (a, b) = frame.split_at(60);
    let start_frame = b"event: message_start\ndata: {\"type\":\"message_start\"}\n\n".to_vec();
    let tel = common::tmpdir("tel");
    let up = upstream(
        200,
        "text/event-stream",
        vec![start_frame.clone(), a.to_vec(), b.to_vec()],
    )
    .await;
    let gw = gateway(up, &tel).await;
    let (s, _, body) = post(&gw, "claude-local/qwen", true).await;
    let want = format!(
        "{}event: error\ndata: {}\n\n",
        String::from_utf8(start_frame).unwrap(),
        ptl_body("prompt is too long: 131073 tokens > 131072 maximum")
    );
    assert_eq!((s, body.as_str()), (200, want.as_str()));
    assert_eq!(body.matches("event: error").count(), 1);
}

#[tokio::test]
async fn local_non_overflow_errors_and_streams_relay_verbatim() {
    let other = r#"{"error":{"code":400,"message":"nope","type":"invalid_request_error"}}"#;
    let tel = common::tmpdir("tel");
    let gw = gateway(
        upstream(400, "application/json", vec![other.into()]).await,
        &tel,
    )
    .await;
    assert_eq!(post(&gw, "claude-local/qwen", false).await.2, other);
    let sse = "event: error\ndata: {\"type\":\"api_error\"}\n\n";
    let gw = gateway(
        upstream(200, "text/event-stream", vec![sse.into()]).await,
        &tel,
    )
    .await;
    assert_eq!(post(&gw, "claude-local/qwen", true).await.2, sse);
}

#[tokio::test]
async fn hosted_leg_with_an_overflow_like_body_stays_verbatim() {
    let tel = common::tmpdir("tel");
    for status in [400, 200] {
        let gw = gateway(
            upstream(status, "application/json", vec![CAPTURED.into()]).await,
            &tel,
        )
        .await;
        let (s, _, body) = post(&gw, "side/m", false).await;
        assert_eq!((s, body.as_str()), (status, CAPTURED));
    }
}

#[test]
fn a_label_effort_overrides_the_derivation_and_falls_back_to_high() {
    use inference_router::local_leg::apply_label_effort;
    let mut rows: EffortKwargs = EffortKwargs::new();
    let row = |v: Value| v.as_object().unwrap().clone();
    rows.insert(
        "m".into(),
        [
            (
                "low".to_string(),
                row(json!({"lvl": "l", "nest": {"a": 1}})),
            ),
            ("high".to_string(), row(json!({"lvl": "h"}))),
        ]
        .into_iter()
        .collect(),
    );
    let mut b = json!({"thinking": {"type": "disabled"},
                       "chat_template_kwargs": {"lvl": "caller", "nest": {"b": 2}, "keep": true}});
    assert_eq!(apply_label_effort(&mut b, &rows, "m", "low"), Some("low"));
    assert_eq!(
        b["chat_template_kwargs"],
        json!({"lvl": "l", "nest": {"a": 1, "b": 2}, "keep": true})
    );
    let mut b = json!({});
    assert_eq!(apply_label_effort(&mut b, &rows, "m", "max"), Some("high"));
    assert_eq!(b["chat_template_kwargs"]["lvl"], "h");
    let mut b = json!({});
    assert_eq!(apply_label_effort(&mut b, &rows, "m", "medium"), None);
    assert_eq!(apply_label_effort(&mut b, &rows, "other", "low"), None);
    assert!(b.get("chat_template_kwargs").is_none());
}
