//! Sandboxed image generation (`SIDECAR_IMAGE_GENERATION`).
//!
//! The policy (which threads declare `features.image_generation`), and the one write path for
//! a completed `imageGeneration` item: the inline `result` bytes go to a sidecar-owned tree,
//! `<SIDECAR_STATE_DIR>/generated/<persona>/<threadId>/<itemId>.png`, whose every component is
//! sidecar-generated or a validated opaque id. Codex's own `savedPath` copy is deleted only
//! when it canonicalises inside `<CODEX_HOME>/generated_images/<threadId>/`; otherwise it is
//! left and logged. Nothing model- or client-supplied ever names a write or a delete.

use crate::codex::Item;
use crate::protocol::Scope;
use crate::session;
use crate::sidecar::World;
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// The request header the router sets (and never forwards from inbound) on a request that
/// reached it over a peer link: such a client is not co-located, so it never gets generation.
pub const PEER_ORIGIN_HEADER: &str = "x-inference-peer-origin";

/// `SIDECAR_IMAGE_GENERATION`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Setting {
    #[default]
    Off,
    Parent,
    All,
}

impl Setting {
    pub fn parse(raw: Option<&str>) -> Result<Self, String> {
        match raw.map(str::trim).unwrap_or("") {
            "" | "off" => Ok(Self::Off),
            "parent" => Ok(Self::Parent),
            "all" => Ok(Self::All),
            other => Err(format!(
                "SIDECAR_IMAGE_GENERATION: expected off|parent|all, got {other:?}"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Parent => "parent",
            Self::All => "all",
        }
    }

    /// Whether the setting declares generation for a thread of `scope`, before the peer mark
    /// and the opt-in (see [`policy`]).
    pub fn declares_scope(self, scope: Scope) -> bool {
        match self {
            Self::Off => false,
            Self::Parent => scope == Scope::Parent,
            Self::All => true,
        }
    }
}

/// `SIDECAR_IMAGE_PEER`: whether an opted-in request may get the image inline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PeerSetting {
    #[default]
    Off,
    Inline,
}

impl PeerSetting {
    pub fn parse(raw: Option<&str>) -> Result<Self, String> {
        match raw.map(str::trim).unwrap_or("") {
            "" | "off" => Ok(Self::Off),
            "inline" => Ok(Self::Inline),
            other => Err(format!(
                "SIDECAR_IMAGE_PEER: expected off|inline, got {other:?}"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Inline => "inline",
        }
    }
}

/// A request's effective image policy, fixed at `thread/start` and part of the session
/// identity (see [`key_marker`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Policy {
    /// No generation declared.
    #[default]
    Off,
    /// Generation declared; the client gets the sandbox path text.
    Path,
    /// Generation declared; the client gets the image as a content block.
    Inline,
}

impl Policy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Path => "path",
            Self::Inline => "inline",
        }
    }

    pub fn declares(self) -> bool {
        self != Self::Off
    }
}

/// The pinned matrix: `inline` needs the scope declared, `SIDECAR_IMAGE_PEER=inline` and
/// the opt-in (peer-marked or not); otherwise a peer-marked request is `off` and any other
/// declared request is `path`.
pub fn policy(
    base: Setting,
    peer: PeerSetting,
    scope: Scope,
    peer_marked: bool,
    opt_in: bool,
) -> Policy {
    if !base.declares_scope(scope) {
        Policy::Off
    } else if peer == PeerSetting::Inline && opt_in {
        Policy::Inline
    } else if peer_marked {
        Policy::Off
    } else {
        Policy::Path
    }
}

/// The session-key suffix that keeps threads of different policies apart. Empty with
/// `SIDECAR_IMAGE_PEER=off` (keys byte-identical to before the setting existed, inline is
/// unreachable) and for `path` and scope-undeclared `off`; `#image=inline` for an inline
/// thread and `#image=off` for a peer-marked `off` whose scope the base setting declares
/// (so it never meets a local `path` thread under the same `session_id`). Appended after
/// any `:agent` part, so subagent rekeying (same suffix) never crosses policies.
pub fn key_marker(base: Setting, peer: PeerSetting, scope: Scope, p: Policy) -> &'static str {
    if peer == PeerSetting::Off {
        return "";
    }
    match p {
        Policy::Inline => "#image=inline",
        Policy::Off if base.declares_scope(scope) => "#image=off",
        _ => "",
    }
}

