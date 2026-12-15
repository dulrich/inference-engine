//! The serving policy (`router/catalog/serving-policy.json`, schema `serving-policy-v1`, plan
//! `inference-console-serving-views` WP-1): model grouping, enablement, consumer labels, picker
//! visibility and per-principal permission. A separate file the catalog never names, located only
//! by `GATEWAY_POLICY_PATH`, reloaded with the catalog and utility files as one triple
//! (`catalog::Holder`). This module parses and validates it; the federation relay
//! (`caller_allows`, `serve_label`) enforces it.
//!
//! Strict inside known sections (`deny_unknown_fields`), tolerant of unknown top-level sections
//! (each one is a `policyWarnings` entry), so a later section never breaks a rollback between two
//! policy-aware builds.

use crate::catalog::{prefixed, revision, Catalog};
use crate::config::{Credential, Env, Kind, Provider, Settings};
use crate::effort::{self, Effort};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const SCHEMA: &str = "serving-policy-v1";
/// The known top-level keys; anything else is ignored with a warning.
pub const SECTIONS: [&str; 6] = [
    "schema",
    "models",
    "enablement",
    "labels",
    "picker",
    "allow",
];
/// The shared local key's principal name (every loopback tool).
pub const LOCAL_PRINCIPAL: &str = "local";
/// Codex id suffixes that win over the body's effort (`sidecar/rs/src/protocol.rs`).
const CODEX_SUFFIXES: [&str; 3] = ["-low", "-medium", "-high"];

/// One label target: a served id on a named node.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Ref {
    pub node: String,
    pub id: String,
}

/// A consumer label: `model-effort` → an ordered target list inside one model group.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Label {
    pub name: String,
    pub group: String,
    /// One of `effort::REQUESTABLE`, or `null` (utility labels, or leave the client's).
    pub effort: Option<String>,
    pub targets: Vec<Ref>,
    #[serde(default)]
    pub tombstone: bool,
}

/// Picker visibility per picker consumer (`openwebui` raw ids only).
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Picker {
    #[serde(default)]
    pub cc: Vec<String>,
    #[serde(default)]
    pub openwebui: Vec<String>,
}

/// group → node → member ids.
pub type Models = BTreeMap<String, BTreeMap<String, Vec<String>>>;
/// node → group → enabled (absent = enabled).
pub type Enablement = BTreeMap<String, BTreeMap<String, bool>>;
/// enforcing node → principal → allowed ids/labels (narrows inside the `clients[]` ceiling).
pub type Allow = BTreeMap<String, BTreeMap<String, Vec<String>>>;

/// A validated policy. `warnings` are the `/health` `policyWarnings`.
#[derive(Clone, Debug, Default)]
pub struct Policy {
    pub revision: String,
    pub warnings: Vec<String>,
    pub models: Models,
    pub enablement: Enablement,
    pub labels: BTreeMap<String, Label>,
    pub picker: Picker,
    pub allow: Allow,
}

/// What a validator knows about the node it runs for: names only, never keys.
#[derive(Clone, Debug, Default)]
pub struct NodeContext {
    /// `nodeName`; `None` = an unnamed node (no ref or slice is "self").
    pub node: Option<String>,
    /// Configured peer names.
    pub peers: Vec<String>,
    /// `clients[]` names (the principals besides `local`).
    pub clients: Vec<String>,
    /// Nodes known to be reached through a chained `upstream-gateway` provider (fleet mode maps
    /// each chain's baseurl to a peer entry of another node; a lone router knows none).
    pub chains: Vec<String>,
    /// The config has an `upstream-gateway` provider (a chain whose destination is undeclared).
    pub chained: bool,
}

impl NodeContext {
    /// The one constructor: the node, peer and client names, the chain destinations known for
    /// this node, and its providers (`chained` = any `upstream-gateway` provider).
    pub fn new(
        node: Option<String>,
        peers: Vec<String>,
        clients: Vec<String>,
        chains: Vec<String>,
        providers: &[Arc<Provider>],
    ) -> NodeContext {
        NodeContext {
            node,
            peers,
            clients,
            chains,
            chained: providers
                .iter()
                .any(|p| p.credential == Credential::UpstreamGateway),
        }
    }

