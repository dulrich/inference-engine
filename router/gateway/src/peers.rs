//! Federation peers (plan `inference-federation` WP-2): the `peers` node config, the
//! background discovery poll and its cache, the peer routing order, and the peer concurrency
//! cap. A request never waits on a poll: handlers read the cache (`advertisers`).
//!
//! Wire contract between routers:
//! - discovery is `GET <baseurl>/v1/models` (OpenAI list form) with `x-gateway-key: <outbound
//!   key>`; the serving router answers a peer key with only what its node serves itself;
//! - a relayed request carries [`HOP_HEADER`]; a router never relays a marked request onward;
//! - a cap refusal is HTTP 503 with `error.code == "peer_cap"` ([`CAP_CODE`]), the only
//!   response that sends a request on to the next peer.

use crate::config::{Credential, EffortKwargs, Env, Kind, MaxOutputTokens, NativeEffort, Provider};
use crate::env::trimmed as read_str;
use crate::utility::UtilityKind;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How often each usable peer's discovery view is polled.
pub const POLL_INTERVAL: Duration = Duration::from_secs(15);
/// Deadline on one whole discovery exchange (connect + headers + body).
pub const POLL_DEADLINE: Duration = Duration::from_secs(5);
/// A peer with no successful poll for this long has its ids dropped from routing and the list.
pub const STALE_AFTER: Duration = Duration::from_secs(60);
/// Total budget of the ordered pre-connect peer attempts: a next peer is tried only while the
/// elapsed time plus one connect bound still fits; past it the standard envelope is returned.
pub const PRECONNECT_BUDGET: Duration = Duration::from_secs(9);
/// The hop mark a relaying router adds; its value is not interpreted.
pub const HOP_HEADER: &str = "x-inference-hop";
/// The peer-origin mark this router sets (never forwards from inbound) toward a loopback
/// provider-key Anthropic provider (the co-located codex-sidecar) when the request reached it
/// over a peer link: the sidecar then declares image generation for it only when
/// `SIDECAR_IMAGE_PEER=inline` and the request opts in (`"image_generation": true` in its
/// `metadata.user_id`), returning the image inline rather than as a tower-local path.
pub const PEER_ORIGIN_HEADER: &str = "x-inference-peer-origin";
/// The node-view path a peer poll fetches beside `/v1/models` (`crate::status`).
pub const NODE_VIEW_PATH: &str = "/v1/serving/node";
/// The node view's schema tag.
pub const NODE_VIEW_SCHEMA: &str = "node-status-v1";
/// `error.code` of the retryable over-cap refusal (status 503).
pub const CAP_CODE: &str = "peer_cap";
/// `error.code` of a peer-key request outside the peer scope (status 403). A hop-marked local
/// request is never refused for scope: it is served here or not at all.
pub const SCOPE_CODE: &str = "peer_scope";

/// Poll and failover timing; production uses the constants, tests inject short values.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    pub poll_interval: Duration,
    pub poll_deadline: Duration,
    pub stale_after: Duration,
    pub preconnect_budget: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            poll_interval: POLL_INTERVAL,
            poll_deadline: POLL_DEADLINE,
            stale_after: STALE_AFTER,
            preconnect_budget: PRECONNECT_BUDGET,
        }
    }
}

/// One `peers[]` entry with its key values resolved from the environment.
#[derive(Clone)]
pub struct PeerConfig {
    pub name: String,
    pub baseurl: String,
    /// What this router presents to the peer; `None` = configured but unusable (never polled).
    pub outbound_key: Option<String>,
    /// What the peer presents to this router; `None` = it cannot authenticate.
    pub inbound_key: Option<String>,
    /// Extra providers of this node the peer may use for inference (never listed to it).
    pub allow_providers: Vec<String>,
}

impl std::fmt::Debug for PeerConfig {
    // Key values never reach a debug rendering.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerConfig")
            .field("name", &self.name)
            .field("outbound_key", &self.outbound_key.as_ref().map(|_| "<set>"))
            .field("inbound_key", &self.inbound_key.as_ref().map(|_| "<set>"))
            .field("allow_providers", &self.allow_providers)
            .finish()
    }
}

/// One `peers[]` entry as the config file spells it (`crate::config` deserializes it).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FilePeer {
    name: String,
    baseurl: String,
    #[serde(rename = "outboundKeyEnv")]
    outbound_key_env: String,
    #[serde(rename = "inboundKeyEnv")]
    inbound_key_env: String,
    #[serde(default, rename = "allowProviders")]
    allow_providers: Vec<String>,
}

