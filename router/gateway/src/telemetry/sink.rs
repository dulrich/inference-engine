//! The 0006 jsonl sink: whole-line buffered appends on a dedicated writer thread, UTC-day +
//! size rotation to `router-YYYY-MM-DD.N.jsonl`, `keepFiles` retention, and fail-open (a sink
//! error never fails or delays a request: the queue is bounded, a failing directory is retried
//! with backoff, and dropped lines are counted and reported on `/health`).

use crate::env::{self, Env};
use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Flush threshold for the pending whole-line buffer, and the per-line cap (0006).
pub const LINE_CAP_BYTES: usize = 64 * 1024;
const DEFAULT_DIR: &str = "/var/log/inference-router";
const DEFAULT_MAX_BYTES: u64 = 16 * 1024 * 1024;
const DEFAULT_KEEP_FILES: usize = 14;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SinkOptions {
    pub dir: PathBuf,
    pub max_bytes: u64,
    pub keep_files: usize,
}

pub type Clock = Arc<dyn Fn() -> SystemTime + Send + Sync>;

pub fn system_clock() -> Clock {
    Arc::new(SystemTime::now)
}

/// `ROUTER_TELEMETRY_{ENABLED,DIR,MAX_BYTES,KEEP_FILES}` with the 0006 defaults. Invalid values
/// warn once and take the default (the sink is fail-open).
pub fn options_from_env(env: Env) -> (bool, SinkOptions) {
    let dir = env::string(env, "ROUTER_TELEMETRY_DIR").unwrap_or_else(|| DEFAULT_DIR.to_string());
    (
        env::flag_or_warn(env, "ROUTER_TELEMETRY_ENABLED", true),
        SinkOptions {
            dir: PathBuf::from(dir),
            max_bytes: env::positive_or_warn(env, "ROUTER_TELEMETRY_MAX_BYTES", DEFAULT_MAX_BYTES),
            keep_files: env::positive_or_warn(
                env,
                "ROUTER_TELEMETRY_KEEP_FILES",
                DEFAULT_KEEP_FILES,
            ),
        },
    )
}

/// Days since the epoch → (year, month, day), proleptic Gregorian (Hinnant's civil_from_days).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

fn split_ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis() as u64
}

fn split(t: SystemTime) -> (i64, u64) {
    let ms = split_ms(t);
    ((ms / 86_400_000) as i64, ms % 86_400_000)
}

/// `YYYY-MM-DD` (UTC).
pub fn utc_day(t: SystemTime) -> String {
    let (y, m, d) = civil(split(t).0);
    format!("{y:04}-{m:02}-{d:02}")
}

/// `YYYY-MM-DDTHH:MM:SS.mmmZ` (UTC), the JS `toISOString` shape.
pub fn iso8601(t: SystemTime) -> String {
    let (days, ms) = split(t);
    let (y, m, d) = civil(days);
    let s = ms / 1000;
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        s / 3600,
        (s / 60) % 60,
        s % 60,
        ms % 1000
    )
}

enum Msg {
    Line(String),
    Flush(Sender<()>),
}

/// Bounded queue depth, in lines: typical records are ~1-2 KiB (about 2 MiB queued), the
/// worst case is 1024 x `LINE_CAP_BYTES` = 64 MiB, so memory stays bounded even before a
/// failure is observed; a full queue drops and counts instead of blocking a request path.
pub const QUEUE_CAPACITY: usize = 1024;
/// First retry-after delay after a failed write, doubling per failed probe up to the cap.
pub const BACKOFF_START_MS: u64 = 1_000;
pub const BACKOFF_CAP_MS: u64 = 5 * 60 * 1_000;

/// The retry delay after a failure: `BACKOFF_START_MS` for the first, double the previous
/// one for each failed probe, capped at `BACKOFF_CAP_MS`.
pub fn next_backoff_ms(previous: Option<u64>) -> u64 {
    previous.map_or(BACKOFF_START_MS, |p| {
        p.saturating_mul(2).min(BACKOFF_CAP_MS)
    })
}

/// Sink state as `/health` reports it: `ok`, or `retrying` (writes fail; batches are dropped
/// and counted until the retry-after time, then one batch probes the directory).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SinkStatus {
    pub retrying: bool,
    pub last_error: Option<String>,
    /// Cumulative since start (queue-full drops plus batches dropped during an outage).
    pub dropped_lines: u64,
    /// Epoch ms before which batches are dropped unprobed; `None` while ok.
    pub retry_after_ms: Option<u64>,
}

