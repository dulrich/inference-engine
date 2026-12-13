//! Node observation (plan `inference-console-serving-views` WP-2): what this router's own node
//! runs right now, sampled every `INTERVAL` by one background task, never per request.
//!
//! Residency-neutral by construction: the only paths ever fetched are [`ALLOWED_PATHS`]
//! (llama-swap `GET /running` and passive `GET /v1/models`, ONNX `GET /health`, the sidecar's
//! authenticated `GET /healthz`); [`passive_get`] refuses any other path, so nothing here can
//! spawn, load or unload a model. The exclusive-inference lock is read by `/proc/locks`
//! (`dev:inode`), else by a `LOCK_SH|LOCK_NB` try on a read-only fd released at once.
//!
//! A tier is observed only where this node's config routes to it: the llama tier when a
//! self-served provider shares the llama URL's origin, the sidecar when a provider shares the
//! sidecar URL's origin (`healthcheck::same_origin`), ONNX when the llama tier is observed on
//! the fleet port pair (or its URL is set explicitly). A node without a tier never observes it.

use crate::config::{Env, Provider};
use crate::healthcheck::same_origin;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};

/// Observation cadence (the plan's bound is 15 s).
pub const INTERVAL: Duration = Duration::from_secs(10);
/// Deadline on one fetch (connect + headers + body).
pub const FETCH_DEADLINE: Duration = Duration::from_secs(3);
/// An observation older than this is Unknown (`stale`); the peer threshold (`peers::STALE_AFTER`).
pub const STALE_AFTER: Duration = crate::peers::STALE_AFTER;
/// Largest body read from any observed endpoint.
const MAX_BODY: usize = 4 * 1024 * 1024;

/// Every path the observer may fetch. Test-pinned (`tests/status.rs`).
pub const ALLOWED_PATHS: [&str; 4] = ["/running", "/v1/models", "/health", "/healthz"];

pub const LLAMA_URL_ENV: &str = "INFERENCE_ROUTER_OBSERVE_LLAMA_URL";
pub const ONNX_URL_ENV: &str = "INFERENCE_ROUTER_OBSERVE_ONNX_URL";
pub const LOCK_PATH_ENV: &str = "INFERENCE_ROUTER_EXCLUSIVE_LOCK";
pub const CURRENT_FILE_ENV: &str = "INFERENCE_ROUTER_CURRENT_FILE";
pub const INTERVAL_ENV: &str = "INFERENCE_ROUTER_OBSERVE_INTERVAL_MS";
pub const DEFAULT_LLAMA_URL: &str = "http://127.0.0.1:4811";
pub const DEFAULT_ONNX_URL: &str = "http://127.0.0.1:4812";
/// Under `$HOME`.
pub const DEFAULT_LOCK_PATH: &str = ".local/state/inference-bakeoff/cron.lock";
/// Under `$HOME`: the installer's generation pointer (`router/install.sh`).
pub const DEFAULT_CURRENT_FILE: &str = ".local/lib/inference-router/current";
/// The file this router publishes in its telemetry dir (never matched by retention).
pub const FLEET_STATUS_FILE: &str = "fleet-status.json";

/// The observation environment, read once at config load. `None` = off (set to empty).
#[derive(Clone, Debug, Default)]
pub struct ObserveEnv {
    pub llama_url: Option<String>,
    /// `Some` only when set explicitly; else the fleet-pair default rule applies.
    pub onnx_url: Option<String>,
    pub onnx_explicit_off: bool,
    pub sidecar_url: String,
    pub lock_path: Option<PathBuf>,
    pub current_file: Option<PathBuf>,
    /// `ROUTER_TELEMETRY_DIR` when set explicitly and telemetry is enabled: where
    /// `fleet-status.json` goes (`None` = never written).
    pub status_dir: Option<PathBuf>,
    pub interval: Duration,
}

/// unset → `Some(default)`, set-but-empty → `None`, else the value.
fn url_env(env: Env, name: &str, default: Option<&str>) -> Option<String> {
    match env(name) {
        None => default.map(str::to_string),
        Some(v) if v.trim().is_empty() => None,
        Some(v) => Some(v.trim().trim_end_matches('/').to_string()),
    }
}

fn home_path(env: Env, name: &str, rel: &str) -> Option<PathBuf> {
    match env(name) {
        Some(v) if v.trim().is_empty() => None,
        Some(v) => Some(PathBuf::from(v.trim())),
        None => crate::env::string(env, "HOME").map(|h| Path::new(&h).join(rel)),
    }
}

