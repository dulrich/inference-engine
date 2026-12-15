//! The sources a load reads (catalog, optional utility file, optional serving policy), the one
//! check over them with its typed rejection, and the live `Holder` with its reload status.

use super::{check as check_catalog, revision, Catalog};
use crate::config::Provider;
use crate::policy::NodeContext;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

/// The files one load reads: the catalog, the optional utility declaration (`None` = no utility
/// ids, nothing read or polled for it) and the optional serving policy (`None` = no policy).
#[derive(Clone, Debug)]
pub struct Sources {
    pub catalog: PathBuf,
    pub utility: Option<PathBuf>,
    pub policy: Option<PathBuf>,
    /// The optional codex model file (`None` = codex effort sets unknown, nothing read).
    pub codex_models: Option<PathBuf>,
}

/// The bytes read from one `Sources`.
pub struct SourceBytes {
    pub catalog: Vec<u8>,
    pub utility: Option<Vec<u8>>,
    pub policy: Option<Vec<u8>>,
    pub codex_models: Option<Vec<u8>>,
}

/// The source a rejection is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Catalog,
    Utility,
    Policy,
    CodexModels,
}

/// A load rejection: the source it is about, whether reading it (not validating it) failed, and
/// the reason. A read reason already names its file; a validation reason does not.
#[derive(Debug)]
pub struct Rejection {
    pub stage: Stage,
    pub read: bool,
    pub reason: String,
}

impl Rejection {
    fn read(stage: Stage, reason: String) -> Rejection {
        Rejection {
            stage,
            read: true,
            reason,
        }
    }

    fn invalid(stage: Stage, reason: String) -> Rejection {
        Rejection {
            stage,
            read: false,
            reason,
        }
    }

    /// The reason prefixed with the offending file (startup, `check-catalog`, `--check-config`):
    /// `<catalog>: …`, `<utility> (against <catalog>): …`, `<policy> (against <catalog>): …`.
    pub fn located(self, sources: &Sources) -> String {
        let cat = sources.catalog.display();
        let against = |p: &Option<PathBuf>| {
            let p = p.as_deref().map(|p| p.display().to_string());
            format!("{} (against {cat}): {}", p.unwrap_or_default(), self.reason)
        };
        match (self.read, self.stage) {
            (true, _) => self.reason.clone(),
            (false, Stage::Catalog) => format!("{cat}: {}", self.reason),
            (false, Stage::Utility) => against(&sources.utility),
            (false, Stage::Policy) => against(&sources.policy),
            // Validated standalone: never against the catalog.
            (false, Stage::CodexModels) => format!(
                "{}: {}",
                sources
                    .codex_models
                    .as_deref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
                self.reason
            ),
        }
    }
}

impl Sources {
    /// Only a catalog file: no utility ids, no policy.
    pub fn catalog(path: PathBuf) -> Sources {
        Sources {
            catalog: path,
            utility: None,
            policy: None,
            codex_models: None,
        }
    }

    /// Read the selected files in order (catalog, utility, policy); a read error names the file.
    pub fn read(&self) -> Result<SourceBytes, Rejection> {
        let catalog = std::fs::read(&self.catalog).map_err(|e| {
            Rejection::read(
                Stage::Catalog,
                format!("read catalog {}: {e}", self.catalog.display()),
            )
        })?;
        let utility = match &self.utility {
            Some(u) => {
                Some(crate::utility::read(u).map_err(|r| Rejection::read(Stage::Utility, r))?)
            }
            None => None,
        };
        let policy = match &self.policy {
            Some(p) => Some(crate::policy::read(p).map_err(|r| Rejection::read(Stage::Policy, r))?),
            None => None,
        };
        let codex_models = match &self.codex_models {
            Some(p) => Some(
                crate::codex_models::read(p).map_err(|r| Rejection::read(Stage::CodexModels, r))?,
            ),
            None => None,
        };
        Ok(SourceBytes {
            catalog,
            utility,
            policy,
            codex_models,
        })
    }
}

/// Check what a load read: the catalog first, then the utility declaration against that
/// catalog's chat ids (`utility::check`'s collision rule), then the policy against both and this
/// node's names. The one validation behind startup, the reload step, `check-catalog` and
/// `--check-config`.
pub fn check_sources(
    static_providers: &[Arc<Provider>],
    node: &NodeContext,
    bytes: &SourceBytes,
) -> Result<Catalog, Rejection> {
    let mut cat = check_catalog(static_providers, &bytes.catalog)
        .map_err(|r| Rejection::invalid(Stage::Catalog, r))?;
    if let Some(u) = &bytes.utility {
        cat.utility = crate::utility::check(static_providers, &cat.providers, u)
            .map_err(|r| Rejection::invalid(Stage::Utility, r))?;
    }
    if let Some(c) = &bytes.codex_models {
        cat.codex =
            crate::codex_models::check(c).map_err(|r| Rejection::invalid(Stage::CodexModels, r))?;
    }
    if let Some(p) = &bytes.policy {
        let pol = crate::policy::check(p, node, &cat)
            .map_err(|r| Rejection::invalid(Stage::Policy, r))?;
        cat.policy = Some(Arc::new(pol));
    }
    Ok(cat)
}