/// The opt-in: `"image_generation": true` (a JSON boolean, nothing else) in the parsed
/// `metadata.user_id` object.
pub fn opt_in_of(user_id: Option<&Value>) -> bool {
    user_id.and_then(|u| u.get("image_generation")) == Some(&Value::Bool(true))
}

/// The inline content block. The base64 lives only in this value and the sinks' wire
/// bytes, never in turn text, logs, outbox rows or the replayed outcome.
pub fn image_block(b64: &str) -> Value {
    json!({ "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": b64 } })
}

/// An opaque id fit to be a path component: `[A-Za-z0-9_-]{1,128}`.
pub fn valid_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Decoded length bound of a base64 string (`len*3/4`), checked before any decode.
pub fn decoded_len(b64: &str) -> usize {
    b64.len() / 4 * 3 + (b64.len() % 4) * 3 / 4
}

/// Standard base64 (padding optional, no whitespace); `None` on any invalid byte.
pub fn b64_decode(s: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    }
    let s = s.trim_end_matches('=').as_bytes();
    if s.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    for chunk in s.chunks(4) {
        let mut n = 0u32;
        for (i, c) in chunk.iter().enumerate() {
            n |= val(*c)? << (18 - 6 * i);
        }
        let bytes = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
        out.extend_from_slice(&bytes[..chunk.len() - 1]);
    }
    Some(out)
}

/// `(width, height)` from a PNG's IHDR; `None` when the bytes are not a PNG.
pub fn png_dims(b: &[u8]) -> Option<(u32, u32)> {
    const SIG: &[u8] = b"\x89PNG\r\n\x1a\n";
    if b.len() < 24 || &b[..8] != SIG || &b[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes(b[16..20].try_into().ok()?);
    let h = u32::from_be_bytes(b[20..24].try_into().ok()?);
    Some((w, h))
}

/// Codex's home for a persona: `SIDECAR_CODEX_HOME` with `{persona}` substituted.
pub fn codex_home(template: &str, persona: &str) -> PathBuf {
    PathBuf::from(template.replace("{persona}", persona))
}

/// Creates `dir` (and parents) 0700, refusing a symlinked or non-directory component under
/// `base` (which must already be trusted).
fn ensure_dir(base: &Path, rel: &[&str]) -> std::io::Result<PathBuf> {
    let mut p = base.to_path_buf();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&p)?;
    for c in rel {
        p.push(c);
        match fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_dir() => {}
            Ok(_) => {
                return Err(std::io::Error::other(format!(
                    "{} is not a plain directory",
                    p.display()
                )))
            }
            Err(_) => fs::DirBuilder::new().mode(0o700).create(&p)?,
        }
    }
    Ok(p)
}

/// Writes `bytes` to `<root>/<persona>/<tid>/<item>.png` (0700 dirs, 0600 file, `create_new`,
/// `O_NOFOLLOW`). Returns the absolute path.
pub fn write_png(
    root: &Path,
    persona: &str,
    tid: &str,
    item: &str,
    bytes: &[u8],
) -> std::io::Result<PathBuf> {
    let dir = ensure_dir(root, &[persona, tid])?;
    let path = dir.join(format!("{item}.png"));
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    Ok(std::path::absolute(&path).unwrap_or(path))
}

/// Deletes codex's own copy only inside the trusted per-thread root. `Ok(true)` deleted,
/// `Ok(false)` nothing to do, `Err(reason)` left in place.
pub fn cleanup_saved(home: &Path, tid: &str, saved: Option<&str>) -> Result<bool, String> {
    let Some(saved) = saved.filter(|s| !s.is_empty()) else {
        return Ok(false);
    };
    if !valid_id(tid) {
        return Err("thread id is not an opaque id".into());
    }
    let root = home
        .join("generated_images")
        .join(tid)
        .canonicalize()
        .map_err(|e| format!("trusted root unavailable: {e}"))?;
    let canon = Path::new(saved)
        .canonicalize()
        .map_err(|e| format!("savedPath unresolvable: {e}"))?;
    if canon == root || !canon.starts_with(&root) {
        return Err("savedPath outside the trusted root".into());
    }
    let m = fs::symlink_metadata(&canon).map_err(|e| e.to_string())?;
    if !m.file_type().is_file() {
        return Err("savedPath is not a regular file".into());
    }
    fs::remove_file(&canon).map_err(|e| e.to_string())?;
    Ok(true)
}