impl FilePeer {
    /// The two key variable names (a client `keyEnv` may reuse neither).
    pub(crate) fn key_envs(&self) -> [String; 2] {
        [
            self.outbound_key_env.trim().to_string(),
            self.inbound_key_env.trim().to_string(),
        ]
    }
}

/// `peers[]`: unique names, key values read from the env by name (never literals), allowed
/// providers that exist and are not themselves chains. No key value reaches an error.
pub(crate) fn parse_peers(
    peers: &[FilePeer],
    providers: &[Arc<Provider>],
    gateway_keys: &[String],
    env: Env,
) -> Result<Vec<PeerConfig>, String> {
    let mut out: Vec<PeerConfig> = Vec::new();
    for (i, p) in peers.iter().enumerate() {
        let name = p.name.trim().to_string();
        let err = |m: &str| format!("gateway config peers[{i}] ({name}): {m}");
        if name.is_empty() {
            return Err(err("name is empty"));
        }
        if out.iter().any(|o| o.name.eq_ignore_ascii_case(&name)) {
            return Err(err("duplicate peer name"));
        }
        let baseurl = p.baseurl.trim().trim_end_matches('/').to_string();
        if !(baseurl.starts_with("http://") || baseurl.starts_with("https://")) {
            return Err(err("baseurl must be an http(s) URL"));
        }
        let (out_env, in_env) = (p.outbound_key_env.trim(), p.inbound_key_env.trim());
        if out_env.is_empty() || in_env.is_empty() {
            return Err(err(
                "outboundKeyEnv and inboundKeyEnv name environment variables",
            ));
        }
        let inbound_key = read_str(env(in_env));
        if let Some(k) = &inbound_key {
            if gateway_keys.contains(k) {
                return Err(err("the inbound key equals a local-client key"));
            }
            if out.iter().any(|o| o.inbound_key.as_ref() == Some(k)) {
                return Err(err("the inbound key equals another peer's"));
            }
        }
        for a in &p.allow_providers {
            match providers
                .iter()
                .find(|q| q.name.eq_ignore_ascii_case(a.trim()))
            {
                None => return Err(err(&format!("allowProviders names no provider {a:?}"))),
                Some(q) if q.credential == Credential::UpstreamGateway => {
                    return Err(err(&format!(
                        "allowProviders {a:?} is an upstream-gateway chain"
                    )))
                }
                Some(_) => {}
            }
        }
        out.push(PeerConfig {
            name,
            baseurl,
            outbound_key: read_str(env(out_env)),
            inbound_key,
            allow_providers: p
                .allow_providers
                .iter()
                .map(|a| a.trim().to_string())
                .collect(),
        });
    }
    Ok(out)
}

/// One id a peer advertises, as its own list names it.
#[derive(Clone, Debug, PartialEq)]
pub struct PeerModel {
    pub id: String,
    /// The entry's `kind`: `None` = chat.
    pub kind: Option<UtilityKind>,
    pub max_input_tokens: Option<u64>,
}

impl PeerModel {
    /// `requested` names this id (`advertised_names`).
    fn matches(&self, requested: &str) -> bool {
        advertised_names(&self.id, requested)
    }
}

/// `requested` names the peer-advertised id `advertised`: the whole id, its bare part, or the
/// prefixed form with a case-folded provider prefix (the classifier's comparison,
/// `catalog::names`). The one peer-id matcher: advertisements and node-view targets.
fn advertised_names(advertised: &str, requested: &str) -> bool {
    advertised == requested.trim()
        || advertised
            .split_once('/')
            .is_some_and(|(p, bare)| crate::catalog::names(p, bare, requested))
}

#[derive(Clone, Debug, Default)]
struct PeerState {
    last_ok: Option<Instant>,
    last_poll_failed: bool,
    polled: bool,
    models: Vec<PeerModel>,
    /// The peer's last `node-status-v1` view and when it arrived (beside, never instead of,
    /// `models`; WP-2 of `inference-console-serving-views`).
    view: Option<(Instant, Value)>,
    /// The last node-view fetch answered 404: a pre-status build (`status-unsupported`).
    view_unsupported: bool,
    view_polled: bool,
}

/// The outcome of one node-view fetch (`GET /v1/serving/node`).
#[derive(Clone, Debug)]
pub enum ViewResult {
    View(Value),
    /// HTTP 404: the peer predates the status API.
    Unsupported,
    Failed,
}

