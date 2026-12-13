//! The model catalog (`router/catalog/catalog.json`, schema `model-catalog-v1`): the only
//! routing source for model ids, `effortKwargs` and `maxOutputTokens`. Hot-reloaded by polling
//! the file (works across rename-into-directory replacement), validate-then-swap; an invalid
//! candidate is rejected and the last good catalog stays live. Each request takes one `Arc`
//! snapshot at entry, so in-flight requests finish on the catalog they started with.

use crate::config::{
    check_effort_levels, EffortKwargs, Env, Kind, MaxOutputTokens, NativeEffort, Provider,
};
use crate::relay::Route;
use crate::routing::{self, Candidate, Ingress, Leg, Resolved, Target};
use crate::utility::UtilityKind;
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

pub const SCHEMA: &str = "model-catalog-v1";
/// The closed `consumers` vocabulary, in the canonical order `control/serving_protocol.py` uses
/// (`cc`, `openwebui`), then the gateway-only `router` tag.
pub const CONSUMERS: [&str; 3] = ["cc", "openwebui", "router"];
/// Providers that accept the OpenRouter `@preset/<slug>` id form (measured, WP-0).
pub const PRESET_PROVIDERS: [&str; 2] = ["openrouter", "or-anthropic"];
pub const POLL_INTERVAL: Duration = Duration::from_secs(1);
const DEFAULT_PATH: &str = "catalog/catalog.json";

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub id: String,
    #[serde(default, rename = "effortKwargs")]
    pub effort_kwargs: Option<HashMap<String, Map<String, Value>>>,
    /// How the effort row reaches the model: `chat_template_kwargs` (default) or
    /// `output_config` (native Anthropic fields; `claude-local` entries with `effortKwargs`).
    #[serde(default, rename = "effortDelivery")]
    pub effort_delivery: Option<String>,
    #[serde(default, rename = "maxOutputTokens")]
    pub max_output_tokens: Option<NonZeroU64>,
    #[serde(default)]
    pub consumers: Option<Vec<String>>,
    /// The `llama/config.yaml` model key this id serves (`claude-local` only); the serving
    /// dispatcher addresses visibility by it. Never a routing input.
    #[serde(default, rename = "modelKey")]
    pub model_key: Option<String>,
    /// Display label for catalog editors; the gateway ignores it.
    #[serde(default)]
    pub label: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderEntry {
    pub models: Vec<Entry>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogFile {
    pub schema: String,
    /// Keyed by static provider name (JSON object order is kept but routing order is the
    /// static config's).
    pub providers: serde_json::Map<String, Value>,
    /// Visibility records for llama model keys with no gateway id, keyed by model key. Parsed
    /// strictly, never routed on.
    #[serde(default)]
    pub exposures: Map<String, Value>,
}

/// One exposure record: a llama model key the gateway does not route, with its consumers.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Exposure {
    pub consumers: Vec<String>,
}

/// The provider whose entries may carry `modelKey`.
pub const MODEL_KEY_PROVIDER: &str = "claude-local";
/// The closed `effortDelivery` vocabulary; the first is the default when the key is absent.
pub const EFFORT_DELIVERIES: [&str; 2] = ["chat_template_kwargs", "output_config"];
/// The levels an `output_config` map must carry (complete, so a derived level never falls
/// through to the backend's own budget mapping).
const NATIVE_LEVELS: [&str; 6] = ["low", "medium", "high", "xhigh", "max", "disabled"];
/// The `reasoning_effort` words the native backend (Strata `qwen4_dialect.py` `EFFORT`) accepts.
const NATIVE_WORDS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

impl Entry {
    /// `effortDelivery: "output_config"`.
    pub fn native_effort(&self) -> bool {
        self.effort_delivery.as_deref() == Some("output_config")
    }
}

/// `effortDelivery` on one entry: closed set, `claude-local` + `effortKwargs` only, and in
/// `output_config` mode a complete map of single-directive rows in the native vocabulary.
fn check_effort_delivery(provider: &str, e: &Entry) -> Result<(), String> {
    let Some(mode) = &e.effort_delivery else {
        return Ok(());
    };
    let id = &e.id;
    if !EFFORT_DELIVERIES.contains(&mode.as_str()) {
        return Err(format!(
            "model {id:?}: effortDelivery {mode:?} is not one of {EFFORT_DELIVERIES:?}"
        ));
    }
    if provider != MODEL_KEY_PROVIDER {
        return Err(format!(
            "model {id:?}: effortDelivery is accepted only on {MODEL_KEY_PROVIDER:?}"
        ));
    }
    let Some(levels) = &e.effort_kwargs else {
        return Err(format!("model {id:?}: effortDelivery needs effortKwargs"));
    };
    if !e.native_effort() {
        return Ok(());
    }
    for level in NATIVE_LEVELS {
        let Some(row) = levels.get(level) else {
            return Err(format!(
                "model {id:?}: effortDelivery output_config needs a complete map; level {level:?} is missing"
            ));
        };
        let ok = row.len() == 1
            && match row.iter().next() {
                Some((k, Value::String(w))) if k == "reasoning_effort" => {
                    NATIVE_WORDS.contains(&w.as_str())
                }
                Some((k, Value::Bool(false))) => k == "enable_thinking",
                _ => false,
            };
        if !ok {
            return Err(format!(
                "model {id:?}: effortDelivery output_config level {level:?} must be exactly one of {{\"reasoning_effort\": {NATIVE_WORDS:?}}} or {{\"enable_thinking\": false}}, got {}",
                Value::Object(row.clone())
            ));
        }
    }
    Ok(())
}

