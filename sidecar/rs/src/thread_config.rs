//! Is the thread the app-server actually started the one we declared?
//!
//! The instruction-source trim, and the declared-vs-reported feature comparison against the
//! app-server's own flag oracle. A declared key the oracle does not report is *unknown*, not a
//! mismatch. CONFIG drift detection only; `persona::trip_boundary` is the runtime line.

use serde_json::{Map, Value};

/// The instruction-source check: `None` when the trim held, else the problem string.
pub fn verify_instruction_sources(sources: Option<&Value>) -> Option<String> {
    let list: &[Value] = sources.and_then(Value::as_array).map_or(&[], Vec::as_slice);
    if list.len() > 1 {
        return Some(format!(
            "expected at most the persona AGENTS.md, got {} instruction sources",
            list.len()
        ));
    }
    let bad = list
        .iter()
        .map(|s| match s {
            Value::String(x) => x.clone(),
            other => other.to_string(),
        })
        .find(|t| !t.to_ascii_lowercase().ends_with("agents.md"))?;
    Some(format!(
        "unexpected instruction source: {}",
        bad.chars().take(200).collect::<String>()
    ))
}

/// `unified_exec` is pinned true by the model catalog's `shell_type` (measured
/// 2026-09-14) — exempt.
pub const FEATURE_VERIFY_EXEMPT: &[&str] = &["unified_exec"];

#[derive(Debug, Clone, PartialEq)]
pub struct Mismatch {
    pub name: String,
    pub want: bool,
    pub got: bool,
    pub entry: Value,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct FeatureReadings {
    /// name -> effective flag, in declaration order.
    pub features: Map<String, Value>,
    pub unknown_features: Vec<String>,
    pub mismatches: Vec<Mismatch>,
    /// `image_generation` verified on: declared true AND read back as an explicit `true`.
    pub image_generation: bool,
}

/// The one flag whose verified-on reading widens the runtime boundary.
pub const IMAGE_GENERATION: &str = "image_generation";

/// How a declared-on feature is read back from the app-server's report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readback {
    /// An entry must exist (absent is an unknown feature) and `enabled: true` counts as on.
    Entry,
    /// Only an explicit boolean `enabled` counts; anything else is verified off, quietly.
    ExplicitBool,
}

/// The readback rule per feature: `image_generation` widens the runtime boundary, so it is
/// never inferred from a missing or non-boolean entry.
pub fn readback_of(feature: &str) -> Readback {
    match feature {
        IMAGE_GENERATION => Readback::ExplicitBool,
        _ => Readback::Entry,
    }
}

/// Each declared feature flag read against the app-server's reported value.
pub fn feature_readings(declared: Option<&Value>, reported: Option<&Value>) -> FeatureReadings {
    let mut by_name: Vec<(&str, &Value)> = Vec::new();
    for e in reported.and_then(Value::as_array).into_iter().flatten() {
        if let Some(n) = e.get("name").and_then(Value::as_str) {
            if !by_name.iter().any(|(k, _)| *k == n) {
                by_name.push((n, e));
            }
        }
    }
    let mut out = FeatureReadings::default();
    let decl: Vec<(String, &Value)> = match declared {
        Some(Value::Object(m)) => m.iter().map(|(k, v)| (k.clone(), v)).collect(),
        Some(Value::Array(a)) => a
            .iter()
            .enumerate()
            .map(|(i, v)| (i.to_string(), v))
            .collect(),
        _ => Vec::new(),
    };
    for (name, want_raw) in decl {
        if FEATURE_VERIFY_EXEMPT.contains(&name.as_str()) {
            continue;
        }
        let want = *want_raw == Value::Bool(true);
        let found = by_name.iter().find(|(k, _)| *k == name);
        // Declared on, an explicit-readback feature: only an explicit boolean counts. Missing
        // or non-boolean is verified OFF (not unknown, not a mismatch); an explicit `false`
        // is a mismatch.
        if want && readback_of(&name) == Readback::ExplicitBool {
            let enabled = found.and_then(|(_, e)| e.get("enabled"));
            match (found, enabled) {
                (Some((_, entry)), Some(Value::Bool(got))) => {
                    out.features.insert(name.clone(), Value::Bool(*got));
                    if name == IMAGE_GENERATION {
                        out.image_generation = *got;
                    }
                    if !*got {
                        out.mismatches.push(Mismatch {
                            name,
                            want,
                            got: false,
                            entry: (*entry).clone(),
                        });
                    }
                }
                _ => {
                    out.features.insert(name, Value::Bool(false));
                }
            }
            continue;
        }
        let Some((_, entry)) = found else {
            out.unknown_features.push(name);
            continue;
        };
        let got = entry.get("enabled") == Some(&Value::Bool(true));
        out.features.insert(name.clone(), Value::Bool(got));
        if got != want {
            out.mismatches.push(Mismatch {
                name,
                want,
                got,
                entry: (*entry).clone(),
            });
        }
    }
    out
}