impl ObserveEnv {
    pub fn from_env(env: Env) -> Result<ObserveEnv, String> {
        let interval = crate::env::integer::<u64>(env, INTERVAL_ENV)?
            .map(Duration::from_millis)
            .unwrap_or(INTERVAL);
        if interval.is_zero() || interval > Duration::from_secs(15) {
            return Err(format!("{INTERVAL_ENV} must be 1..=15000"));
        }
        let telemetry = crate::env::flag_or_warn(env, "ROUTER_TELEMETRY_ENABLED", true);
        Ok(ObserveEnv {
            llama_url: url_env(env, LLAMA_URL_ENV, Some(DEFAULT_LLAMA_URL)),
            onnx_url: url_env(env, ONNX_URL_ENV, None),
            onnx_explicit_off: env(ONNX_URL_ENV).is_some_and(|v| v.trim().is_empty()),
            sidecar_url: crate::healthcheck::sidecar_url(env),
            lock_path: home_path(env, LOCK_PATH_ENV, DEFAULT_LOCK_PATH),
            current_file: home_path(env, CURRENT_FILE_ENV, DEFAULT_CURRENT_FILE),
            status_dir: crate::env::string(env, "ROUTER_TELEMETRY_DIR")
                .filter(|_| telemetry)
                .map(PathBuf::from),
            interval,
        })
    }
}

/// One codex persona the sidecar serves for a provider of this node.
#[derive(Clone, Debug, PartialEq)]
pub struct Persona {
    pub provider: String,
    pub persona: String,
}

/// What this node observes, derived from its static providers and `ObserveEnv`.
#[derive(Clone, Debug, Default)]
pub struct Plan {
    pub llama: Option<String>,
    pub onnx: Option<String>,
    pub lock: Option<PathBuf>,
    /// The sidecar `/healthz` URL, its bearer (the providers' own resolved key) and personas.
    pub sidecar: Option<(String, Option<String>, Vec<Persona>)>,
}

impl Plan {
    pub fn new(providers: &[Arc<Provider>], env: &ObserveEnv) -> Plan {
        let llama = env.llama_url.clone().filter(|u| {
            providers
                .iter()
                .any(|p| p.self_served() && p.baseurl.as_deref().is_some_and(|b| same_origin(b, u)))
        });
        let onnx = match (&env.onnx_url, env.onnx_explicit_off) {
            (Some(u), _) => Some(u.clone()),
            (None, true) => None,
            (None, false) => llama
                .as_deref()
                .filter(|u| *u == DEFAULT_LLAMA_URL)
                .map(|_| DEFAULT_ONNX_URL.to_string()),
        };
        let mut personas = Vec::new();
        let mut key = None;
        for p in providers {
            let Some(b) = p.baseurl.as_deref() else {
                continue;
            };
            if p.self_served() || !same_origin(b, &env.sidecar_url) {
                continue;
            }
            let persona = reqwest::Url::parse(b)
                .ok()
                .and_then(|u| u.path_segments()?.find(|s| !s.is_empty()).map(String::from));
            if let Some(persona) = persona {
                key = key.or_else(|| p.apikey.clone());
                personas.push(Persona {
                    provider: p.name.clone(),
                    persona,
                });
            }
        }
        Plan {
            lock: llama.as_ref().and(env.lock_path.clone()),
            llama,
            onnx,
            sidecar: (!personas.is_empty()).then(|| (env.sidecar_url.clone(), key, personas)),
        }
    }

    /// The persona serving `provider` through the sidecar, if any.
    pub fn persona_of(&self, provider: &str) -> Option<&str> {
        self.sidecar.as_ref().and_then(|(_, _, ps)| {
            ps.iter()
                .find(|p| p.provider == provider)
                .map(|p| p.persona.as_str())
        })
    }
}