/// A validated catalog: the routing providers (static provider + catalog model fields, in
/// static config order) and the content revision.
#[derive(Clone, Debug)]
pub struct Catalog {
    pub revision: String,
    pub providers: Vec<Arc<Provider>>,
    pub entries: Vec<(String, Vec<Entry>)>,
    /// Exposure records in file order (never routed on).
    pub exposures: Vec<(String, Exposure)>,
    /// The utility declaration (`utility.rs`); empty without `GATEWAY_UTILITY_PATH`.
    pub utility: crate::utility::Utility,
    /// The serving policy (`policy.rs`); `None` without `GATEWAY_POLICY_PATH`.
    pub policy: Option<Arc<crate::policy::Policy>>,
}

/// FNV-1a 64 over the file bytes, 16 hex digits: stable across processes and builds.
pub fn revision(bytes: &[u8]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

fn preset_slug_ok(slug: &str) -> bool {
    let mut chars = slug.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
}

fn check_id(provider: &str, id: &str) -> Result<(), String> {
    if id.is_empty() || id.trim() != id {
        return Err(format!(
            "model id {id:?} is empty or has surrounding whitespace"
        ));
    }
    if let Some(rest) = id.strip_prefix('@') {
        let slug = rest.strip_prefix("preset/");
        if !slug.is_some_and(preset_slug_ok) {
            return Err(format!(
                "model id {id:?}: an '@' id must be @preset/<slug> with slug [a-z0-9][a-z0-9._-]*"
            ));
        }
        if !PRESET_PROVIDERS.contains(&provider) {
            return Err(format!(
                "model id {id:?}: @preset ids are accepted only on {PRESET_PROVIDERS:?}"
            ));
        }
    }
    Ok(())
}

fn check_provider(p: &Provider, entries: &[Entry]) -> Result<(), String> {
    if entries.is_empty() && p.credentialed {
        return Err(
            "models[] is empty on a credentialed provider (an empty list would be a wildcard)"
                .into(),
        );
    }
    let mut seen: Vec<&str> = Vec::new();
    for e in entries {
        check_id(&p.name, &e.id)?;
        if seen.contains(&e.id.as_str()) {
            return Err(format!("duplicate model id {:?}", e.id));
        }
        seen.push(&e.id);
        if let Some(levels) = &e.effort_kwargs {
            check_effort_levels(&e.id, levels)?;
        }
        check_effort_delivery(&p.name, e)?;
        check_consumers(&format!("model {:?}", e.id), e.consumers.iter().flatten())?;
        if let Some(k) = &e.model_key {
            if p.name != MODEL_KEY_PROVIDER {
                return Err(format!(
                    "model {:?}: modelKey is accepted only on {MODEL_KEY_PROVIDER:?}",
                    e.id
                ));
            }
            check_model_key(k)?;
            if e.consumers.is_none() {
                return Err(format!(
                    "model {:?}: an entry with a modelKey must carry consumers",
                    e.id
                ));
            }
        }
    }
    Ok(())
}

fn check_consumers<'a>(
    what: &str,
    consumers: impl Iterator<Item = &'a String>,
) -> Result<(), String> {
    for c in consumers {
        if !CONSUMERS.contains(&c.as_str()) {
            return Err(format!(
                "{what}: consumer {c:?} is not one of {CONSUMERS:?}"
            ));
        }
    }
    Ok(())
}

fn check_model_key(k: &str) -> Result<(), String> {
    if k.is_empty() || k.trim() != k {
        return Err(format!(
            "model key {k:?} is empty or has surrounding whitespace"
        ));
    }
    Ok(())
}

/// Exposure records: strict shape, known consumers, no `cc` (a picker row needs a gateway id),
/// and no model key shared with a routed entry.
fn check_exposures(
    raw: &Map<String, Value>,
    entries: &[(String, Vec<Entry>)],
) -> Result<Vec<(String, Exposure)>, String> {
    let mut keys: Vec<&str> = Vec::new();
    for (_, models) in entries {
        for k in models.iter().filter_map(|e| e.model_key.as_deref()) {
            if keys.contains(&k) {
                return Err(format!("duplicate model key {k:?}"));
            }
            keys.push(k);
        }
    }
    let mut out = Vec::new();
    for (key, v) in raw {
        let x = Exposure::deserialize(v).map_err(|e| format!("exposure {key:?}: {e}"))?;
        check_model_key(key)?;
        if keys.contains(&key.as_str()) {
            return Err(format!(
                "exposure {key:?}: model key is already on a routed entry"
            ));
        }
        let what = format!("exposure {key:?}");
        check_consumers(&what, x.consumers.iter())?;
        if x.consumers.iter().any(|c| c == "cc") {
            return Err(format!("{what}: consumer \"cc\" needs a routed gateway id"));
        }
        out.push((key.clone(), x));
    }
    Ok(out)
}