    /// A lone router's context: its settings' names, no known chain destination.
    pub fn from_settings(s: &Settings) -> NodeContext {
        Self::new(
            s.node_name.clone(),
            s.peers.iter().map(|p| p.name.clone()).collect(),
            s.clients.iter().map(|c| c.name.clone()).collect(),
            Vec::new(),
            &s.providers,
        )
    }

    fn is_self(&self, node: &str) -> bool {
        self.node.as_deref() == Some(node)
    }

    /// How a ref naming `node` is reached from here.
    pub fn reach(&self, node: &str) -> Reach {
        if self.is_self(node) {
            Reach::Local
        } else if self.peers.iter().any(|p| p == node) {
            Reach::Peer
        } else if self.chains.iter().any(|c| c == node) {
            Reach::Chain
        } else if self.chained {
            Reach::UndeclaredChain
        } else {
            Reach::Unreachable
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    Local,
    Peer,
    Chain,
    /// Possibly through a chain whose destination node is not declared (warning).
    UndeclaredChain,
    /// Not reachable from this node (warning here; fleet mode rejects a label no node can use).
    Unreachable,
}

/// `GATEWAY_POLICY_PATH` (unset or empty = no policy, today's behaviour).
pub fn path_from_env(env: Env) -> Option<PathBuf> {
    crate::env::trimmed(env("GATEWAY_POLICY_PATH")).map(PathBuf::from)
}

pub fn read(path: &Path) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| format!("read serving policy {}: {e}", path.display()))
}

/// The label id grammar: `^[a-z0-9][a-z0-9.-]*$`.
pub fn label_id_ok(id: &str) -> bool {
    let mut c = id.chars();
    matches!(c.next(), Some(x) if x.is_ascii_lowercase() || x.is_ascii_digit())
        && c.all(|x| x.is_ascii_lowercase() || x.is_ascii_digit() || x == '.' || x == '-')
}

fn section<T: for<'de> Deserialize<'de> + Default>(
    raw: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<T, String> {
    match raw.get(key) {
        None => Ok(T::default()),
        Some(v) => T::deserialize(v).map_err(|e| format!("serving policy {key}: {e}")),
    }
}

/// Parse a candidate without cross-checks (shape, schema, unknown-section warnings).
pub fn parse(bytes: &[u8]) -> Result<Policy, String> {
    let v: Value = serde_json::from_slice(bytes).map_err(|e| format!("serving policy: {e}"))?;
    let raw = v
        .as_object()
        .ok_or("serving policy: the top level is not an object")?;
    match raw.get("schema").and_then(Value::as_str) {
        Some(SCHEMA) => {}
        other => {
            return Err(format!(
                "serving policy: schema {other:?} is not {SCHEMA:?}"
            ))
        }
    }
    let warnings = raw
        .keys()
        .filter(|k| !SECTIONS.contains(&k.as_str()))
        .map(|k| format!("unknown top-level section {k:?} ignored"))
        .collect();
    Ok(Policy {
        revision: revision(bytes),
        warnings,
        models: section(raw, "models")?,
        enablement: section(raw, "enablement")?,
        labels: section(raw, "labels")?,
        picker: section(raw, "picker")?,
        allow: section(raw, "allow")?,
    })
}

/// What a declared id is on this node, for effort deliverability.
enum Served<'a> {
    Chat {
        provider: &'a crate::config::Provider,
        model: String,
    },
    Utility,
}

fn served<'a>(cat: &'a Catalog, id: &str) -> Option<Served<'a>> {
    let id = id.trim();
    let chat = cat
        .providers
        .iter()
        .find_map(|p| {
            p.models
                .iter()
                .find(|m| prefixed(&p.name, m, id))
                .map(|m| (p, m))
        })
        .or_else(|| {
            cat.providers
                .iter()
                .find_map(|p| p.models.iter().find(|m| *m == id).map(|m| (p, m)))
        });
    if let Some((p, m)) = chat {
        return Some(Served::Chat {
            provider: p,
            model: m.clone(),
        });
    }
    cat.utility.lookup(id).map(|_| Served::Utility)
}