/// One peer's node view as the fleet status reports it.
#[derive(Clone, Debug)]
pub struct PeerView {
    pub name: String,
    /// `ok`, `stale`, `status-unsupported`, `pending`, `failed` or `unusable`.
    pub state: &'static str,
    pub age: Option<Duration>,
    pub view: Option<Value>,
}

/// The configured peers, their poll cache and the peer inference cap.
pub struct Peers {
    pub configs: Vec<PeerConfig>,
    /// One synthetic `upstream-gateway` provider per peer (the relay leg's header rules).
    providers: Vec<Arc<Provider>>,
    pub timing: Timing,
    cap: Option<usize>,
    in_flight: Arc<AtomicUsize>,
    state: Mutex<Vec<PeerState>>,
}

/// One admitted peer inference request; dropping it releases the slot.
pub struct Permit(Option<Arc<AtomicUsize>>);

impl Drop for Permit {
    fn drop(&mut self) {
        if let Some(c) = self.0.take() {
            c.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

impl Peers {
    pub fn new(configs: Vec<PeerConfig>, timing: Timing, cap: Option<usize>) -> Peers {
        let providers = configs
            .iter()
            .map(|c| {
                Arc::new(Provider {
                    name: c.name.clone(),
                    kind: Kind::Anthropic,
                    credential: Credential::UpstreamGateway,
                    apikey: c.outbound_key.clone(),
                    baseurl: Some(c.baseurl.clone()),
                    models: Vec::new(),
                    native_messages: false,
                    credentialed: true,
                    effort_kwargs: EffortKwargs::new(),
                    native_effort: NativeEffort::new(),
                    max_output_tokens: MaxOutputTokens::new(),
                    sidecar: false,
                })
            })
            .collect();
        let state = Mutex::new(vec![PeerState::default(); configs.len()]);
        Peers {
            configs,
            providers,
            timing,
            cap,
            in_flight: Arc::default(),
            state,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.configs.is_empty()
    }

    pub fn provider(&self, i: usize) -> &Arc<Provider> {
        &self.providers[i]
    }

    /// Which peer an inbound key belongs to (an unset inbound key matches nothing).
    pub fn by_inbound_key(&self, key: &str) -> Option<usize> {
        self.configs
            .iter()
            .position(|c| c.inbound_key.as_deref() == Some(key))
    }

    /// Admit one peer inference request, or `None` when the cap is reached. No cap = always.
    pub fn try_acquire(&self) -> Option<Permit> {
        let Some(cap) = self.cap else {
            return Some(Permit(None));
        };
        let c = &self.in_flight;
        let mut n = c.load(Ordering::SeqCst);
        while n < cap {
            match c.compare_exchange(n, n + 1, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => return Some(Permit(Some(c.clone()))),
                Err(now) => n = now,
            }
        }
        None
    }

    pub fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::SeqCst)
    }

    /// Store one poll result (the poller's only write; tests seed the cache through it). An
    /// unusable peer (no outbound key) is never polled and never stores a result, so nothing
    /// downstream re-checks the key.
    pub fn record(&self, i: usize, result: Option<Vec<PeerModel>>) {
        if self.configs[i].outbound_key.is_none() {
            return;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let s = &mut st[i];
        s.polled = true;
        match result {
            Some(models) => {
                s.last_ok = Some(Instant::now());
                s.last_poll_failed = false;
                s.models = models;
            }
            None => s.last_poll_failed = true,
        }
    }

    /// Store one node-view fetch result (the poller's other write; tests seed through it).
    pub fn record_view(&self, i: usize, result: ViewResult) {
        if self.configs[i].outbound_key.is_none() {
            return;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let s = &mut st[i];
        s.view_polled = true;
        match result {
            ViewResult::View(v) => {
                s.view = Some((Instant::now(), v));
                s.view_unsupported = false;
            }
            ViewResult::Unsupported => s.view_unsupported = true,
            ViewResult::Failed => s.view_unsupported = false,
        }
    }

    /// Every configured peer's last node view, config order. A view older than `stale_after`
    /// is `stale` (its targets Unknown, `crate::status`); a 404 is `status-unsupported`.
    pub fn views(&self) -> Vec<PeerView> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.configs
            .iter()
            .zip(st.iter())
            .map(|(c, s)| {
                let age = s.view.as_ref().map(|(t, _)| t.elapsed());
                let state = if c.outbound_key.is_none() {
                    "unusable"
                } else if s.view_unsupported {
                    "status-unsupported"
                } else if !s.view_polled {
                    "pending"
                } else if age.is_some_and(|a| a <= self.timing.stale_after) {
                    "ok"
                } else if age.is_some() {
                    "stale"
                } else {
                    "failed"
                };
                PeerView {
                    name: c.name.clone(),
                    state,
                    age,
                    view: s.view.as_ref().map(|(_, v)| v.clone()),
                }
            })
            .collect()
    }

    fn fresh(&self, s: &PeerState) -> bool {
        s.last_ok
            .is_some_and(|t| t.elapsed() <= self.timing.stale_after)
    }

    /// Every peer's currently advertised ids, config order; a stale peer advertises nothing.
    pub fn advertised(&self) -> Vec<(usize, Vec<PeerModel>)> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.iter()
            .enumerate()
            .filter(|(_, s)| self.fresh(s))
            .map(|(i, s)| (i, s.models.clone()))
            .collect()
    }

    /// The peers that advertise `requested` with `kind`, config order, each with the id as
    /// that peer lists it (the body's `model` on the relay).
    pub fn advertisers(&self, requested: &str, kind: Option<UtilityKind>) -> Vec<(usize, String)> {
        if requested.trim().is_empty() {
            return Vec::new();
        }
        self.advertised()
            .into_iter()
            .filter_map(|(i, models)| {
                models
                    .iter()
                    .find(|m| m.kind == kind && m.matches(requested))
                    .map(|m| (i, m.id.clone()))
            })
            .collect()
    }

    /// The last-known declaration index (plan `inference-console-serving-views` WP-3, audit B2):
    /// some peer's last successful listing named `requested` with `kind`, fresh or not. Kept
    /// apart from `advertised` (which drops a stale peer's ids) so an id whose peer stopped
    /// answering is a 503 `host-unreachable`, never an unknown id. In memory only: a restart
    /// forgets it until the next successful poll.
    pub fn known(&self, requested: &str, kind: Option<UtilityKind>) -> bool {
        if requested.trim().is_empty() {
            return false;
        }
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.iter().any(|s| {
            s.models
                .iter()
                .any(|m| m.kind == kind && m.matches(requested))
        })
    }

    /// The advisory verdict of peer `i`'s node view on `id`: `Some(reason)` only when the view is
    /// fresh and says the target is ineligible (`eligible: false`); a stale, Unknown, pending or
    /// `status-unsupported` view, or no matching target, is `None` (the peer is tried).
    pub fn ineligible(&self, i: usize, id: &str) -> Option<String> {
        let views = self.views();
        let v = views.get(i).filter(|v| v.state == "ok")?.view.as_ref()?;
        let t = v["targets"]
            .as_array()?
            .iter()
            .find(|t| advertised_names(t["id"].as_str().unwrap_or_default(), id))?;
        (t["eligible"] == Value::Bool(false))
            .then(|| t["reason"].as_str().unwrap_or("disabled").to_string())
    }

    /// `/health` `peers`: name, state, age of the last success, advertised id count. No key
    /// or address values.
    pub fn health(&self) -> Value {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let rows: Vec<Value> = self
            .configs
            .iter()
            .zip(st.iter())
            .map(|(c, s)| {
                let state = if c.outbound_key.is_none() {
                    "unusable"
                } else if !s.polled {
                    "pending"
                } else if s.last_poll_failed {
                    "failed"
                } else {
                    "ok"
                };
                let fresh = self.fresh(s);
                json!({
                    "name": c.name,
                    "state": state,
                    "lastSuccessAgeMs": s.last_ok.map(|t| t.elapsed().as_millis() as u64),
                    "advertised": if fresh { s.models.len() } else { 0 },
                })
            })
            .collect();
        Value::Array(rows)
    }

    /// One poll of peer `i`: discovery and the node view concurrently, each whole exchange
    /// under `poll_deadline`, under the same key. A node-view failure never touches discovery.
    pub async fn poll_peer(&self, client: &reqwest::Client, i: usize) {
        tokio::join!(self.poll_models(client, i), self.poll_view(client, i));
    }

    async fn poll_view(&self, client: &reqwest::Client, i: usize) {
        let c = &self.configs[i];
        let Some(key) = c.outbound_key.as_deref() else {
            return;
        };
        let url = format!("{}{}", c.baseurl.trim_end_matches('/'), NODE_VIEW_PATH);
        let exchange = async {
            let Ok(r) = client
                .get(&url)
                .header(crate::auth::HEADER, key)
                .send()
                .await
            else {
                return ViewResult::Failed;
            };
            if r.status().as_u16() == 404 {
                return ViewResult::Unsupported;
            }
            if !r.status().is_success() {
                return ViewResult::Failed;
            }
            match r
                .bytes()
                .await
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            {
                Some(v) if v.get("schema").and_then(Value::as_str) == Some(NODE_VIEW_SCHEMA) => {
                    ViewResult::View(v)
                }
                _ => ViewResult::Failed,
            }
        };
        let result = tokio::time::timeout(self.timing.poll_deadline, exchange)
            .await
            .unwrap_or(ViewResult::Failed);
        self.record_view(i, result);
    }

    async fn poll_models(&self, client: &reqwest::Client, i: usize) {
        let c = &self.configs[i];
        let Some(key) = c.outbound_key.as_deref() else {
            return;
        };
        let url = format!("{}/v1/models", c.baseurl.trim_end_matches('/'));
        let exchange = async {
            let r = client
                .get(&url)
                .header(crate::auth::HEADER, key)
                .send()
                .await
                .ok()?;
            if !r.status().is_success() {
                return None;
            }
            let bytes = r.bytes().await.ok()?;
            parse_list(&bytes)
        };
        let result = tokio::time::timeout(self.timing.poll_deadline, exchange)
            .await
            .ok()
            .flatten();
        self.record(i, result);
    }

    /// One poll round over every usable peer, concurrently.
    pub async fn poll_all(&self, client: &reqwest::Client) {
        let usable: Vec<usize> = (0..self.configs.len())
            .filter(|i| self.configs[*i].outbound_key.is_some())
            .collect();
        futures_util::future::join_all(usable.into_iter().map(|i| self.poll_peer(client, i))).await;
    }

    /// The background poller; a no-op without usable peers.
    pub fn spawn_poller(self: &Arc<Self>, client: reqwest::Client) {
        if !self.configs.iter().any(|c| c.outbound_key.is_some()) {
            return;
        }
        let me = self.clone();
        tokio::spawn(async move {
            loop {
                me.poll_all(&client).await;
                tokio::time::sleep(me.timing.poll_interval).await;
            }
        });
    }
}

/// The chained `upstream-gateway` providers and the node each one reaches, learned at runtime
/// from the destination router's `GET /v1/serving/node` top-level `node` (fetched with that
/// provider's own key, periodically, never per request). The static config carries no `node`
/// field (`FileProvider` is `deny_unknown_fields`; a field would break rollback). Fail-open: an
/// unknown destination makes a label ref through that chain unresolvable (skipped), never fatal.
pub struct Chains {
    pub providers: Vec<Arc<Provider>>,
    nodes: Mutex<Vec<Option<String>>>,
}

/// The destination-identity path a chain fetch reads (router→router, not an observation path).
pub const CHAIN_NODE_PATH: &str = NODE_VIEW_PATH;

impl Chains {
    pub fn new(providers: &[Arc<Provider>]) -> Chains {
        let providers: Vec<Arc<Provider>> = providers
            .iter()
            .filter(|p| p.credential == Credential::UpstreamGateway)
            .cloned()
            .collect();
        let nodes = Mutex::new(vec![None; providers.len()]);
        Chains { providers, nodes }
    }

    /// Store one fetch result (`None` keeps the last known destination; tests seed through it).
    pub fn record(&self, i: usize, node: Option<String>) {
        if let Some(n) = node {
            let mut st = self.nodes.lock().unwrap_or_else(|e| e.into_inner());
            st[i] = Some(n);
        }
    }

    /// The node chained provider `i` reaches, if learned.
    pub fn destination(&self, i: usize) -> Option<String> {
        self.nodes.lock().unwrap_or_else(|e| e.into_inner())[i].clone()
    }

    /// The chained providers whose destination is `node`, config order.
    pub fn to_node(&self, node: &str) -> Vec<Arc<Provider>> {
        let st = self.nodes.lock().unwrap_or_else(|e| e.into_inner());
        self.providers
            .iter()
            .zip(st.iter())
            .filter(|(_, n)| n.as_deref() == Some(node))
            .map(|(p, _)| p.clone())
            .collect()
    }

    async fn fetch(client: &reqwest::Client, p: &Provider, deadline: Duration) -> Option<String> {
        let (base, key) = (p.baseurl.as_deref()?, p.apikey.as_deref()?);
        let base = base.trim_end_matches('/');
        let base = base.strip_suffix("/v1").unwrap_or(base);
        let url = format!("{base}{CHAIN_NODE_PATH}");
        let exchange = async {
            let r = client
                .get(&url)
                .header(crate::auth::HEADER, key)
                .send()
                .await
                .ok()?;
            if !r.status().is_success() {
                return None;
            }
            let v: Value = serde_json::from_slice(&r.bytes().await.ok()?).ok()?;
            v.get("node")?.as_str().map(str::to_string)
        };
        tokio::time::timeout(deadline, exchange)
            .await
            .ok()
            .flatten()
    }

    /// One fetch round over every chained provider; an unresolved one is one stderr line.
    pub async fn poll_all(&self, client: &reqwest::Client, deadline: Duration) {
        for (i, p) in self.providers.iter().enumerate() {
            let got = Self::fetch(client, p, deadline).await;
            if got.is_none() && self.destination(i).is_none() {
                eprintln!(
                    "inference-router: chained provider {}: destination node unknown ({CHAIN_NODE_PATH} unanswered); label refs through it are skipped",
                    p.name
                );
            }
            self.record(i, got);
        }
    }

    /// The background fetcher (the peer poll cadence); a no-op without chained providers.
    pub fn spawn_poller(self: &Arc<Self>, client: reqwest::Client, timing: Timing) {
        if self.providers.is_empty() {
            return;
        }
        let me = self.clone();
        tokio::spawn(async move {
            loop {
                me.poll_all(&client, timing.poll_deadline).await;
                tokio::time::sleep(timing.poll_interval).await;
            }
        });
    }
}

/// A discovery body: `data[]` of `{id, kind?, max_input_tokens?}`. An unknown kind is skipped.
fn parse_list(bytes: &[u8]) -> Option<Vec<PeerModel>> {
    let v: Value = serde_json::from_slice(bytes).ok()?;
    let data = v.get("data")?.as_array()?;
    Some(
        data.iter()
            .filter_map(|e| {
                let id = e.get("id")?.as_str()?.trim();
                let kind = match e.get("kind").and_then(Value::as_str) {
                    None => None,
                    Some(k) => Some(UtilityKind::parse(k)?),
                };
                (!id.is_empty()).then(|| PeerModel {
                    id: id.to_string(),
                    kind,
                    max_input_tokens: e.get("max_input_tokens").and_then(Value::as_u64),
                })
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(name: &str, out: Option<&str>) -> PeerConfig {
        PeerConfig {
            name: name.into(),
            baseurl: "http://peer.invalid".into(),
            outbound_key: out.map(Into::into),
            inbound_key: Some(format!("{name}-in")),
            allow_providers: vec![],
        }
    }

    #[test]
    fn parse_matching_cap_and_staleness() {
        let list = parse_list(
            br#"{"data":[{"id":"p/chat"},{"id":"p/emb","kind":"embedding","max_input_tokens":512},{"id":"p/x","kind":"vision"}]}"#,
        )
        .unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[1].kind, Some(UtilityKind::Embedding));
        assert_eq!(list[1].max_input_tokens, Some(512));
        let timing = Timing {
            stale_after: Duration::from_millis(30),
            ..Timing::default()
        };
        let p = Peers::new(vec![peer("a", Some("k")), peer("b", None)], timing, Some(1));
        p.record(0, Some(list.clone()));
        p.record(1, Some(list));
        assert_eq!(
            p.advertisers("emb", Some(UtilityKind::Embedding)),
            vec![(0, "p/emb".to_string())]
        );
        // The provider prefix is case-folded, as the classifier compares it.
        assert_eq!(
            p.advertisers("P/emb", Some(UtilityKind::Embedding)),
            vec![(0, "p/emb".to_string())]
        );
        assert!(p.advertisers("emb", None).is_empty());
        assert_eq!(p.by_inbound_key("b-in"), Some(1));
        assert_eq!(p.by_inbound_key("k"), None);
        let first = p.try_acquire().unwrap();
        assert!(p.try_acquire().is_none());
        drop(first);
        assert!(p.try_acquire().is_some());
        assert_eq!(p.in_flight(), 0);
        std::thread::sleep(Duration::from_millis(40));
        assert!(p
            .advertisers("emb", Some(UtilityKind::Embedding))
            .is_empty());
        let h = p.health();
        assert_eq!(h[0]["state"], "ok");
        assert_eq!(h[0]["advertised"], 0);
        assert_eq!(h[1]["state"], "unusable");
        assert!(!h.to_string().contains("peer.invalid"));
    }
}