/// One resident llama-swap model: its key, state and the served aliases the join found.
#[derive(Clone, Debug, PartialEq)]
pub struct Resident {
    pub key: String,
    pub state: String,
    pub aliases: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LlamaObs {
    pub reachable: bool,
    pub resident: Vec<Resident>,
    /// Resident keys `/v1/models` does not list (reported, never dropped).
    pub unmatched: Vec<String>,
    pub error: Option<String>,
}

impl LlamaObs {
    /// Whether `id` (a served alias or a model key) is resident.
    pub fn is_resident(&self, id: &str) -> bool {
        self.resident
            .iter()
            .any(|r| r.key == id || r.aliases.iter().any(|a| a == id))
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct OnnxObs {
    pub reachable: bool,
    pub loaded: Vec<String>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SidecarObs {
    pub reachable: bool,
    /// persona → up (`alive` and not `degraded`).
    pub personas: BTreeMap<String, bool>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LockObs {
    /// `Some(true)` held, `Some(false)` free or absent, `None` unreadable.
    pub held: Option<bool>,
    /// `absent`, `proc-locks`, `flock`, or `error`.
    pub method: &'static str,
}

/// One observation of this node; tiers it does not observe are `None`.
#[derive(Clone, Debug, PartialEq)]
pub struct Observation {
    pub at: SystemTime,
    pub lock: Option<LockObs>,
    pub llama: Option<LlamaObs>,
    pub onnx: Option<OnnxObs>,
    pub sidecar: Option<SidecarObs>,
}

/// GET `base` + `path` (only an [`ALLOWED_PATHS`] path) under `FETCH_DEADLINE`: status and
/// the JSON body (`Value::Null` when the body is not JSON).
pub async fn passive_get(
    client: &reqwest::Client,
    base: &str,
    path: &str,
    bearer: Option<&str>,
) -> Result<(u16, Value), String> {
    if !ALLOWED_PATHS.contains(&path) {
        return Err(format!("refusing non-passive path {path:?}"));
    }
    let url = format!("{}{path}", base.trim_end_matches('/'));
    let exchange = async {
        let mut req = client.get(&url).header("accept", "application/json");
        if let Some(k) = bearer {
            req = req.header("authorization", format!("Bearer {k}"));
        }
        let r = req.send().await.map_err(|e| format!("GET {path}: {e}"))?;
        let status = r.status().as_u16();
        let bytes = r.bytes().await.map_err(|e| format!("GET {path}: {e}"))?;
        if bytes.len() > MAX_BODY {
            return Err(format!("GET {path}: body too large"));
        }
        Ok((
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        ))
    };
    tokio::time::timeout(FETCH_DEADLINE, exchange)
        .await
        .map_err(|_| format!("GET {path}: deadline"))?
}

/// The key → alias join (WP-0 (c)): `/running` names llama-swap model keys; passive
/// `/v1/models` maps each key (`id`) to `meta.llamaswap.aliases`. A valid empty `running[]`
/// is "nothing resident"; a body without a `running` array is an error (runtime unusable).
pub fn join_residency(running: &Value, models: Option<&Value>) -> Result<LlamaObs, String> {
    let rows = running
        .get("running")
        .and_then(Value::as_array)
        .ok_or("/running: no running[] array")?;
    let listed: BTreeMap<&str, Vec<String>> = models
        .and_then(|m| m.get("data"))
        .and_then(Value::as_array)
        .map(|d| {
            d.iter()
                .filter_map(|e| {
                    let id = e.get("id")?.as_str()?;
                    let aliases = e
                        .pointer("/meta/llamaswap/aliases")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(|x| x.as_str().map(String::from))
                                .collect()
                        })
                        .unwrap_or_default();
                    Some((id, aliases))
                })
                .collect()
        })
        .unwrap_or_default();
    let mut obs = LlamaObs {
        reachable: true,
        ..LlamaObs::default()
    };
    for r in rows {
        let Some(key) = r.get("model").and_then(Value::as_str) else {
            continue;
        };
        let aliases = match listed.get(key) {
            Some(a) => a.clone(),
            None => {
                obs.unmatched.push(key.to_string());
                Vec::new()
            }
        };
        obs.resident.push(Resident {
            key: key.to_string(),
            state: r
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string(),
            aliases,
        });
    }
    Ok(obs)
}

/// ONNX `/health`: `models.<name>.loaded`.
pub fn onnx_loaded(health: &Value) -> Result<Vec<String>, String> {
    let models = health
        .get("models")
        .and_then(Value::as_object)
        .ok_or("/health: no models object")?;
    Ok(models
        .iter()
        .filter(|(_, m)| m.get("loaded").and_then(Value::as_bool) == Some(true))
        .map(|(k, _)| k.clone())
        .collect())
}

/// Sidecar `/healthz` (200 or the degraded 503, both JSON): each planned persona is up when
/// the sidecar lists it and its `degraded` is not true. `alive` is NOT consulted: the sidecar
/// boots a persona's `codex app-server` child lazily on its first request (`persona::ensure`),
/// so `alive: false` is the normal cold state, and gating on it would 503 the very request
/// that boots the child (measured on host-b at the inference-console-serving-views WP-7 deploy).
pub fn sidecar_personas(
    body: &Value,
    personas: &[Persona],
) -> Result<BTreeMap<String, bool>, String> {
    let map = body
        .get("personas")
        .and_then(Value::as_object)
        .ok_or("/healthz: no personas object")?;
    Ok(personas
        .iter()
        .map(|p| {
            let e = map.get(&p.persona);
            let up = e.is_some_and(|e| e.get("degraded").and_then(Value::as_bool) != Some(true));
            (p.persona.clone(), up)
        })
        .collect())
}

/// Linux `dev_t` → (major, minor), the glibc encoding `/proc/locks` prints.
fn dev_parts(dev: u64) -> (u64, u64) {
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
    let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
    (major, minor)
}

/// A non-empty digit string in `radix` (16 or 10), overflow-checked; anything else is `None`.
fn digits(s: &str, radix: u32) -> Option<u64> {
    if s.is_empty() {
        return None;
    }
    s.chars().try_fold(0u64, |n, c| {
        n.checked_mul(u64::from(radix))?
            .checked_add(u64::from(c.to_digit(radix)?))
    })
}

/// Whether `/proc/locks` text holds a lock on `major:minor:inode` (fields `MAJ:MIN:INODE`,
/// hex device numbers, decimal inode; `->` blocked-waiter lines are skipped).
pub fn proc_locks_hold(text: &str, major: u64, minor: u64, ino: u64) -> bool {
    text.lines().filter(|l| !l.contains("->")).any(|l| {
        l.split_whitespace().any(|f| {
            let mut it = f.split(':');
            match (it.next(), it.next(), it.next(), it.next()) {
                (Some(a), Some(b), Some(c), None) => {
                    digits(a, 16) == Some(major)
                        && digits(b, 16) == Some(minor)
                        && digits(c, 10) == Some(ino)
                }
                _ => false,
            }
        })
    })
}

/// The lock by the measured method (WP-0 (b)). An absent file is not held.
pub fn lock_state(path: &Path) -> LockObs {
    use std::os::unix::fs::MetadataExt;
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return LockObs {
                held: Some(false),
                method: "absent",
            }
        }
        Err(_) => {
            return LockObs {
                held: None,
                method: "error",
            }
        }
    };
    if let Ok(text) = std::fs::read_to_string("/proc/locks") {
        let (major, minor) = dev_parts(meta.dev());
        return LockObs {
            held: Some(proc_locks_hold(&text, major, minor, meta.ino())),
            method: "proc-locks",
        };
    }
    LockObs {
        held: flock_probe(path),
        method: "flock",
    }
}

/// `LOCK_SH|LOCK_NB` on a read-only fd, released at once: `Some(true)` = an exclusive holder.
pub fn flock_probe(path: &Path) -> Option<bool> {
    use std::os::fd::AsRawFd;
    let f = std::fs::File::open(path).ok()?;
    // SAFETY: flock on a valid fd owned by `f`; the lock (if taken) is released before drop.
    let r = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) };
    if r == 0 {
        // SAFETY: as above.
        unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_UN) };
        return Some(false);
    }
    let err = std::io::Error::last_os_error();
    (err.raw_os_error() == Some(libc::EWOULDBLOCK)).then_some(true)
}