/// Whether `(id, effort)` is deliverable on this node (the design rule), else why not.
fn deliverable(cat: &Catalog, id: &str, effort: Option<&str>) -> Result<(), String> {
    let Some(s) = served(cat, id) else {
        return Err(format!("{id:?} is not declared on this node"));
    };
    let Some(level) = effort else { return Ok(()) };
    let (p, model) = match s {
        Served::Utility => {
            return Err(format!(
                "{id:?} is a utility id; a utility label's effort must be null"
            ))
        }
        Served::Chat { provider, model } => (provider, model),
    };
    if p.kind == Kind::Systemone {
        return Err(format!(
            "{id:?} is a systemone id; labels never resolve there"
        ));
    }
    if p.native_messages {
        // Rows name only `effort::ALL` keys (`config::check_effort_levels`).
        let row = p
            .effort_kwargs
            .get(&model)
            .zip(Effort::parse(level))
            .and_then(|(rows, l)| effort::row_for(rows, l));
        if row.is_some() {
            return Ok(());
        }
        return Err(format!(
            "effort {level:?} is not deliverable on {id:?}: no effortKwargs row for it (or \"high\" for xhigh/max)"
        ));
    }
    if p.kind == Kind::Anthropic {
        let codex = p.sidecar && p.credential != Credential::UpstreamGateway;
        if codex && CODEX_SUFFIXES.iter().any(|s| model.ends_with(s)) {
            return Err(format!(
                "effort {level:?} is not deliverable on {id:?}: a codex effort-suffix id wins over the body"
            ));
        }
        return Ok(());
    }
    Err(format!(
        "effort {level:?} is not deliverable on {id:?}: provider {} does not carry output_config effort",
        p.name
    ))
}

fn declared(cat: &Catalog, id: &str) -> bool {
    cat.declaration(id).declared()
}

/// Parse and cross-check a candidate against this node's catalog + utility pair and names.
pub fn check(bytes: &[u8], ctx: &NodeContext, cat: &Catalog) -> Result<Policy, String> {
    let mut p = parse(bytes)?;
    let me = ctx.node.as_deref();
    let err = |m: String| Err(format!("serving policy: {m}"));
    // models: members on this node exist here; one group per member per node.
    for (group, nodes) in &p.models {
        if group.trim().is_empty() {
            return err("models: empty group name".into());
        }
        for (node, ids) in nodes {
            for id in ids {
                if Some(node.as_str()) == me && !declared(cat, id) {
                    return err(format!(
                        "models[{group:?}][{node:?}]: {id:?} is not declared on this node"
                    ));
                }
                let dup = p.models.iter().any(|(g, ns)| {
                    g != group && ns.get(node).is_some_and(|l| l.iter().any(|x| x == id))
                });
                if dup || ids.iter().filter(|x| *x == id).count() > 1 {
                    return err(format!(
                        "models[{group:?}][{node:?}]: {id:?} is a member of more than one group (or listed twice)"
                    ));
                }
            }
        }
    }
    // labels.
    let mut warnings = Vec::new();
    for (id, l) in &p.labels {
        if !label_id_ok(id) {
            return err(format!(
                "label {id:?}: an id must match [a-z0-9][a-z0-9.-]*"
            ));
        }
        if declared(cat, id) {
            return err(format!(
                "label {id:?} collides with a catalog or utility id on this node"
            ));
        }
        if !p.models.contains_key(&l.group) {
            return err(format!(
                "label {id:?}: group {:?} is not in models",
                l.group
            ));
        }
        if let Some(e) = &l.effort {
            if Effort::parse_requestable(e).is_none() {
                return err(format!(
                    "label {id:?}: effort {e:?} is not one of {:?} or null",
                    crate::effort::REQUESTABLE
                ));
            }
        }
        if l.tombstone {
            continue;
        }
        if l.targets.is_empty() {
            return err(format!("label {id:?}: no targets (tombstone it instead)"));
        }
        for t in &l.targets {
            let member = p.models[&l.group]
                .get(&t.node)
                .is_some_and(|m| m.iter().any(|x| x == &t.id));
            if !member {
                return err(format!(
                    "label {id:?}: target {}:{} is not a member of group {:?} (a cross-group ref is a new label)",
                    t.node, t.id, l.group
                ));
            }
            match ctx.reach(&t.node) {
                Reach::Local => deliverable(cat, &t.id, l.effort.as_deref())
                    .map_err(|e| format!("serving policy: label {id:?}: {e}"))?,
                Reach::Peer | Reach::Chain => {}
                Reach::UndeclaredChain => warnings.push(format!(
                    "label {id:?}: target node {:?} is reachable only through a chain whose destination is undeclared",
                    t.node
                )),
                Reach::Unreachable => warnings.push(format!(
                    "label {id:?}: target node {:?} is unreachable from this node",
                    t.node
                )),
            }
        }
    }
    let is_label = |x: &str| p.labels.contains_key(x);
    // picker.
    if let Some(x) = p.picker.openwebui.iter().find(|x| is_label(x)) {
        return err(format!(
            "picker.openwebui: {x:?} is a label; openwebui takes raw ids only"
        ));
    }
    for (name, list) in [("cc", &p.picker.cc), ("openwebui", &p.picker.openwebui)] {
        for (i, x) in list.iter().enumerate() {
            if x.trim().is_empty() || list[..i].contains(x) {
                return err(format!("picker.{name}: {x:?} is empty or listed twice"));
            }
        }
    }
    // This node's own slices only; other nodes' are fleet mode's.
    if let Some(me) = me {
        if let Some(slice) = p.allow.get(me) {
            for (principal, ids) in slice {
                if principal != LOCAL_PRINCIPAL && !ctx.clients.iter().any(|c| c == principal) {
                    return err(format!(
                        "allow[{me:?}]: principal {principal:?} is neither \"local\" nor a clients[] name of this node"
                    ));
                }
                if let Some(x) = ids.iter().find(|x| !is_label(x) && !declared(cat, x)) {
                    return err(format!(
                        "allow[{me:?}][{principal:?}]: {x:?} is neither a label nor an id declared on this node"
                    ));
                }
            }
        }
        if let Some(slice) = p.enablement.get(me) {
            if let Some(g) = slice
                .keys()
                .find(|g| !p.models.contains_key(*g) && !declared(cat, g))
            {
                return err(format!(
                    "enablement[{me:?}]: {g:?} is neither a models group nor an id declared on this node"
                ));
            }
        }
    }
    p.warnings.extend(warnings);
    Ok(p)
}