/// Parse and validate a candidate against the static providers.
pub fn check(static_providers: &[Arc<Provider>], bytes: &[u8]) -> Result<Catalog, String> {
    let file: CatalogFile = serde_json::from_slice(bytes).map_err(|e| format!("catalog: {e}"))?;
    if file.schema != SCHEMA {
        return Err(format!(
            "catalog: schema {:?} is not {SCHEMA:?}",
            file.schema
        ));
    }
    if let Some(name) = file
        .providers
        .keys()
        .find(|n| !static_providers.iter().any(|p| &p.name == *n))
    {
        return Err(format!(
            "catalog provider {name:?} names no provider in the static config"
        ));
    }
    let mut providers = Vec::new();
    let mut entries = Vec::new();
    for p in static_providers {
        let raw = file
            .providers
            .get(&p.name)
            .ok_or_else(|| format!("catalog has no entry for static provider {:?}", p.name))?;
        let pe = ProviderEntry::deserialize(raw)
            .map_err(|e| format!("catalog provider {:?}: {e}", p.name))?;
        check_provider(p, &pe.models).map_err(|e| format!("catalog provider {:?}: {e}", p.name))?;
        let mut routed = Provider::clone(p);
        routed.models = pe.models.iter().map(|e| e.id.clone()).collect();
        routed.effort_kwargs = pe
            .models
            .iter()
            .filter_map(|e| Some((e.id.clone(), e.effort_kwargs.clone()?)))
            .collect::<EffortKwargs>();
        routed.native_effort = pe
            .models
            .iter()
            .filter(|e| e.native_effort())
            .map(|e| e.id.clone())
            .collect::<NativeEffort>();
        routed.max_output_tokens = pe
            .models
            .iter()
            .filter_map(|e| Some((e.id.clone(), e.max_output_tokens?.get())))
            .collect::<MaxOutputTokens>();
        providers.push(Arc::new(routed));
        entries.push((p.name.clone(), pe.models));
    }
    let exposures = check_exposures(&file.exposures, &entries)?;
    Ok(Catalog {
        revision: revision(bytes),
        providers,
        entries,
        exposures,
        utility: crate::utility::Utility::default(),
        policy: None,
    })
}

/// `GATEWAY_CATALOG_PATH`, else `catalog/catalog.json` relative to the working directory.
pub fn path_from_env(env: Env) -> PathBuf {
    crate::env::trimmed(env("GATEWAY_CATALOG_PATH"))
        .unwrap_or_else(|| DEFAULT_PATH.into())
        .into()
}

// ---------------------------------------------------------------- the id classifier

/// `requested` is `provider/model` with a case-folded provider prefix (the one prefix
/// comparison: catalog and utility declaration, and peer advertisements).
pub fn prefixed(provider: &str, model: &str, requested: &str) -> bool {
    requested
        .trim()
        .split_once('/')
        .is_some_and(|(h, r)| h.trim().eq_ignore_ascii_case(provider) && r.trim() == model)
}

/// `requested` names `model` of `provider`: the bare id or the prefixed form.
pub fn names(provider: &str, model: &str, requested: &str) -> bool {
    model == requested.trim() || prefixed(provider, model, requested)
}

/// Declaration membership: whether this node declares the id, independent of the route. A
/// provider's `models[]` (bare or `provider/model`) or a utility entry declares it; an
/// empty-`models[]` provider declares nothing. Federation keys on this alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Declaration {
    /// Some provider's `models[]` lists it.
    pub catalog: bool,
    /// The utility declaration lists it, with this kind.
    pub utility: Option<UtilityKind>,
}

impl Declaration {
    pub fn declared(self) -> bool {
        self.catalog || self.utility.is_some()
    }
}

/// A local refusal, no upstream call: `{"error":{message,type:"invalid_request_error",code}}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub status: u16,
    /// The telemetry stage (`route`, `protocol`, `model_resolution`).
    pub stage: &'static str,
    pub code: &'static str,
    pub message: String,
}

impl Refusal {
    fn new(status: u16, stage: &'static str, code: &'static str, message: String) -> Refusal {
        Refusal {
            status,
            stage,
            code,
            message,
        }
    }

    pub fn body(&self) -> Value {
        serde_json::json!({"error": {
            "message": self.message, "type": "invalid_request_error", "code": self.code}})
    }
}

/// The route-specific local result: what this node does with the id on this route if it
/// serves it here. Statuses and bodies are per route, never normalized across routes.
pub enum Local {
    /// Messages and chat: the ordered targets, failed plans included (the envelope).
    Targets(Vec<Target>),
    /// count_tokens: the targets and the first callable candidate, else the 404.
    CountTokens {
        targets: Vec<Target>,
        candidate: Result<Candidate, Refusal>,
    },
    /// Embeddings and rerank: the declared utility entry of the route's kind.
    Utility(Candidate),
    /// `/v1/systemone`: the exact qualified allowlist hit.
    Systemone(Candidate),
    /// Refused here, no upstream call (`wrong_route`, protocol, `model_not_found`).
    Refused(Refusal),
}