impl SinkStatus {
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "state": if self.retrying { "retrying" } else { "ok" },
            "lastError": self.last_error,
            "droppedLines": self.dropped_lines,
        })
    }
}

#[derive(Default)]
struct Inner {
    retry_after_ms: Option<u64>,
    last_error: Option<String>,
}

#[derive(Default)]
struct Shared {
    dropped: AtomicU64,
    inner: Mutex<Inner>,
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Cheap, non-blocking handle: `write` serializes and enqueues; the thread does all I/O.
pub struct Sink {
    tx: SyncSender<Msg>,
    shared: Arc<Shared>,
}

impl Sink {
    pub fn new(options: SinkOptions, clock: Clock) -> Arc<Sink> {
        Self::with_capacity(options, clock, QUEUE_CAPACITY)
    }

    pub fn with_capacity(options: SinkOptions, clock: Clock, capacity: usize) -> Arc<Sink> {
        let (tx, rx) = mpsc::sync_channel(capacity.max(1));
        let shared = Arc::new(Shared::default());
        let mut w = Writer {
            max_bytes: options.max_bytes.max(1024),
            keep_files: options.keep_files.max(1),
            dir: options.dir,
            clock,
            shared: shared.clone(),
            backoff_ms: None,
            outage_dropped: 0,
            day: None,
            index: 0,
            current: 0,
            prune: false,
        };
        let spawned = std::thread::Builder::new()
            .name("router-telemetry".into())
            .spawn(move || w.run(rx));
        if let Err(e) = spawned {
            let why = format!("writer thread failed to start: {e}");
            eprintln!("router request telemetry failing: {why}");
            let mut g = shared.lock();
            g.retry_after_ms = Some(u64::MAX);
            g.last_error = Some(why);
        }
        Arc::new(Sink { tx, shared })
    }

    /// True while writes are failing (the progress ticker is not worth starting then).
    pub fn is_retrying(&self) -> bool {
        self.shared.lock().retry_after_ms.is_some()
    }

    pub fn snapshot(&self) -> SinkStatus {
        let g = self.shared.lock();
        SinkStatus {
            retrying: g.retry_after_ms.is_some(),
            last_error: g.last_error.clone(),
            dropped_lines: self.shared.dropped.load(Ordering::Relaxed),
            retry_after_ms: g.retry_after_ms,
        }
    }

