//! The codex model file (`router/catalog/codex-models.json`, schema `codex-models-v1`): per
//! codex persona, the effort set and default of each bare id the app-server's `model/list`
//! reports (written by `router/codex-models.mjs`), plus the reviewed catalog bare ids discovery
//! does not list (`unlisted`, capability unknown). Optional, located only by
//! `GATEWAY_CODEX_MODELS_PATH`, reloaded with the catalog (`catalog::Holder`). It validates
//! **standalone** and never rejects a catalog: a catalog codex id it does not name simply has no
//! known effort set.

use crate::catalog::revision;
use crate::config::Env;
use crate::effort::REQUESTABLE;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::PathBuf;

pub const SCHEMA: &str = "codex-models-v1";
/// Persona keys are codex provider names.
const PERSONA_PREFIX: &str = "codex-";

/// One discovered bare id: its display name, listed default and listed levels (canonical order).
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ModelEfforts {
    #[serde(rename = "displayName")]
    pub display_name: String,
    pub default: String,
    pub efforts: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Persona {
    pub models: BTreeMap<String, ModelEfforts>,
    #[serde(default)]
    pub unlisted: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CodexFile {
    schema: String,
    personas: BTreeMap<String, Persona>,
}

/// A validated file. `revision` is `None` when no file is configured (every codex id unknown).
#[derive(Clone, Debug, Default)]
pub struct CodexModels {
    pub revision: Option<String>,
    pub personas: BTreeMap<String, Persona>,
}

fn rank(level: &str) -> Option<usize> {
    REQUESTABLE.iter().position(|l| *l == level)
}

impl CodexModels {
    /// Whether the file describes `provider` (a codex persona this node's file names).
    pub fn knows_provider(&self, provider: &str) -> bool {
        self.personas.contains_key(provider)
    }

    /// The listed effort set of `provider`'s bare `model`, when discovery lists it.
    pub fn model(&self, provider: &str, model: &str) -> Option<&ModelEfforts> {
        self.personas.get(provider)?.models.get(model)
    }

    /// The level the app-server delivers for `level` on `provider`/`model`: the highest listed
    /// level at or below it, else (none below) the lowest listed; `None` when the set is unknown.
    pub fn clamp(&self, provider: &str, model: &str, level: &str) -> Option<String> {
        let m = self.model(provider, model)?;
        let want = rank(level)?;
        m.efforts
            .iter()
            .rev()
            .find(|l| rank(l).is_some_and(|r| r <= want))
            .or_else(|| m.efforts.first())
            .cloned()
    }
}

fn check_id(persona: &str, id: &str) -> Result<(), String> {
    if id.is_empty() || id.trim() != id || id.contains('/') {
        return Err(format!(
            "codex-models persona {persona:?}: id {id:?} is empty, has surrounding whitespace or a '/'"
        ));
    }
    Ok(())
}

/// Parse and validate a file on its own (never against the catalog): schema; persona keys are
/// codex provider names; `efforts` non-empty, within `low medium high xhigh max`, canonical
/// order, no duplicates; `default` in `efforts`; `unlisted` bare ids, unique, not in `models`.
pub fn check(bytes: &[u8]) -> Result<CodexModels, String> {
    let file: CodexFile =
        serde_json::from_slice(bytes).map_err(|e| format!("codex-models: {e}"))?;
    if file.schema != SCHEMA {
        return Err(format!(
            "codex-models: schema {:?} is not {SCHEMA:?}",
            file.schema
        ));
    }
    for (name, p) in &file.personas {
        if !name.starts_with(PERSONA_PREFIX) || name.len() == PERSONA_PREFIX.len() {
            return Err(format!(
                "codex-models persona {name:?} is not a codex provider name ({PERSONA_PREFIX}<persona>)"
            ));
        }
        for (id, m) in &p.models {
            check_id(name, id)?;
            if m.efforts.is_empty() {
                return Err(format!(
                    "codex-models persona {name:?} model {id:?}: efforts is empty"
                ));
            }
            let mut last = None;
            for l in &m.efforts {
                let Some(r) = rank(l) else {
                    return Err(format!(
                        "codex-models persona {name:?} model {id:?}: effort {l:?} is not one of {REQUESTABLE:?}"
                    ));
                };
                if last.is_some_and(|x| x >= r) {
                    return Err(format!(
                        "codex-models persona {name:?} model {id:?}: efforts must be in canonical order {REQUESTABLE:?} without duplicates"
                    ));
                }
                last = Some(r);
            }
            if !m.efforts.contains(&m.default) {
                return Err(format!(
                    "codex-models persona {name:?} model {id:?}: default {:?} is not in efforts",
                    m.default
                ));
            }
        }
        let mut seen: Vec<&str> = Vec::new();
        for id in &p.unlisted {
            check_id(name, id)?;
            if seen.contains(&id.as_str()) {
                return Err(format!(
                    "codex-models persona {name:?}: duplicate unlisted id {id:?}"
                ));
            }
            if p.models.contains_key(id) {
                return Err(format!(
                    "codex-models persona {name:?}: unlisted id {id:?} is also in models"
                ));
            }
            seen.push(id);
        }
    }
    Ok(CodexModels {
        revision: Some(revision(bytes)),
        personas: file.personas,
    })
}

/// `GATEWAY_CODEX_MODELS_PATH`; unset or empty = no file (codex efforts unknown).
pub fn path_from_env(env: Env) -> Option<PathBuf> {
    crate::env::trimmed(env("GATEWAY_CODEX_MODELS_PATH")).map(PathBuf::from)
}

pub fn read(path: &PathBuf) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| format!("read codex-models {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn try_file(v: Value) -> Result<CodexModels, String> {
        check(v.to_string().as_bytes())
    }

    fn model(default: &str, efforts: &[&str]) -> Value {
        json!({"displayName": "M", "default": default, "efforts": efforts})
    }

    #[test]
    fn valid_file_and_clamp() {
        let ok = try_file(json!({"schema": SCHEMA, "personas": {"codex-a": {
            "models": {"m": model("medium", &["medium", "high", "xhigh"])},
            "unlisted": ["old"]}}}))
        .unwrap();
        assert!(ok.revision.is_some() && ok.knows_provider("codex-a"));
        assert_eq!(ok.clamp("codex-a", "m", "max").as_deref(), Some("xhigh"));
        assert_eq!(ok.clamp("codex-a", "m", "high").as_deref(), Some("high"));
        assert_eq!(ok.clamp("codex-a", "m", "low").as_deref(), Some("medium"));
        assert_eq!(ok.clamp("codex-a", "old", "low"), None);
        assert_eq!(ok.clamp("codex-b", "m", "low"), None);
        assert_eq!(CodexModels::default().clamp("codex-a", "m", "low"), None);
    }

    #[test]
    fn rejects() {
        let p = |persona: Value| json!({"schema": SCHEMA, "personas": {"codex-a": persona}});
        let bad = [
            (json!({"schema": "x", "personas": {}}), "schema"),
            (
                json!({"schema": SCHEMA, "personas": {}, "x": 1}),
                "unknown field",
            ),
            (
                json!({"schema": SCHEMA, "personas": {"claude-local": {"models": {}}}}),
                "not a codex provider",
            ),
            (p(json!({"models": {"m": model("low", &[])}})), "empty"),
            (
                p(json!({"models": {"m": model("low", &["low", "ultra"])}})),
                "not one of",
            ),
            (
                p(json!({"models": {"m": model("low", &["high", "low"])}})),
                "canonical order",
            ),
            (
                p(json!({"models": {"m": model("low", &["low", "low"])}})),
                "canonical order",
            ),
            (
                p(json!({"models": {"m": model("max", &["low", "high"])}})),
                "default",
            ),
            (
                p(json!({"models": {"m": model("low", &["low"])}, "unlisted": ["m"]})),
                "also in models",
            ),
            (
                p(json!({"models": {}, "unlisted": ["x", "x"]})),
                "duplicate",
            ),
            (p(json!({"models": {"a/b": model("low", &["low"])}})), "'/'"),
            (
                p(
                    json!({"models": {"m": {"displayName": "M", "default": "low", "efforts": ["low"], "x": 1}}}),
                ),
                "unknown field",
            ),
        ];
        for (v, want) in bad {
            let e = try_file(v).unwrap_err();
            assert!(e.contains(want), "{want}: {e}");
        }
    }
}