/// One id on one route: declaration membership and the local result, two separate facts.
pub struct Classified {
    pub declaration: Declaration,
    pub local: Local,
}

fn shown(requested: &str) -> &str {
    if requested.is_empty() {
        "(none)"
    } else {
        requested
    }
}

fn mismatch(model: &str, provider: &str, ingress: Ingress) -> Refusal {
    let proto = if ingress == Ingress::Chat {
        "OpenAI chat-completions"
    } else {
        "Anthropic Messages"
    };
    let msg = format!("Model \"{model}\" resolves to provider {provider}, which does not speak the {proto} protocol of this route; the gateway never converts protocols.");
    Refusal::new(400, "protocol", "protocol_mismatch", msg)
}

impl Catalog {
    /// Declaration membership of `requested` (today's `served_here`).
    pub fn declaration(&self, requested: &str) -> Declaration {
        Declaration {
            catalog: self
                .providers
                .iter()
                .any(|p| p.models.iter().any(|m| names(&p.name, m, requested))),
            utility: self.utility.lookup(requested).map(|(_, e)| e.kind),
        }
    }

    /// Classify `requested` (the body's `model`, untrimmed) on `route`.
    pub fn classify(&self, route: Route, requested: &str) -> Classified {
        let declaration = self.declaration(requested);
        let local = match route {
            Route::Embeddings | Route::Rerank => self.utility_local(route, requested, declaration),
            Route::Systemone => self.systemone_local(requested),
            _ => self.routed_local(route, requested, declaration),
        };
        Classified { declaration, local }
    }

    fn routed_local(&self, route: Route, requested: &str, d: Declaration) -> Local {
        if let (Some(kind), false) = (d.utility, d.catalog) {
            let msg = format!(
                "Model \"{}\" is a {} model served on {}, not on this route.",
                requested.trim(),
                kind.name(),
                kind.route()
            );
            return Local::Refused(Refusal::new(400, "route", "wrong_route", msg));
        }
        let ingress = route.ingress();
        let mut targets = match routing::resolve(&self.providers, ingress, requested) {
            Resolved::Mismatch { model, provider } => {
                return Local::Refused(mismatch(&model, &provider, ingress))
            }
            Resolved::Targets(t) => t,
        };
        self.name_qualified_form(&mut targets, requested);
        if route != Route::CountTokens {
            return Local::Targets(targets);
        }
        let candidate = targets
            .iter()
            .find_map(|t| t.plan.as_ref().ok())
            .filter(|c| !c.model.is_empty())
            .cloned()
            .ok_or_else(|| {
                let msg = format!(
                    "Model not found for /v1/messages/count_tokens: {}",
                    shown(requested)
                );
                Refusal::new(404, "model_resolution", "model_not_found", msg)
            });
        Local::CountTokens { targets, candidate }
    }

    /// A bare id that only a non-default provider declares: every default target fails
    /// `model_resolution`; the refusal names the `provider/model` form that routes it.
    fn name_qualified_form(&self, targets: &mut [Target], requested: &str) {
        let bare = requested.trim();
        if targets.is_empty() || targets.iter().any(|t| t.explicit || t.plan.is_ok()) {
            return;
        }
        let Some(p) = self
            .providers
            .iter()
            .find(|p| p.models.iter().any(|m| m == bare))
        else {
            return;
        };
        for t in targets.iter_mut() {
            if let Err(a) = &mut t.plan {
                a.message.push_str(&format!(
                    " Model \"{bare}\" is declared by provider {}; request it as \"{}/{bare}\".",
                    p.name, p.name
                ));
            }
        }
    }

    fn utility_local(&self, route: Route, requested: &str, d: Declaration) -> Local {
        let kind = route.utility_kind().unwrap_or(UtilityKind::Embedding);
        let path = route.path();
        let trimmed = requested.trim();
        match self.utility.lookup(requested) {
            Some((p, e)) if e.kind == kind => Local::Utility(Candidate {
                provider: p.clone(),
                model: e.id.clone(),
                leg: Leg::OpenAiChat,
            }),
            Some((_, e)) => {
                let msg = format!(
                    "Model \"{trimmed}\" is a {} model served on {}, not on {path}.",
                    e.kind.name(),
                    e.kind.route()
                );
                Local::Refused(Refusal::new(400, "route", "wrong_route", msg))
            }
            None if d.catalog => {
                let msg = format!(
                    "Model \"{trimmed}\" is not a {} model; {path} serves only declared utility ids.",
                    kind.name()
                );
                Local::Refused(Refusal::new(400, "route", "wrong_route", msg))
            }
            None => {
                let msg = format!("Model not found for {path}: {}", shown(requested));
                Local::Refused(Refusal::new(
                    404,
                    "model_resolution",
                    "model_not_found",
                    msg,
                ))
            }
        }
    }