/// Removes the entries `depth` levels below `root` whose mtime is older than `cutoff_ms`
/// (never following a symlink, never leaving `root`). Depth 1 = `root/<x>`, 2 = `root/<a>/<b>`.
pub fn prune_tree(root: &Path, depth: usize, cutoff_ms: f64) {
    let Ok(m) = fs::symlink_metadata(root) else {
        return;
    };
    if !m.file_type().is_dir() {
        return;
    }
    let Ok(rd) = fs::read_dir(root) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(m) = fs::symlink_metadata(&p) else {
            continue;
        };
        if m.file_type().is_symlink() {
            continue;
        }
        if depth > 1 {
            if m.file_type().is_dir() {
                prune_tree(&p, depth - 1, cutoff_ms);
            }
            continue;
        }
        let mtime_ms = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(f64::MAX, |d| d.as_secs_f64() * 1000.0);
        if mtime_ms < cutoff_ms {
            // remove_dir_all does not follow symlinks inside the tree.
            if m.file_type().is_dir() {
                let _ = fs::remove_dir_all(&p);
            } else {
                let _ = fs::remove_file(&p);
            }
        }
    }
}

fn failure_text(item: &Item) -> String {
    let f = item.failure.clone().unwrap_or(Value::Null);
    let pick = |k: &[&str]| -> Option<String> {
        k.iter().find_map(|k| match f.get(*k) {
            Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
            Some(Value::Number(n)) => Some(n.to_string()),
            _ => None,
        })
    };
    let kind = match &f {
        Value::String(s) => Some(s.clone()),
        _ => pick(&["type", "code", "kind"]),
    }
    .unwrap_or_else(|| item.status.clone().unwrap_or_else(|| "failed".into()));
    let mut t = format!("[image generation failed: {kind}");
    if let Some(m) = pick(&["message"]) {
        t.push_str(&format!("; {m}"));
    }
    if let Some(r) = pick(&["resetsAt", "resets_at", "resetAt", "retryAfter"]) {
        t.push_str(&format!("; resets at {r}"));
    }
    t.push(']');
    t
}

