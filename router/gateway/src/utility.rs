//! The utility declaration (`router/catalog/utility.json`, schema `model-utility-v1`): the
//! embedding and rerank ids a node serves on `/v1/embeddings` and `/v1/rerank`, each with its
//! kind and an optional per-input token limit. A separate file the catalog never names, located
//! only by `GATEWAY_UTILITY_PATH`, so a previous-generation binary (which reads neither) starts
//! unchanged against the same checkout. Reloaded with the catalog (`catalog::Holder`).

use crate::catalog::revision;
use crate::config::{Credential, Env, Kind, Provider};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::sync::Arc;

pub const SCHEMA: &str = "model-utility-v1";

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum UtilityKind {
    Embedding,
    Rerank,
}

impl UtilityKind {
    pub fn route(self) -> &'static str {
        match self {
            UtilityKind::Embedding => "/v1/embeddings",
            UtilityKind::Rerank => "/v1/rerank",
        }
    }

    /// The `kind` token of a `/v1/models` entry (absent there = chat).
    pub fn name(self) -> &'static str {
        match self {
            UtilityKind::Embedding => "embedding",
            UtilityKind::Rerank => "rerank",
        }
    }

    /// A `kind` token back to its kind; an unknown token is `None`.
    pub fn parse(v: &str) -> Option<UtilityKind> {
        match v {
            "embedding" => Some(UtilityKind::Embedding),
            "rerank" => Some(UtilityKind::Rerank),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct UtilityEntry {
    pub id: String,
    pub kind: UtilityKind,
    #[serde(default, rename = "maxInputTokens")]
    pub max_input_tokens: Option<NonZeroU64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderModels {
    models: Vec<UtilityEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UtilityFile {
    schema: String,
    providers: Map<String, Value>,
}

/// A validated declaration: `(provider, entry)` in static-config provider order, file order
/// within a provider. `revision` is `None` when no utility file is configured.
#[derive(Clone, Debug, Default)]
pub struct Utility {
    pub revision: Option<String>,
    pub entries: Vec<(Arc<Provider>, UtilityEntry)>,
}

impl Utility {
    /// `provider/id` or a bare id (first provider in config order that declares it).
    pub fn lookup(&self, requested: &str) -> Option<&(Arc<Provider>, UtilityEntry)> {
        let requested = requested.trim();
        if requested.contains('/') {
            let hit = self
                .entries
                .iter()
                .find(|(p, e)| crate::catalog::prefixed(&p.name, &e.id, requested));
            if hit.is_some() {
                return hit;
            }
        }
        self.entries.iter().find(|(_, e)| e.id == requested)
    }
}

/// Parse and validate a candidate: each provider is a static OpenAI-kind provider served by
/// this node (not a chained router), ids are unique per provider and are not chat ids of the
/// same provider in the catalog snapshot.
pub fn check(
    static_providers: &[Arc<Provider>],
    catalog_providers: &[Arc<Provider>],
    bytes: &[u8],
) -> Result<Utility, String> {
    let file: UtilityFile = serde_json::from_slice(bytes).map_err(|e| format!("utility: {e}"))?;
    if file.schema != SCHEMA {
        return Err(format!(
            "utility: schema {:?} is not {SCHEMA:?}",
            file.schema
        ));
    }
    for name in file.providers.keys() {
        let Some(p) = static_providers.iter().find(|p| &p.name == name) else {
            return Err(format!(
                "utility provider {name:?} names no provider in the static config"
            ));
        };
        if p.kind != Kind::OpenAiChat || p.credential == Credential::UpstreamGateway {
            return Err(format!(
                "utility provider {name:?} is not a local openai_chat_completions provider"
            ));
        }
    }
    let mut entries = Vec::new();
    for p in static_providers {
        let Some(raw) = file.providers.get(&p.name) else {
            continue;
        };
        let pm = ProviderModels::deserialize(raw)
            .map_err(|e| format!("utility provider {:?}: {e}", p.name))?;
        let chat: &[String] = catalog_providers
            .iter()
            .find(|c| c.name == p.name)
            .map_or(&[], |c| &c.models);
        let mut seen: Vec<&str> = Vec::new();
        for e in &pm.models {
            if e.id.is_empty() || e.id.trim() != e.id || e.id.contains('/') {
                return Err(format!(
                    "utility provider {:?}: id {:?} is empty, has surrounding whitespace or a '/'",
                    p.name, e.id
                ));
            }
            if seen.contains(&e.id.as_str()) {
                return Err(format!(
                    "utility provider {:?}: duplicate id {:?}",
                    p.name, e.id
                ));
            }
            if chat.contains(&e.id) {
                return Err(format!(
                    "utility provider {:?}: id {:?} is already a catalog chat id",
                    p.name, e.id
                ));
            }
            seen.push(&e.id);
        }
        entries.extend(pm.models.into_iter().map(|e| (p.clone(), e)));
    }
    Ok(Utility {
        revision: Some(revision(bytes)),
        entries,
    })
}

/// `GATEWAY_UTILITY_PATH`; unset = no utility ids (no file is read or polled).
pub fn path_from_env(env: Env) -> Option<PathBuf> {
    crate::env::trimmed(env("GATEWAY_UTILITY_PATH")).map(PathBuf::from)
}

pub fn read(path: &PathBuf) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| format!("read utility {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::from_json;
    use serde_json::json;

    fn providers() -> Vec<Arc<Provider>> {
        let text = include_str!("../../test/fixtures/gateway.config.fixture.json");
        let env = |k: &str| (k == "AUTH_STATIC_API_KEYS").then(|| "gk".to_string());
        let s = from_json(&serde_json::from_str(text).unwrap(), &env).unwrap();
        let cat = include_str!("../../test/fixtures/catalog.router.fixture.json");
        crate::catalog::check(&s.providers, cat.as_bytes())
            .unwrap()
            .providers
    }

    fn try_file(v: Value) -> Result<Utility, String> {
        let p = providers();
        check(&p, &p, v.to_string().as_bytes())
    }

    #[test]
    fn strict_shape_and_provider_rules() {
        let ok = try_file(json!({"schema": SCHEMA, "providers": {"claude-local": {"models": [
            {"id": "e", "kind": "embedding", "maxInputTokens": 512}, {"id": "r", "kind": "rerank"}]}}}))
        .unwrap();
        assert_eq!(ok.entries.len(), 2);
        assert_eq!(
            ok.lookup("claude-local/r").unwrap().1.kind,
            UtilityKind::Rerank
        );
        assert_eq!(
            ok.lookup("e").unwrap().1.max_input_tokens.unwrap().get(),
            512
        );
        assert!(ok.lookup("nope").is_none());
        let bad = [
            (json!({"schema": "x", "providers": {}}), "schema"),
            (
                json!({"schema": SCHEMA, "providers": {}, "extra": 1}),
                "unknown field",
            ),
            (
                json!({"schema": SCHEMA, "providers": {"nope": {"models": []}}}),
                "names no provider",
            ),
            (
                json!({"schema": SCHEMA, "providers": {"anthropic": {"models": []}}}),
                "not a local",
            ),
            (
                json!({"schema": SCHEMA, "providers": {"claude-local": {"models": [{"id": "e", "kind": "chat"}]}}}),
                "unknown variant",
            ),
            (
                json!({"schema": SCHEMA, "providers": {"claude-local": {"models": [{"id": "e", "kind": "rerank", "x": 1}]}}}),
                "unknown field",
            ),
            (
                json!({"schema": SCHEMA, "providers": {"claude-local": {"models": [{"id": "e", "kind": "rerank"}, {"id": "e", "kind": "embedding"}]}}}),
                "duplicate id",
            ),
            (
                json!({"schema": SCHEMA, "providers": {"claude-local": {"models": [{"id": "qwen36-a3b", "kind": "embedding"}]}}}),
                "catalog chat id",
            ),
            (
                json!({"schema": SCHEMA, "providers": {"claude-local": {"models": [{"id": "e", "kind": "embedding", "maxInputTokens": 0}]}}}),
                "nonzero",
            ),
        ];
        for (v, want) in bad {
            let e = try_file(v).unwrap_err();
            assert!(e.contains(want), "{want}: {e}");
        }
    }

    #[test]
    fn shipped_utility_file_loads() {
        // Shape only (root gate 6): the shipped default parses against the shipped config and
        // catalog, never which ids it declares.
        let config = include_str!("../../gateway.config.json");
        let env = |k: &str| (k == "AUTH_STATIC_API_KEYS").then(|| "gk".to_string());
        let s = from_json(&serde_json::from_str(config).unwrap(), &env).unwrap();
        let cat = include_str!("../../catalog/catalog.json");
        let cat = crate::catalog::check(&s.providers, cat.as_bytes()).unwrap();
        let u = include_str!("../../catalog/utility.json");
        check(&s.providers, &cat.providers, u.as_bytes()).unwrap();
    }
}