    /// 0013's strict allowlist: `<provider>/<id>` naming a `systemone` provider (exact name)
    /// and an id in its non-empty `models[]`.
    fn systemone_local(&self, requested: &str) -> Local {
        let hit = requested.trim().split_once('/').and_then(|(name, model)| {
            let p = self
                .providers
                .iter()
                .find(|p| p.name == name && p.kind == Kind::Systemone)?;
            (!p.models.is_empty() && p.models.iter().any(|m| m == model)).then(|| Candidate {
                provider: p.clone(),
                model: model.to_string(),
                // Unused: `Route::Systemone` has its own URL and header case in `upstream`.
                leg: Leg::OpenAiChat,
            })
        });
        match hit {
            Some(c) => Local::Systemone(c),
            None => {
                let msg = format!("Model not found for /v1/systemone: {}", shown(requested));
                Local::Refused(Refusal::new(
                    404,
                    "model_resolution",
                    "model_not_found",
                    msg,
                ))
            }
        }
    }
}

#[derive(Default)]
struct Status {
    /// The current rejection reason (`/health` `catalogError`).
    error: Option<String>,
    /// The last rejected pair revision (or read error), so a bad pair is checked and logged once.
    rejected: Option<String>,
    /// The rejection reason when the policy step rejected the triple (`/health` `policyError`).
    policy_error: Option<String>,
}

/// Check a catalog + optional utility pair together: the catalog first, then the utility
/// declaration against that catalog's chat ids (`utility::check`'s collision rule). The one
/// validation behind startup, the reload step, `check-catalog` and `--check-config`.
pub fn check_pair(
    static_providers: &[Arc<Provider>],
    catalog: &[u8],
    utility: Option<&[u8]>,
) -> Result<Catalog, String> {
    let mut cat = check(static_providers, catalog)?;
    if let Some(u) = utility {
        cat.utility = crate::utility::check(static_providers, &cat.providers, u)?;
    }
    Ok(cat)
}

/// The triple's bytes, read from the selected files (a read error names the file).
type TripleBytes = (Vec<u8>, Option<Vec<u8>>, Option<Vec<u8>>);

fn read_triple(
    path: &Path,
    utility: Option<&Path>,
    policy: Option<&Path>,
) -> Result<TripleBytes, String> {
    let c = std::fs::read(path).map_err(|e| format!("read catalog {}: {e}", path.display()))?;
    let u = match utility {
        Some(u) => Some(crate::utility::read(&u.to_path_buf())?),
        None => None,
    };
    let p = match policy {
        Some(p) => Some(crate::policy::read(p)?),
        None => None,
    };
    Ok((c, u, p))
}

/// A triple rejection: the reason, and whether the policy step (not the pair) rejected it.
#[derive(Debug)]
pub struct Rejection {
    pub reason: String,
    pub policy: bool,
}

/// Check the catalog + utility pair, then the policy against that pair and this node's names.
pub fn check_triple(
    static_providers: &[Arc<Provider>],
    node: &crate::policy::NodeContext,
    catalog: &[u8],
    utility: Option<&[u8]>,
    policy: Option<&[u8]>,
) -> Result<Catalog, Rejection> {
    let mut cat = check_pair(static_providers, catalog, utility).map_err(|reason| Rejection {
        reason,
        policy: false,
    })?;
    if let Some(p) = policy {
        let pol = crate::policy::check(p, node, &cat).map_err(|reason| Rejection {
            reason,
            policy: true,
        })?;
        cat.policy = Some(Arc::new(pol));
    }
    Ok(cat)
}

/// Read + check a pair from files, errors prefixed with the offending file (startup,
/// `check-catalog`, `--check-config`).
pub fn load_pair(
    static_providers: &[Arc<Provider>],
    path: &Path,
    utility: Option<&Path>,
) -> Result<Catalog, String> {
    load_triple(
        static_providers,
        &crate::policy::NodeContext::default(),
        path,
        utility,
        None,
    )
}

/// `load_pair` plus the serving policy at `policy` (checked against the pair and `node`).
pub fn load_triple(
    static_providers: &[Arc<Provider>],
    node: &crate::policy::NodeContext,
    path: &Path,
    utility: Option<&Path>,
    policy: Option<&Path>,
) -> Result<Catalog, String> {
    let (c, u, p) = read_triple(path, utility, policy)?;
    let mut cat = check(static_providers, &c).map_err(|e| format!("{}: {e}", path.display()))?;
    if let (Some(up), Some(ub)) = (utility, u) {
        cat.utility = crate::utility::check(static_providers, &cat.providers, &ub)
            .map_err(|e| format!("{} (against {}): {e}", up.display(), path.display()))?;
    }
    if let (Some(pp), Some(pb)) = (policy, p) {
        let pol = crate::policy::check(&pb, node, &cat)
            .map_err(|e| format!("{} (against {}): {e}", pp.display(), path.display()))?;
        cat.policy = Some(Arc::new(pol));
    }
    Ok(cat)
}