/// `item/completed` for an `imageGeneration` item. `on_frame` has already returned for a
/// closed session. Guard order: verified reading on, ids valid, count cap, byte cap, then
/// decode/write; every terminal path runs the `savedPath` cleanup.
pub fn on_completed(w: &mut World, sid: u64, item: Item) {
    let Some(s) = w.sessions.get(&sid) else {
        return;
    };
    let pi = s.persona;
    let on = s.image_gen;
    let inline = s.image_policy == Policy::Inline;
    let count = s.images;
    let persona = w.personas[pi].name.clone();
    let tid = s.thread_id.as_ref().map(|t| t.as_str().to_string());
    let iid = item.id.as_ref().map(|i| i.as_str().to_string());
    let home = codex_home(&w.cfg.codex_home, &persona);
    let cleanup = |w: &mut World| {
        let t = tid.clone().unwrap_or_default();
        if let Err(reason) = cleanup_saved(&home, &t, item.saved_path.as_deref()) {
            w.log(
                "image-cleanup-skipped",
                json!({ "persona": persona, "threadId": tid, "itemId": iid,
                        "savedPath": item.saved_path, "reason": reason }),
            );
        }
    };
    if !on {
        cleanup(w);
        persona_trip(w, pi, sid);
        return;
    }
    let fail = |w: &mut World, bytes: usize, reason: &str, text: String| {
        w.log(
            "image-generation-failed",
            json!({ "persona": persona, "threadId": tid, "itemId": iid, "bytes": bytes, "reason": reason }),
        );
        session::emit_text(w, sid, &text);
    };
    let ids_ok = valid_id(&persona)
        && tid.as_deref().is_some_and(valid_id)
        && iid.as_deref().is_some_and(valid_id);
    let result = item.result.as_deref().filter(|r| !r.is_empty());
    let bytes = result.map_or(0, decoded_len);
    if item.failure.as_ref().is_some_and(|f| !f.is_null())
        || item.status.as_deref() == Some("failed")
    {
        fail(w, bytes, "failure", failure_text(&item));
        cleanup(w);
        return;
    }
    if !ids_ok {
        fail(
            w,
            bytes,
            "invalid-id",
            "[image generation failed: the item id is not an opaque id; nothing was saved]".into(),
        );
        cleanup(w);
        return;
    }
    let Some(result) = result else {
        let why = if item.file_id.is_some() {
            "[image generated as an attachment fileId; the sidecar does not fetch attachments, nothing was saved]"
        } else {
            "[image generation returned no image; nothing was saved]"
        };
        let reason = if item.file_id.is_some() {
            "file-id-only"
        } else {
            "no-result"
        };
        fail(w, 0, reason, why.into());
        cleanup(w);
        return;
    };
    let (max_n, max_b) = (w.cfg.image_max_per_thread, w.cfg.image_max_bytes);
    if count >= max_n {
        fail(
            w,
            bytes,
            "count-cap",
            format!("[image generation failed: per-thread limit of {max_n} images reached; nothing was saved]"),
        );
        cleanup(w);
        return;
    }
    if bytes > max_b {
        fail(
            w,
            bytes,
            "byte-cap",
            format!("[image generation failed: image exceeds the {max_b}-byte limit; nothing was saved]"),
        );
        cleanup(w);
        return;
    }
    let decoded = b64_decode(result);
    let dims = decoded.as_deref().and_then(png_dims);
    let (Some(png), Some((wd, ht))) = (decoded, dims) else {
        fail(
            w,
            bytes,
            "not-png",
            "[image generation failed: the result is not a base64 PNG; nothing was saved]".into(),
        );
        cleanup(w);
        return;
    };
    if inline {
        if let Some(s) = w.sessions.get_mut(&sid) {
            s.images += 1;
        }
        w.log(
            "image-generated",
            json!({ "persona": persona, "threadId": tid, "itemId": iid, "bytes": png.len(),
                    "delivery": "inline", "width": wd, "height": ht }),
        );
        session::emit_block(w, sid, &image_block(result));
        let rp = item.revised_prompt.clone().unwrap_or_default();
        session::emit_text(
            w,
            sid,
            &format!("[generated image ({wd}x{ht}); revised prompt: {rp}]"),
        );
        cleanup(w);
        return;
    }
    let root = Path::new(&w.cfg.state_dir).join("generated");
    let (t, i) = (
        tid.clone().unwrap_or_default(),
        iid.clone().unwrap_or_default(),
    );
    match write_png(&root, &persona, &t, &i, &png) {
        Ok(path) => {
            if let Some(s) = w.sessions.get_mut(&sid) {
                s.images += 1;
            }
            w.log(
                "image-generated",
                json!({ "persona": persona, "threadId": tid, "itemId": iid, "bytes": png.len(),
                        "path": path.to_string_lossy(), "width": wd, "height": ht }),
            );
            let rp = item.revised_prompt.clone().unwrap_or_default();
            let text = format!(
                "[generated image saved: {} ({wd}x{ht}); revised prompt: {rp}]",
                path.display()
            );
            session::emit_text(w, sid, &text);
        }
        Err(e) => fail(
            w,
            png.len(),
            "write-failed",
            format!("[image generation failed: could not save the image ({e})]"),
        ),
    }
    cleanup(w);
}