/// The declared-vs-reported feature check: `None` when the effective flags match.
pub fn verify_features(declared: Option<&Value>, reported: Option<&Value>) -> Option<String> {
    let r = feature_readings(declared, reported);
    if r.mismatches.is_empty() {
        return None;
    }
    let parts: Vec<String> = r
        .mismatches
        .iter()
        .map(|m| format!("{}={} (declared {})", m.name, m.got, m.want))
        .collect();
    Some(format!("features not honoured: {}", parts.join(", ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn decl(on: bool) -> Value {
        json!({ "apps": false, "image_generation": on })
    }

    #[test]
    fn readback_rule_per_feature() {
        assert_eq!(readback_of("image_generation"), Readback::ExplicitBool);
        assert_eq!(readback_of("apps"), Readback::Entry);
        // an entry-rule feature declared on and missing is unknown; an explicit-rule one is off
        let r = feature_readings(
            Some(&json!({ "apps": true, "image_generation": true })),
            Some(&json!([])),
        );
        assert_eq!(r.unknown_features, vec!["apps".to_string()]);
        assert_eq!(r.features["image_generation"], json!(false));
        assert!(r.mismatches.is_empty());
    }

    #[test]
    fn image_generation_needs_an_explicit_boolean() {
        let rep = |e: Value| json!([{ "name": "apps", "enabled": false }, e]);
        let r = feature_readings(
            Some(&decl(true)),
            Some(&rep(json!({ "name": "image_generation", "enabled": true }))),
        );
        assert!(r.image_generation && r.mismatches.is_empty());
        for e in [
            json!({ "name": "image_generation", "enabled": "true" }),
            json!({ "name": "image_generation" }),
            json!({ "name": "other", "enabled": true }),
        ] {
            let r = feature_readings(Some(&decl(true)), Some(&rep(e)));
            assert!(!r.image_generation);
            assert!(r.mismatches.is_empty());
            assert!(r.unknown_features.is_empty());
            assert_eq!(r.features["image_generation"], json!(false));
        }
        let r = feature_readings(
            Some(&decl(true)),
            Some(&rep(
                json!({ "name": "image_generation", "enabled": false }),
            )),
        );
        assert!(!r.image_generation);
        assert_eq!(r.mismatches.len(), 1);
    }

    #[test]
    fn declared_off_keeps_the_existing_policy() {
        let r = feature_readings(
            Some(&decl(false)),
            Some(&json!([{ "name": "apps", "enabled": false }])),
        );
        assert_eq!(r.unknown_features, vec!["image_generation".to_string()]);
        assert!(!r.image_generation);
        let r = feature_readings(
            Some(&decl(false)),
            Some(&json!([{ "name": "image_generation", "enabled": true }])),
        );
        assert_eq!(r.mismatches.len(), 1);
    }
}