/// The live catalog holder: an atomically swapped `Arc<Catalog>` (the catalog + utility pair)
/// plus the one reload status.
pub struct Holder {
    current: RwLock<Arc<Catalog>>,
    status: Mutex<Status>,
    static_providers: Vec<Arc<Provider>>,
    path: Option<PathBuf>,
    utility_path: Option<PathBuf>,
    policy_path: Option<PathBuf>,
    node: crate::policy::NodeContext,
}

impl Holder {
    /// A holder that reloads the catalog from `path` (no utility file; see `spawn_reloader`).
    pub fn new(
        static_providers: Vec<Arc<Provider>>,
        initial: Catalog,
        path: Option<PathBuf>,
    ) -> Self {
        Holder {
            current: RwLock::new(Arc::new(initial)),
            status: Mutex::default(),
            static_providers,
            path,
            utility_path: None,
            policy_path: None,
            node: crate::policy::NodeContext::default(),
        }
    }

    /// Startup load: a missing or invalid catalog is a fatal error.
    pub fn load(static_providers: Vec<Arc<Provider>>, path: PathBuf) -> Result<Self, String> {
        Self::load_with_utility(static_providers, path, None)
    }

    /// Startup load of the pair: a missing or invalid catalog or utility file is fatal. `None` =
    /// no utility ids, nothing read or polled for it.
    pub fn load_with_utility(
        static_providers: Vec<Arc<Provider>>,
        path: PathBuf,
        utility_path: Option<PathBuf>,
    ) -> Result<Self, String> {
        let initial = load_pair(&static_providers, &path, utility_path.as_deref())?;
        let mut h = Self::new(static_providers, initial, Some(path));
        h.utility_path = utility_path;
        Ok(h)
    }

    /// Startup load of the triple: catalog, optional utility file, optional serving policy
    /// (`None` = no policy, nothing read or polled). A missing or invalid file is fatal.
    pub fn load_triple(
        static_providers: Vec<Arc<Provider>>,
        node: crate::policy::NodeContext,
        path: PathBuf,
        utility_path: Option<PathBuf>,
        policy_path: Option<PathBuf>,
    ) -> Result<Self, String> {
        let initial = load_triple(
            &static_providers,
            &node,
            &path,
            utility_path.as_deref(),
            policy_path.as_deref(),
        )?;
        let mut h = Self::new(static_providers, initial, Some(path));
        h.utility_path = utility_path;
        h.policy_path = policy_path;
        h.node = node;
        Ok(h)
    }

    /// Whether this holder carries a serving policy (`/health` adds the policy fields).
    pub fn has_policy(&self) -> bool {
        self.policy_path.is_some()
    }

    /// The policy step's rejection reason (`/health` `policyError`).
    pub fn policy_error(&self) -> Option<String> {
        self.status
            .lock()
            .map(|s| s.policy_error.clone())
            .unwrap_or(None)
    }