    /// Queue one record. Never blocks, never panics; an oversized line is dropped, a full
    /// queue drops the line and counts it.
    pub fn write(&self, record: &Value) {
        let mut line = record.to_string();
        line.push('\n');
        if line.len() > LINE_CAP_BYTES {
            return;
        }
        if self.tx.try_send(Msg::Line(line)).is_err() {
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Block until every line queued before this call has been attempted (tests; nothing calls it at shutdown).
    pub fn flush(&self) {
        let (ack, done) = mpsc::channel();
        if self.tx.send(Msg::Flush(ack)).is_ok() {
            let _ = done.recv_timeout(Duration::from_secs(5));
        }
    }
}

struct Writer {
    dir: PathBuf,
    max_bytes: u64,
    keep_files: usize,
    clock: Clock,
    shared: Arc<Shared>,
    /// The delay in force for the current outage; `None` while ok.
    backoff_ms: Option<u64>,
    /// Lines dropped in the current outage (the recovery line reports it).
    outage_dropped: u64,
    day: Option<String>,
    index: u64,
    current: u64,
    prune: bool,
}

fn parse_name(name: &str) -> Option<(&str, u64)> {
    let rest = name.strip_prefix("router-")?.strip_suffix(".jsonl")?;
    let (day, idx) = rest.split_once('.')?;
    let b = day.as_bytes();
    let day_ok = b.len() == 10
        && b.iter().enumerate().all(|(i, c)| {
            if i == 4 || i == 7 {
                *c == b'-'
            } else {
                c.is_ascii_digit()
            }
        });
    let idx_ok = !idx.is_empty() && idx.bytes().all(|c| c.is_ascii_digit());
    if !(day_ok && idx_ok) {
        return None;
    }
    Some((day, idx.parse().ok()?))
}

impl Writer {
    fn run(&mut self, rx: Receiver<Msg>) {
        let mut buf = String::new();
        while let Ok(first) = rx.recv() {
            let mut acks = Vec::new();
            let mut next = Some(first);
            while let Some(msg) = next.take() {
                match msg {
                    Msg::Line(l) => buf.push_str(&l),
                    Msg::Flush(a) => acks.push(a),
                }
                if buf.len() < LINE_CAP_BYTES && acks.is_empty() {
                    next = rx.try_recv().ok();
                }
            }
            if !buf.is_empty() {
                self.batch(&buf);
                buf.clear();
            }
            for a in acks {
                let _ = a.send(());
            }
        }
    }

    fn now_ms(&self) -> u64 {
        split_ms((self.clock)())
    }

    /// One batch: dropped and counted while retry-after is in force; otherwise written, which
    /// is the probe after an outage. Logs once entering failure and once on recovery.
    fn batch(&mut self, payload: &str) {
        let lines = payload.matches('\n').count() as u64;
        let now = self.now_ms();
        let until = self.shared.lock().retry_after_ms;
        if until.is_some_and(|t| now < t) {
            self.drop_lines(lines);
            return;
        }
        match self.append(payload) {
            Ok(()) => {
                if self.backoff_ms.take().is_some() {
                    let mut g = self.shared.lock();
                    g.retry_after_ms = None;
                    g.last_error = None;
                    drop(g);
                    eprintln!(
                        "router request telemetry recovered: sink directory {} is writable again ({} lines dropped during the outage)",
                        self.dir.display(),
                        self.outage_dropped
                    );
                    self.outage_dropped = 0;
                }
            }
            Err(why) => {
                let first = self.backoff_ms.is_none();
                let delay = next_backoff_ms(self.backoff_ms);
                self.backoff_ms = Some(delay);
                if first {
                    eprintln!(
                        "router request telemetry failing: sink directory {} is missing or not writable ({why}); dropping lines and retrying with backoff",
                        self.dir.display()
                    );
                }
                let mut g = self.shared.lock();
                g.retry_after_ms = Some(now.saturating_add(delay));
                g.last_error = Some(why);
                drop(g);
                self.drop_lines(lines);
            }
        }
    }

    fn drop_lines(&mut self, lines: u64) {
        self.outage_dropped += lines;
        self.shared.dropped.fetch_add(lines, Ordering::Relaxed);
    }

    fn append(&mut self, payload: &str) -> Result<(), String> {
        fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let target = self.target(payload.len() as u64);
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&target)
            .and_then(|mut f| f.write_all(payload.as_bytes()))
            .map_err(|e| e.to_string())?;
        self.current += payload.len() as u64;
        if std::mem::take(&mut self.prune) {
            self.prune_files();
        }
        Ok(())
    }

    fn file(&self, day: &str, index: u64) -> PathBuf {
        self.dir.join(format!("router-{day}.{index}.jsonl"))
    }

    /// Overlap-safe (two generations write one directory during a retire): the rotation state
    /// is re-read from the directory before every batch, never kept process-local. The newest
    /// index of the day and its on-disk size decide the target; a batch that would overflow it
    /// opens `max + 1`, which a concurrent writer computes identically, so both append to the
    /// same file. Each batch is one `O_APPEND` write of whole lines, so lines never interleave.
    fn target(&mut self, incoming: u64) -> PathBuf {
        let day = utc_day((self.clock)());
        if self.day.as_deref() != Some(day.as_str()) {
            self.day = Some(day.clone());
            self.index = 0;
            self.prune = true;
        }
        let newest = self
            .list()
            .iter()
            .filter_map(|n| parse_name(n).filter(|(d, _)| *d == day).map(|(_, i)| i))
            .max()
            .unwrap_or(0);
        self.index = self.index.max(newest);
        self.current = size_of(&self.file(&day, self.index));
        if self.current > 0 && self.current + incoming > self.max_bytes {
            self.index += 1;
            self.current = 0;
            self.prune = true;
        }
        self.file(&day, self.index)
    }

    fn list(&self) -> Vec<String> {
        let mut v: Vec<(String, u64, String)> = fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter_map(|n| parse_name(&n).map(|(d, i)| (d.to_string(), i, n.clone())))
            .collect();
        // Oldest first by (UTC day, numeric index).
        v.sort();
        v.into_iter().map(|(_, _, n)| n).collect()
    }

    /// Removes the oldest files beyond `keep_files`. Safe beside a second writer: a file the
    /// other writer already removed is ignored, and the file this writer appends to is never
    /// removed (it is the newest of its day, so pruning reaches it only when `keep_files` is 0).
    fn prune_files(&self) {
        let files = self.list();
        let keep = self.day.as_deref().map(|d| self.file(d, self.index));
        if files.len() > self.keep_files {
            for n in &files[..files.len() - self.keep_files] {
                let p = self.dir.join(n);
                if keep.as_deref() != Some(p.as_path()) {
                    let _ = fs::remove_file(p);
                }
            }
        }
    }
}

fn size_of(p: &Path) -> u64 {
    fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}