fn persona_trip(w: &mut World, pi: usize, sid: u64) {
    crate::persona::trip_boundary(w, pi, Value::from("imageGeneration"), Some(sid));
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG_1X2: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR\0\0\0\x01\0\0\0\x02\x08\x02\0\0\0";

    #[test]
    fn setting_parse_and_declare() {
        assert_eq!(Setting::parse(None), Ok(Setting::Off));
        assert_eq!(Setting::parse(Some("parent")), Ok(Setting::Parent));
        assert!(Setting::parse(Some("yes")).is_err());
        assert!(!Setting::Off.declares_scope(Scope::Parent));
        assert!(Setting::Parent.declares_scope(Scope::Parent));
        assert!(!Setting::Parent.declares_scope(Scope::Subagent));
        assert!(Setting::All.declares_scope(Scope::Subagent));
        assert_eq!(PeerSetting::parse(None), Ok(PeerSetting::Off));
        assert_eq!(PeerSetting::parse(Some("inline")), Ok(PeerSetting::Inline));
        assert!(PeerSetting::parse(Some("on")).is_err());
    }

    /// base × peer setting × peer mark × opt-in × scope, against the pinned matrix.
    #[test]
    fn policy_matrix() {
        use Policy as P;
        for base in [Setting::Off, Setting::Parent, Setting::All] {
            for peer in [PeerSetting::Off, PeerSetting::Inline] {
                for scope in [Scope::Parent, Scope::Subagent] {
                    for marked in [false, true] {
                        for opt in [false, true] {
                            let got = policy(base, peer, scope, marked, opt);
                            let want = if !base.declares_scope(scope) {
                                P::Off
                            } else if peer == PeerSetting::Inline && opt {
                                P::Inline
                            } else if marked {
                                P::Off
                            } else {
                                P::Path
                            };
                            assert_eq!(got, want, "{base:?} {peer:?} {scope:?} {marked} {opt}");
                            if peer == PeerSetting::Off {
                                assert_ne!(got, P::Inline, "inline unreachable with peer off");
                                assert_eq!(key_marker(base, peer, scope, got), "");
                                // today's behaviour: peer mark → off, else the base setting
                                let today = !marked && base.declares_scope(scope);
                                assert_eq!(got.declares(), today);
                            }
                        }
                    }
                }
            }
        }
        let (a, i) = (Setting::All, PeerSetting::Inline);
        assert_eq!(key_marker(a, i, Scope::Parent, P::Path), "");
        assert_eq!(key_marker(a, i, Scope::Parent, P::Off), "#image=off");
        assert_eq!(key_marker(a, i, Scope::Parent, P::Inline), "#image=inline");
        assert_eq!(key_marker(Setting::Off, i, Scope::Parent, P::Off), "");
    }

    #[test]
    fn opt_in_only_boolean_true() {
        assert!(opt_in_of(Some(&json!({ "image_generation": true }))));
        for v in [
            json!({ "image_generation": "true" }),
            json!({ "image_generation": 1 }),
            json!({ "image_generation": false }),
            json!({}),
            json!("x"),
        ] {
            assert!(!opt_in_of(Some(&v)), "{v}");
        }
        assert!(!opt_in_of(None));
    }

    #[test]
    fn ids() {
        assert!(valid_id("ig_abc-1"));
        for bad in ["", "../x", "a/b", "a.png", &"x".repeat(129)] {
            assert!(!valid_id(bad), "{bad}");
        }
    }

    #[test]
    fn ihdr_and_base64() {
        assert_eq!(png_dims(PNG_1X2), Some((1, 2)));
        assert_eq!(png_dims(b"not a png at all, no sir, not one"), None);
        assert_eq!(b64_decode("aGVsbG8="), Some(b"hello".to_vec()));
        assert_eq!(b64_decode("aGVsbG8"), Some(b"hello".to_vec()));
        assert_eq!(b64_decode("a$=="), None);
        assert_eq!(decoded_len("aGVsbG8="), 6);
    }

    #[test]
    fn retention_prunes_only_old_entries_and_skips_symlinks() {
        let d = std::env::temp_dir().join(format!("imagegen-ret-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let old = d.join("p/old");
        let new = d.join("p/new");
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(&new).unwrap();
        let outside = d.join("outside");
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, d.join("p/link")).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64()
            * 1000.0;
        // every entry is "old" relative to a cutoff in the future, except via the skip rules
        prune_tree(&d.join("p"), 1, now + 60_000.0);
        assert!(!old.exists() && !new.exists());
        assert!(outside.exists(), "a symlink is never followed");
        fs::create_dir_all(&new).unwrap();
        prune_tree(&d.join("p"), 1, now - 60_000.0);
        assert!(new.exists(), "a fresh entry is kept");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn cleanup_only_inside_trusted_root() {
        let d = std::env::temp_dir().join(format!("imagegen-cl-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("generated_images/t1")).unwrap();
        let inside = d.join("generated_images/t1/i.png");
        fs::write(&inside, b"x").unwrap();
        let outside = d.join("o.png");
        fs::write(&outside, b"x").unwrap();
        assert!(cleanup_saved(&d, "t1", Some(outside.to_str().unwrap())).is_err());
        assert!(outside.exists());
        let sneaky = d.join("generated_images/t1/../../o.png");
        assert!(cleanup_saved(&d, "t1", Some(sneaky.to_str().unwrap())).is_err());
        assert_eq!(
            cleanup_saved(&d, "t1", Some(inside.to_str().unwrap())),
            Ok(true)
        );
        assert!(!inside.exists());
        assert_eq!(cleanup_saved(&d, "t1", None), Ok(false));
        let _ = fs::remove_dir_all(&d);
    }
}