/// One full observation of `plan` (tiers concurrently).
pub async fn observe(client: &reqwest::Client, plan: &Plan) -> Observation {
    let llama = async {
        let base = plan.llama.as_deref()?;
        let (running, models) = tokio::join!(
            passive_get(client, base, "/running", None),
            passive_get(client, base, "/v1/models", None)
        );
        Some(match running {
            Ok((200, body)) => {
                let models = models.ok().filter(|(s, _)| *s == 200).map(|(_, v)| v);
                join_residency(&body, models.as_ref()).unwrap_or_else(|e| LlamaObs {
                    error: Some(e),
                    ..LlamaObs::default()
                })
            }
            Ok((s, _)) => LlamaObs {
                error: Some(format!("/running: HTTP {s}")),
                ..LlamaObs::default()
            },
            Err(e) => LlamaObs {
                error: Some(e),
                ..LlamaObs::default()
            },
        })
    };
    let onnx = async {
        let base = plan.onnx.as_deref()?;
        let r = passive_get(client, base, "/health", None).await;
        Some(match r.and_then(|(_, v)| onnx_loaded(&v)) {
            Ok(loaded) => OnnxObs {
                reachable: true,
                loaded,
                error: None,
            },
            Err(e) => OnnxObs {
                error: Some(e),
                ..OnnxObs::default()
            },
        })
    };
    let sidecar = async {
        let (url, key, personas) = plan.sidecar.as_ref()?;
        let u = reqwest::Url::parse(url).ok()?;
        let base = u.origin().ascii_serialization();
        let r = passive_get(client, &base, u.path(), key.as_deref()).await;
        Some(match r.and_then(|(_, v)| sidecar_personas(&v, personas)) {
            Ok(p) => SidecarObs {
                reachable: true,
                personas: p,
                error: None,
            },
            Err(e) => SidecarObs {
                error: Some(e),
                ..SidecarObs::default()
            },
        })
    };
    let (llama, onnx, sidecar) = tokio::join!(llama, onnx, sidecar);
    Observation {
        at: SystemTime::now(),
        lock: plan.lock.as_deref().map(lock_state),
        llama,
        onnx,
        sidecar,
    }
}