/// Read and check `sources`, the error prefixed with the offending file (startup,
/// `check-catalog`, `--check-config`, `check-catalog --fleet`).
pub fn load(
    static_providers: &[Arc<Provider>],
    node: &NodeContext,
    sources: &Sources,
) -> Result<Catalog, String> {
    sources
        .read()
        .and_then(|b| check_sources(static_providers, node, &b))
        .map_err(|r| r.located(sources))
}

#[derive(Default)]
struct Status {
    /// The current rejection reason (`/health` `catalogError`).
    error: Option<String>,
    /// The last rejected pair revision (or read error), so a bad pair is checked and logged once.
    rejected: Option<String>,
    /// The rejection reason when the policy source was rejected (`/health` `policyError`).
    policy_error: Option<String>,
}

impl Status {
    fn reject(&mut self, r: Rejection) {
        self.policy_error = (r.stage == Stage::Policy).then(|| r.reason.clone());
        self.error = Some(r.reason);
    }

    fn clear(&mut self) {
        self.error = None;
        self.rejected = None;
        self.policy_error = None;
    }
}

/// The live catalog holder: an atomically swapped `Arc<Catalog>` (the catalog + utility pair)
/// plus the one reload status.
pub struct Holder {
    current: RwLock<Arc<Catalog>>,
    status: Mutex<Status>,
    static_providers: Vec<Arc<Provider>>,
    /// `None` = a fixed holder (nothing read or polled).
    sources: Option<Sources>,
    node: NodeContext,
}

impl Holder {
    /// Startup load: a missing or invalid file is fatal. The holder reloads `sources` (see
    /// `spawn_reloader`).
    pub fn load(
        static_providers: Vec<Arc<Provider>>,
        node: NodeContext,
        sources: Sources,
    ) -> Result<Self, String> {
        let initial = load(&static_providers, &node, &sources)?;
        Ok(Holder {
            current: RwLock::new(Arc::new(initial)),
            status: Mutex::default(),
            static_providers,
            sources: Some(sources),
            node,
        })
    }

    /// A fixed holder over an already checked catalog: no source, never reloaded (tests).
    pub fn fixed(static_providers: Vec<Arc<Provider>>, initial: Catalog) -> Self {
        Holder {
            current: RwLock::new(Arc::new(initial)),
            status: Mutex::default(),
            static_providers,
            sources: None,
            node: NodeContext::default(),
        }
    }

    /// Whether this holder carries a serving policy (`/health` adds the policy fields).
    pub fn has_policy(&self) -> bool {
        self.sources.as_ref().is_some_and(|s| s.policy.is_some())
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

    /// One reload step over the sources: re-read the files, check them together and swap only
    /// when all are valid. A rejection or a read error on any file keeps the last good catalog
    /// live, sets `catalogError` (and `policyError` when the policy source was rejected), and
    /// logs once per distinct revision (`<catalog revision>+<utility revision, or ->`, plus
    /// `+<codex-models revision>` with a codex file, then `+<policy revision>` with a policy). `Catalog.revision` stays the catalog file's own byte
    /// revision.
    pub fn poll_once(&self) {
        let Some(sources) = &self.sources else { return };
        let Ok(mut st) = self.status.lock() else {
            return;
        };
        let bytes = match sources.read() {
            Ok(b) => b,
            Err(r) => {
                if st.rejected.as_deref() != Some(r.reason.as_str()) {
                    eprintln!(
                        "inference-router: catalog reload rejected, last good pair stays live: {}",
                        r.reason
                    );
                    st.rejected = Some(r.reason.clone());
                }
                st.reject(r);
                return;
            }
        };
        let crev = revision(&bytes.catalog);
        let urev = bytes.utility.as_deref().map(revision);
        let prev = bytes.policy.as_deref().map(revision);
        let xrev = bytes.codex_models.as_deref().map(revision);
        let cur = self.snapshot();
        let cur_prev = cur.policy.as_ref().map(|p| p.revision.clone());
        if cur.revision == crev
            && cur.utility.revision == urev
            && cur_prev == prev
            && cur.codex.revision == xrev
        {
            st.clear();
            return;
        }
        let mut pair = format!("{crev}+{}", urev.as_deref().unwrap_or("-"));
        if let Some(x) = &xrev {
            pair.push('+');
            pair.push_str(x);
        }
        if let Some(p) = &prev {
            pair.push('+');
            pair.push_str(p);
        }
        if st.rejected.as_deref() == Some(pair.as_str()) {
            return;
        }
        match check_sources(&self.static_providers, &self.node, &bytes) {
            Ok(next) => {
                eprintln!("inference-router: catalog pair {pair} live");
                self.swap(next);
                st.clear();
            }
            Err(r) => {
                eprintln!(
                    "inference-router: catalog pair {pair} rejected, last good pair stays live: {}",
                    r.reason
                );
                st.reject(r);
                st.rejected = Some(pair);
            }
        }
    }

    /// Run `poll_once` every `interval` (no-op for a fixed holder); inside a tokio runtime.
    pub fn spawn_reloader(self: &Arc<Self>, interval: Duration) {
        if self.sources.is_none() {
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