    /// The per-request snapshot: clone once at request entry.
    pub fn snapshot(&self) -> Arc<Catalog> {
        match self.current.read() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        }
    }

    /// The pair's rejection reason (`/health` `catalogError`).
    pub fn error(&self) -> Option<String> {
        self.status.lock().map(|s| s.error.clone()).unwrap_or(None)
    }

    fn swap(&self, next: Catalog) {
        let next = Arc::new(next);
        match self.current.write() {
            Ok(mut g) => *g = next,
            Err(p) => *p.into_inner() = next,
        }
    }

    /// One reload step over the pair: re-read the catalog and utility files, check them together
    /// and swap only when the pair is valid. An invalid pair or a read error on either file keeps
    /// the last good pair live, sets `catalogError`, and logs once per distinct pair revision
    /// (`<catalog revision>+<utility revision, or ->`). `Catalog.revision` stays the catalog
    /// file's own byte revision.
    pub fn poll_once(&self) {
        let Some(path) = &self.path else { return };
        let Ok(mut st) = self.status.lock() else {
            return;
        };
        let read = read_triple(
            path,
            self.utility_path.as_deref(),
            self.policy_path.as_deref(),
        );
        let (cbytes, ubytes, pbytes) = match read {
            Ok(p) => p,
            Err(reason) => {
                if st.rejected.as_deref() != Some(reason.as_str()) {
                    eprintln!(
                        "inference-router: catalog reload rejected, last good pair stays live: {reason}"
                    );
                    st.rejected = Some(reason.clone());
                }
                st.policy_error = reason
                    .starts_with("read serving policy")
                    .then(|| reason.clone());
                st.error = Some(reason);
                return;
            }
        };
        let crev = revision(&cbytes);
        let urev = ubytes.as_deref().map(revision);
        let prev = pbytes.as_deref().map(revision);
        let cur = self.snapshot();
        let cur_prev = cur.policy.as_ref().map(|p| p.revision.clone());
        if cur.revision == crev && cur.utility.revision == urev && cur_prev == prev {
            st.error = None;
            st.rejected = None;
            st.policy_error = None;
            return;
        }
        // `<catalog>+<utility or ->`, plus `+<policy>` when a policy is selected.
        let mut pair = format!("{crev}+{}", urev.as_deref().unwrap_or("-"));
        if let Some(p) = &prev {
            pair.push('+');
            pair.push_str(p);
        }
        if st.rejected.as_deref() == Some(pair.as_str()) {
            return;
        }
        let checked = check_triple(
            &self.static_providers,
            &self.node,
            &cbytes,
            ubytes.as_deref(),
            pbytes.as_deref(),
        );
        match checked {
            Ok(next) => {
                eprintln!("inference-router: catalog pair {pair} live");
                self.swap(next);
                st.error = None;
                st.rejected = None;
                st.policy_error = None;
            }
            Err(Rejection { reason, policy }) => {
                eprintln!(
                    "inference-router: catalog pair {pair} rejected, last good pair stays live: {reason}"
                );
                st.policy_error = policy.then(|| reason.clone());
                st.error = Some(reason);
                st.rejected = Some(pair);
            }
        }
    }

    /// Run `poll_once` every `interval` (no-op without a catalog path). Must run inside a tokio
    /// runtime.
    pub fn spawn_reloader(self: &Arc<Self>, interval: Duration) {
        if self.path.is_none() {
            return;
        }
        let me = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(interval);
            iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                iv.tick().await;
                let Some(h) = me.upgrade() else { break };
                h.poll_once();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::from_json;
    use serde_json::json;

    fn keys(k: &str) -> Option<String> {
        (k == "AUTH_STATIC_API_KEYS").then(|| "gk".to_string())
    }

    fn settings() -> crate::config::Settings {
        let text = include_str!("../../test/fixtures/gateway.config.fixture.json");
        from_json(&serde_json::from_str(text).unwrap(), &keys).unwrap()
    }

    const CATALOG: &str = include_str!("../../test/fixtures/catalog.router.fixture.json");

    fn with(provider: &str, models: Value) -> Result<Catalog, String> {
        let s = settings();
        let mut v: Value = serde_json::from_str(CATALOG).unwrap();
        v["providers"][provider]["models"] = models;
        check(&s.providers, v.to_string().as_bytes())
    }

    #[test]
    fn empty_models_on_a_credentialed_provider_is_rejected() {
        let e = with("openrouter", serde_json::json!([])).unwrap_err();
        assert!(e.contains("empty on a credentialed provider"), "{e}");
    }

    #[test]
    fn preset_ids_only_on_openrouter_legs() {
        let ok = with("openrouter", serde_json::json!([{"id": "@preset/x"}])).unwrap();
        let or = ok
            .providers
            .iter()
            .find(|p| p.name == "openrouter")
            .unwrap();
        assert_eq!(or.models, ["@preset/x"]);
        assert!(with(
            "or-anthropic",
            serde_json::json!([{"id": "@preset/a.b_c-1"}])
        )
        .is_ok());
        let e = with("claude-local", serde_json::json!([{"id": "@preset/x"}])).unwrap_err();
        assert!(e.contains("accepted only on"), "{e}");
        let e = with("openrouter", serde_json::json!([{"id": "@preset/Bad"}])).unwrap_err();
        assert!(e.contains("@preset/<slug>"), "{e}");
    }

    #[test]
    fn rejects_duplicates_unknown_providers_consumers_and_levels() {
        let e = with("openrouter", serde_json::json!([{"id": "a"}, {"id": "a"}])).unwrap_err();
        assert!(e.contains("duplicate model id"), "{e}");
        let e = with(
            "openrouter",
            serde_json::json!([{"id": "a", "consumers": ["webui"]}]),
        )
        .unwrap_err();
        assert!(e.contains("is not one of"), "{e}");
        let e = with(
            "openrouter",
            serde_json::json!([{"id": "a", "effortKwargs": {"huge": {}}}]),
        )
        .unwrap_err();
        assert!(e.contains("level \"huge\""), "{e}");
        let e = with("openrouter", serde_json::json!([{"id": "a", "bogus": 1}])).unwrap_err();
        assert!(e.contains("unknown field `bogus`"), "{e}");
        let s = settings();
        let mut v: Value = serde_json::from_str(CATALOG).unwrap();
        v["providers"]["nope"] = serde_json::json!({"models": [{"id": "m"}]});
        let e = check(&s.providers, v.to_string().as_bytes()).unwrap_err();
        assert!(e.contains("names no provider"), "{e}");
        v["providers"].as_object_mut().unwrap().remove("nope");
        v["providers"].as_object_mut().unwrap().remove("anthropic");
        let e = check(&s.providers, v.to_string().as_bytes()).unwrap_err();
        assert!(e.contains("no entry for static provider"), "{e}");
    }

    #[test]
    fn revision_is_stable_hex() {
        assert_eq!(revision(b""), "cbf29ce484222325");
        assert_eq!(revision(CATALOG.as_bytes()).len(), 16);
    }

    #[test]
    fn committed_exposures_parse_and_are_never_routed() {
        let s = settings();
        let cat = check(&s.providers, CATALOG.as_bytes()).unwrap();
        // Invariants only, never live catalog visibility (precedent 04a0511): every committed
        // exposure record parses, and no exposure key is a provider model -- the set both routing
        // and `/v1/models` (`listing::models`, `provider/model`) are built from.
        let raw: Value = serde_json::from_str(CATALOG).unwrap();
        let raw_len = raw["exposures"].as_object().map_or(0, |m| m.len());
        assert_eq!(cat.exposures.len(), raw_len);
        let routed: Vec<&String> = cat.providers.iter().flat_map(|p| &p.models).collect();
        for (key, _) in &cat.exposures {
            assert!(!routed.contains(&key), "{key} is routed");
        }
        let local = &cat
            .entries
            .iter()
            .find(|(n, _)| n == "claude-local")
            .unwrap()
            .1;
        assert!(local
            .iter()
            .all(|e| e.model_key.is_some() && e.consumers.is_some()));
    }

    #[test]
    fn openwebui_is_a_consumer_and_model_key_rules_hold() {
        let ok = with(
            "openrouter",
            json!([{"id": "a", "consumers": ["cc", "openwebui", "router"]}]),
        );
        assert!(ok.is_ok(), "{ok:?}");
        let e = with(
            "openrouter",
            json!([{"id": "a", "modelKey": "k", "consumers": []}]),
        )
        .unwrap_err();
        assert!(e.contains("modelKey is accepted only on"), "{e}");
        let e = with("claude-local", json!([{"id": "a", "modelKey": "k"}])).unwrap_err();
        assert!(e.contains("must carry consumers"), "{e}");
        let e = with(
            "claude-local",
            json!([{"id": "a", "modelKey": "k", "consumers": []}, {"id": "b", "modelKey": "k", "consumers": []}]),
        )
        .unwrap_err();
        assert!(e.contains("duplicate model key"), "{e}");
    }

    #[test]
    fn exposure_records_are_strict() {
        let s = settings();
        let base: Value = serde_json::from_str(CATALOG).unwrap();
        let try_exp = |key: &str, rec: Value| {
            let mut v = base.clone();
            v["exposures"][key] = rec;
            check(&s.providers, v.to_string().as_bytes())
        };
        assert!(try_exp("new-key", json!({"consumers": []})).is_ok());
        let e = try_exp("new-key", json!({"consumers": ["webui"]})).unwrap_err();
        assert!(e.contains("is not one of"), "{e}");
        let e = try_exp("new-key", json!({"consumers": ["cc"]})).unwrap_err();
        assert!(e.contains("needs a routed gateway id"), "{e}");
        let e = try_exp("new-key", json!({"consumers": [], "gateway_id": null})).unwrap_err();
        assert!(e.contains("unknown field `gateway_id`"), "{e}");
        let e = try_exp("nemotron-3-nano-4B-UD-Q4_K_XL", json!({"consumers": []})).unwrap_err();
        assert!(e.contains("already on a routed entry"), "{e}");
    }

    fn native_rows() -> Value {
        json!({"low": {"reasoning_effort": "low"}, "medium": {"reasoning_effort": "low"},
               "high": {"reasoning_effort": "high"}, "xhigh": {"reasoning_effort": "xhigh"},
               "max": {"reasoning_effort": "xhigh"}, "disabled": {"enable_thinking": false}})
    }

    fn native(mode: &str, rows: Option<Value>) -> Result<Catalog, String> {
        let mut m = json!({"id": "s", "effortDelivery": mode});
        if let Some(r) = rows {
            m["effortKwargs"] = r;
        }
        with("claude-local", json!([m]))
    }

    #[test]
    fn effort_delivery_is_threaded_and_its_rows_are_checked() {
        let c = native("output_config", Some(native_rows())).unwrap();
        let p = c
            .providers
            .iter()
            .find(|p| p.name == "claude-local")
            .unwrap();
        assert!(p.native_effort.contains("s"));
        let c = native("chat_template_kwargs", Some(native_rows())).unwrap();
        let p = c
            .providers
            .iter()
            .find(|p| p.name == "claude-local")
            .unwrap();
        assert!(p.native_effort.is_empty());
        let bad = |rows: Value, needle: &str| {
            let e = native("output_config", Some(rows)).unwrap_err();
            assert!(e.contains("\"s\"") && e.contains(needle), "{e}");
        };
        let mut r = native_rows();
        r["low"]["extra"] = json!(1);
        bad(r, "level \"low\"");
        let mut r = native_rows();
        r["max"] = json!({"reasoning_effort": "high", "enable_thinking": false});
        bad(r, "level \"max\"");
        let mut r = native_rows();
        r["high"] = json!({"reasoning_effort": "bogus"});
        bad(r, "level \"high\"");
        let mut r = native_rows();
        r["medium"] = json!({});
        bad(r, "level \"medium\"");
        let mut r = native_rows();
        r.as_object_mut().unwrap().remove("xhigh");
        bad(r, "complete map");
        let e = native("bogus", Some(native_rows())).unwrap_err();
        assert!(e.contains("effortDelivery \"bogus\""), "{e}");
        let e = native("output_config", None).unwrap_err();
        assert!(e.contains("needs effortKwargs"), "{e}");
        let e = with(
            "openrouter",
            json!([{"id": "a", "effortDelivery": "output_config", "effortKwargs": native_rows()}]),
        )
        .unwrap_err();
        assert!(e.contains("accepted only on"), "{e}");
    }
}