/// Whether `requested` names a label id (exact, untrimmed match is the caller's).
pub fn is_label(p: &Policy, requested: &str) -> bool {
    p.labels.contains_key(requested.trim())
}

/// The label-ratchet comparison (also run by `router/test/serving-policy-ratchet.test.mjs`):
/// every label of `old` is in `new` with the same group and effort, never un-tombstoned.
pub fn ratchet(old: &Policy, new: &Policy) -> Result<(), String> {
    for (id, o) in &old.labels {
        let Some(n) = new.labels.get(id) else {
            return Err(format!("label {id:?} was removed (tombstone it instead)"));
        };
        if n.group != o.group || n.effort != o.effort {
            return Err(format!(
                "label {id:?} changed its group or effort (a new meaning is a new label)"
            ));
        }
        if o.tombstone && !n.tombstone {
            return Err(format!("label {id:?} was un-tombstoned"));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- fleet mode

/// One node's selected declarations in a repo checkout (the `router/install.sh` rule): config
/// `router/nodes/<n>.gateway.config.json`; catalog `router/nodes/<n>.catalog.json` else
/// `router/catalog/catalog.json`; utility `router/nodes/<n>.utility.json` else
/// `router/catalog/utility.json`; codex model file `router/nodes/<n>.codex-models.json` else
/// `router/catalog/codex-models.json` when present, else none.
#[derive(Clone, Debug)]
pub struct NodeFiles {
    pub stem: String,
    pub config: PathBuf,
    pub catalog: PathBuf,
    pub utility: PathBuf,
    pub codex_models: Option<PathBuf>,
}

pub fn fleet_nodes(repo: &Path) -> Result<Vec<NodeFiles>, String> {
    let router = repo.join("router");
    let nodes = router.join("nodes");
    let mut stems: Vec<String> = std::fs::read_dir(&nodes)
        .map_err(|e| format!("read {}: {e}", nodes.display()))?
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter_map(|f| f.strip_suffix(".gateway.config.json").map(str::to_string))
        .collect();
    stems.sort();
    let own = |stem: &str, kind: &str, default: PathBuf| {
        let p = nodes.join(format!("{stem}.{kind}.json"));
        if p.is_file() {
            p
        } else {
            default
        }
    };
    Ok(stems
        .into_iter()
        .map(|s| NodeFiles {
            config: nodes.join(format!("{s}.gateway.config.json")),
            catalog: own(&s, "catalog", router.join("catalog/catalog.json")),
            utility: own(&s, "utility", router.join("catalog/utility.json")),
            codex_models: Some(own(
                &s,
                "codex-models",
                router.join("catalog/codex-models.json"),
            ))
            .filter(|p| p.is_file()),
            stem: s,
        })
        .collect())
}

/// `check-catalog --fleet`: validate `policy` against every node of the repo — each node's own
/// slices against its clients, every label ref against the owning node's catalog, utility and
/// config (effort included) — and that every live label has a ref some route can reach from each
/// node, and names only fleet nodes. Ok = one `node <name> ok <catalog revision>` line per node.
pub fn check_fleet(repo: &Path, policy: &Path) -> Result<Vec<String>, String> {
    let bytes = read(policy)?;
    let files = fleet_nodes(repo)?;
    let mut nodes = Vec::new();
    for f in &files {
        let s = crate::config::check_file(&f.config.to_string_lossy())?;
        let name = s.node_name.clone().unwrap_or_else(|| f.stem.clone());
        nodes.push((f, s, name));
    }
    let mut failures = Vec::new();
    let mut ok = Vec::new();
    let names: Vec<String> = nodes.iter().map(|(_, _, n)| n.clone()).collect();
    for (f, s, name) in &nodes {
        // A chain's destination: the node another node's peer entry names at the same baseurl.
        let mut chains: Vec<String> = Vec::new();
        for p in s
            .providers
            .iter()
            .filter(|p| p.credential == Credential::UpstreamGateway)
        {
            let url = p.baseurl.as_deref().unwrap_or("").trim_end_matches('/');
            for (_, other, _) in &nodes {
                for peer in &other.peers {
                    if peer.baseurl.trim_end_matches('/') == url && !chains.contains(&peer.name) {
                        chains.push(peer.name.clone());
                    }
                }
            }
        }
        let ctx = NodeContext::new(
            Some(name.clone()),
            s.peers.iter().map(|p| p.name.clone()).collect(),
            s.clients.iter().map(|c| c.name.clone()).collect(),
            chains,
            &s.providers,
        );
        let pair = crate::catalog::Sources {
            catalog: f.catalog.clone(),
            utility: Some(f.utility.clone()),
            policy: None,
            codex_models: f.codex_models.clone(),
        };
        let cat = match crate::catalog::load(&s.providers, &NodeContext::default(), &pair) {
            Ok(c) => c,
            Err(e) => {
                failures.push(format!("node {name}: {e}"));
                continue;
            }
        };
        let pol = match check(&bytes, &ctx, &cat) {
            Ok(p) => p,
            Err(e) => {
                failures.push(format!("node {name}: {e}"));
                continue;
            }
        };
        for (id, l) in pol.labels.iter().filter(|(_, l)| !l.tombstone) {
            if let Some(t) = l.targets.iter().find(|t| !names.contains(&t.node)) {
                failures.push(format!(
                    "node {name}: label {id:?} names node {:?}, which is not a fleet node",
                    t.node
                ));
            }
            let usable = l.targets.iter().any(|t| {
                matches!(
                    ctx.reach(&t.node),
                    Reach::Local | Reach::Peer | Reach::Chain
                )
            });
            if !usable {
                failures.push(format!(
                    "node {name}: label {id:?} has no target reachable from this node"
                ));
            }
        }
        for slice in pol.allow.keys().chain(pol.enablement.keys()) {
            if !names.contains(slice) {
                failures.push(format!(
                    "node {name}: policy slice {slice:?} names no fleet node"
                ));
            }
        }
        ok.push(format!("node {name} ok {}", cat.revision));
    }
    if failures.is_empty() {
        Ok(ok)
    } else {
        failures.dedup();
        Err(failures.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grammar() {
        for ok in ["a", "qwen4-high", "0.9b", "a.b-c"] {
            assert!(label_id_ok(ok), "{ok}");
        }
        for bad in ["", "-a", "A", "a/b", "a_b", ".a", "a b"] {
            assert!(!label_id_ok(bad), "{bad}");
        }
    }

    #[test]
    fn unknown_sections_warn_and_schema_is_required() {
        let p = parse(br#"{"schema":"serving-policy-v1","later":{}}"#).unwrap();
        assert_eq!(p.warnings.len(), 1);
        assert!(parse(br#"{"schema":"x"}"#).is_err());
        let e = parse(br#"{"schema":"serving-policy-v1","picker":{"cc":[],"x":1}}"#).unwrap_err();
        assert!(e.contains("unknown field `x`"), "{e}");
    }
}