/// The node observer: the plan, the latest observation and the generation's publish state.
pub struct Observer {
    pub plan: Plan,
    pub env: ObserveEnv,
    latest: RwLock<Option<Arc<Observation>>>,
    retiring: AtomicBool,
}

impl Observer {
    pub fn new(providers: &[Arc<Provider>], env: ObserveEnv) -> Observer {
        Observer {
            plan: Plan::new(providers, &env),
            env,
            latest: RwLock::new(None),
            retiring: AtomicBool::new(false),
        }
    }

    pub fn latest(&self) -> Option<Arc<Observation>> {
        self.latest
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Store one observation (the loop's only write; tests seed through it).
    pub fn record(&self, o: Observation) {
        *self.latest.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(o));
    }

    pub async fn tick(&self, client: &reqwest::Client) {
        self.record(observe(client, &self.plan).await);
    }

    /// SIGUSR1: this generation stops publishing `fleet-status.json` for good.
    pub fn retire(&self) {
        self.retiring.store(true, Ordering::SeqCst);
    }

    /// The publish fence: never after retirement; `unmanaged` (no unit) publishes; a unit
    /// generation publishes only while the installer's pointer names its activation.
    pub fn may_publish(&self, activation: &str) -> bool {
        if self.retiring.load(Ordering::SeqCst) {
            return false;
        }
        if activation == "unmanaged" {
            return true;
        }
        self.env
            .current_file
            .as_deref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .is_some_and(|c| c.trim() == activation)
    }
}

/// Write `doc` to `<dir>/fleet-status.json` by temp file + rename; fail-open (an error is
/// returned for the caller to log once, never propagated to serving).
pub fn write_status_file(dir: &Path, doc: &Value) -> Result<(), String> {
    let tmp = dir.join(format!(".{FLEET_STATUS_FILE}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, format!("{doc}\n")).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, dir.join(FLEET_STATUS_FILE)).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e.to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dev_split_matches_glibc() {
        // makedev(8, 2) and makedev(259, 65537).
        assert_eq!(dev_parts(0x802), (8, 2));
        let dev = (259u64 << 8) | (65537u64 & 0xff) | ((65537u64 & !0xff) << 12);
        assert_eq!(dev_parts(dev), (259, 65537));
    }

    #[test]
    fn proc_locks_lines() {
        let t = "1: FLOCK  ADVISORY  WRITE 4242 08:02:131 0 EOF\n2: -> FLOCK  ADVISORY  WRITE 99 08:02:777 0 EOF\n3: POSIX  ADVISORY  READ 7 103:05:9 0 EOF\n";
        assert!(proc_locks_hold(t, 8, 2, 131));
        assert!(!proc_locks_hold(t, 8, 2, 777)); // a waiter is not a holder
        assert!(proc_locks_hold(t, 0x103, 5, 9));
        assert!(!proc_locks_hold(t, 8, 3, 131));
    }

    #[test]
    fn cold_persona_is_up_degraded_or_absent_is_down() {
        let ps: Vec<Persona> = ["cold", "warm", "bad", "absent"]
            .iter()
            .map(|n| Persona {
                provider: (*n).into(),
                persona: (*n).into(),
            })
            .collect();
        let body = serde_json::json!({"personas": {
            "cold": {"alive": false, "degraded": false},
            "warm": {"alive": true, "degraded": false},
            "bad": {"alive": false, "degraded": true}
        }});
        let up = sidecar_personas(&body, &ps).unwrap();
        assert!(up["cold"], "a not-yet-booted persona boots on request");
        assert!(up["warm"]);
        assert!(!up["bad"]);
        assert!(!up["absent"]);
    }
}
