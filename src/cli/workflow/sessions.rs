use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::discovery::lexically_clean;
use crate::query::{format_utc_rfc3339_nano, parse_rfc3339_system_time};
use crate::safe_fs::{SafeFsError, open_regular_file, read_bounded_regular_file};
use crate::state::{
    DurableBatch, LockError, StateLock, atomic_write_with_mode, probe_lock_held,
    validate_existing_state_dir,
};
use crate::store::format_id;
use crate::tail::{ActivityTracker, MAX_SESSION_HEADER_BYTES, validate_header};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSessionRecord {
    pub worktree: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub branch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session_file: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
}

impl TaskSessionRecord {
    pub fn elapsed_duration(&self) -> Duration {
        match self.elapsed_ms {
            Some(ms) if ms > 0 => Duration::from_millis(ms as u64),
            _ => Duration::ZERO,
        }
    }

    pub fn set_elapsed_duration(&mut self, d: Duration) {
        let ms = d.as_millis().min(i64::MAX as u128) as i64;
        self.elapsed_ms = Some(ms);
    }

    pub fn start_run(&mut self, at: SystemTime) {
        self.started_at = format_utc_rfc3339_nano(at);
        self.pid = Some(std::process::id());
    }

    pub fn finish_run(&mut self, at: SystemTime) {
        let started = parse_rfc3339_system_time(&self.started_at);
        self.started_at.clear();
        self.pid = None;
        if let Some(started_at) = started {
            let delta = at.duration_since(started_at).unwrap_or(Duration::ZERO);
            let total = self.elapsed_duration().saturating_add(delta);
            self.set_elapsed_duration(total);
        }
    }
}

pub fn run_lock_path(state_dir: &Path, number: usize) -> PathBuf {
    state_dir.join(format!("run-{number}.lock"))
}

/// Return the task-wide operation lock path `<state_dir>/<prefix_lower>-<N>.lock`,
/// using `task-run-<N>.lock` when the repository prefix is `RUN` so it does not
/// collide with `run-<N>.lock`.
pub fn task_lock_path(state_dir: &Path, prefix: &str, number: usize) -> PathBuf {
    let name = format!("{}-{number}.lock", prefix.to_ascii_lowercase());
    let path = state_dir.join(&name);
    if path == run_lock_path(state_dir, number) {
        return state_dir.join(format!("task-{name}"));
    }
    path
}

/// Format a busy task lock error:
/// `<ID> already has a running agent or task operation` (appending `: <worktree>`
/// when a saved checkout is known).
fn task_lock_busy_error(state_dir: &Path, prefix: &str, number: usize) -> String {
    let id = format_id(prefix, number);
    if let Ok(Some(saved)) = read_task_session(state_dir, number) {
        if !saved.worktree.is_empty() {
            return format!(
                "{id} already has a running agent or task operation: {}",
                saved.worktree
            );
        }
    }
    format!("{id} already has a running agent or task operation")
}

/// Probe whether the task lock for `(prefix, number)` is currently held
/// without acquiring or creating the lock file.
pub fn check_task_unlocked(state_dir: &Path, prefix: &str, number: usize) -> Result<(), String> {
    if !validate_existing_state_dir(state_dir)? {
        return Ok(());
    }
    let path = task_lock_path(state_dir, prefix, number);
    let held = probe_lock_held(&path).map_err(|e| e.to_string())?;
    if held {
        return Err(task_lock_busy_error(state_dir, prefix, number));
    }
    Ok(())
}

/// Acquire the exclusive task operation lock for `(prefix, number)`, formatting
/// contention with `task_lock_busy_error`.
pub fn acquire_task_lock(
    state_dir: &Path,
    prefix: &str,
    number: usize,
) -> Result<StateLock, String> {
    let path = task_lock_path(state_dir, prefix, number);
    StateLock::try_exclusive(&path).map_err(|e| match e {
        LockError::Busy => task_lock_busy_error(state_dir, prefix, number),
        LockError::Io(msg) => msg,
    })
}

pub(super) fn active_lock_path(
    state_dir: &Path,
    prefix: &str,
    number: usize,
    saved: Option<&TaskSessionRecord>,
) -> PathBuf {
    if let Some(rec) = saved {
        if rec.branch.is_empty() {
            // Older launchers only held the task-wide lifetime lock.
            return task_lock_path(state_dir, prefix, number);
        }
    }
    run_lock_path(state_dir, number)
}

pub fn checkout_session_path(state_dir: &Path, worktree: &str, branch: &str) -> PathBuf {
    use std::fmt::Write as _;
    let mut payload = Vec::with_capacity(worktree.len() + 1 + branch.len());
    payload.extend_from_slice(worktree.as_bytes());
    payload.push(0);
    payload.extend_from_slice(branch.as_bytes());
    let digest = sha256(&payload);
    let mut hex = String::with_capacity(64);
    for b in digest {
        let _ = write!(hex, "{b:02x}");
    }
    state_dir.join(format!("checkout-{hex}.json"))
}

pub fn write_task_session(
    state_dir: &Path,
    number: usize,
    record: &TaskSessionRecord,
) -> Result<(), String> {
    let mut rec_bytes = serde_json::to_vec(record).map_err(|e| e.to_string())?;
    rec_bytes.push(b'\n');
    let mut batch = DurableBatch::default();
    if !record.session_file.is_empty() && !record.branch.is_empty() {
        batch.atomic_write(
            &checkout_session_path(state_dir, &record.worktree, &record.branch),
            &rec_bytes,
        )?;
    }
    batch.atomic_write(&claim_path(state_dir, number), &rec_bytes)?;
    batch.sync_directories()
}

fn claim_path(state_dir: &Path, number: usize) -> PathBuf {
    state_dir.join(format!("claim-{number}.json"))
}

pub fn read_task_session(
    state_dir: &Path,
    number: usize,
) -> Result<Option<TaskSessionRecord>, String> {
    if !validate_existing_state_dir(state_dir)? {
        return Ok(None);
    }
    let p = claim_path(state_dir, number);
    match read_bounded_regular_file(&p, true, 64 << 10) {
        Ok((bytes, _)) => {
            let rec: TaskSessionRecord = serde_json::from_slice(&bytes)
                .map_err(|e| format!("parse {}: {e}", p.display()))?;
            if !Path::new(&rec.worktree).is_absolute()
                || (!rec.session_file.is_empty() && !Path::new(&rec.session_file).is_absolute())
            {
                return Err(format!(
                    "invalid saved checkout or session in claim-{number}.json"
                ));
            }
            Ok(Some(rec))
        }
        Err(crate::safe_fs::SafeFsError::NotFound) => Ok(None),
        Err(e) => Err(format!("read {}: {e}", p.display())),
    }
}

fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity((data.len() + 9 + 63) & !63);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Encode `s` as an ASCII-only JSON string literal, escaping control
/// characters and non-ASCII code points as lowercase `\uXXXX` (using UTF-16
/// surrogate pairs for non-BMP characters) while leaving printable ASCII
/// (including `<`, `>`, and `&`) unescaped.
fn json_escape_ascii(s: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        let cp = c as u32;
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ if cp < 0x20 => {
                let _ = write!(out, "\\u{cp:04x}");
            }
            _ if cp <= 0x7f => out.push(c),
            _ if cp <= 0xffff => {
                let _ = write!(out, "\\u{cp:04x}");
            }
            _ => {
                let mut pair = [0u16; 2];
                for unit in c.encode_utf16(&mut pair) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
        }
    }
    out.push('"');
    out
}

/// Path to the legacy `session-<sha256>.launch` pointer file, keyed by the
/// SHA-256 of the ASCII-escaped JSON array `[<worktree>, <number>]`.
pub fn legacy_session_launch_path(state_dir: &Path, worktree: &str, number: usize) -> PathBuf {
    use std::fmt::Write as _;
    let payload = format!("[{}, {number}]", json_escape_ascii(worktree));
    let digest = sha256(payload.as_bytes());
    let mut hex = String::with_capacity(64);
    for b in digest {
        let _ = write!(hex, "{b:02x}");
    }
    state_dir.join(format!("session-{hex}.launch"))
}

/// Read the legacy `session-<sha256>.launch` pointer file when `claim-<N>.json`
/// is absent or lacks `session_file`.
pub fn legacy_session(
    state_dir: &Path,
    worktree: &str,
    number: usize,
) -> Result<Option<String>, String> {
    if !validate_existing_state_dir(state_dir)? {
        return Ok(None);
    }
    let launch_path = legacy_session_launch_path(state_dir, worktree, number);
    let bytes = match read_bounded_regular_file(&launch_path, true, 64 << 10) {
        Ok((bytes, _)) => bytes,
        Err(crate::safe_fs::SafeFsError::NotFound) => return Ok(None),
        Err(e) => return Err(format!("read {}: {e}", launch_path.display())),
    };
    let text =
        std::str::from_utf8(&bytes).map_err(|_| "invalid saved task session path".to_string())?;
    let trimmed = text.trim();
    let p = Path::new(trimmed);
    let sessions_dir = lexically_clean(&state_dir.join("sessions"));
    let cleaned = lexically_clean(p);
    if trimmed.is_empty()
        || !p.is_absolute()
        || trimmed.ends_with('/')
        || cleaned.parent() != Some(sessions_dir.as_path())
    {
        return Err("invalid saved task session path".to_string());
    }
    Ok(Some(trimmed.to_owned()))
}

/// Directory overrides captured from Pi's process environment.
#[derive(Debug, Clone, Copy, Default)]
pub struct PiSessionDirs<'a> {
    pub agent_dir: Option<&'a Path>,
    pub session_dir: Option<&'a Path>,
}

impl<'a> PiSessionDirs<'a> {
    fn session_override(self) -> Option<&'a Path> {
        self.session_dir.filter(|p| !p.as_os_str().is_empty())
    }
}

fn resolve_pi_directory(scope: &Path, home: Option<&Path>, raw: &Path) -> Result<PathBuf, String> {
    if let Ok(rest) = raw.strip_prefix("~") {
        let h = home.ok_or_else(|| "locate Pi session store: HOME is unset".to_string())?;
        Ok(h.join(rest))
    } else {
        Ok(scope.join(raw))
    }
}

fn pi_sessions_dir(
    scope: &Path,
    home: Option<&Path>,
    dirs: PiSessionDirs<'_>,
) -> Result<PathBuf, String> {
    let root = if let Some(raw) = dirs.session_override() {
        resolve_pi_directory(scope, home, raw)?
    } else {
        let agent_dir = match dirs.agent_dir.filter(|p| !p.as_os_str().is_empty()) {
            Some(raw) => resolve_pi_directory(scope, home, raw)?,
            None => home
                .ok_or_else(|| "locate Pi session store: HOME is unset".to_string())?
                .join(".pi/agent"),
        };
        agent_dir.join("sessions")
    };
    Ok(root.join("dev.wincent.tasks"))
}

fn check_session_directory(dir: &Path) -> Result<(), String> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(format!(
            "session directory is not a real directory: {}",
            dir.display()
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("inspect Pi sessions dir {}: {e}", dir.display())),
    }
}

fn generate_uuid_v4() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    let mut f = fs::File::open("/dev/urandom").map_err(|e| format!("open /dev/urandom: {e}"))?;
    f.read_exact(&mut bytes)
        .map_err(|e| format!("read /dev/urandom: {e}"))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    ))
}

/// Reuse a valid session in the selected store, or initialize a new Pi v3
/// JSONL session with `"cwd"` pointing at the canonical task checkout.
pub fn prepare_pi_session(
    state_dir: &Path,
    scope: &Path,
    wt_path: &Path,
    branch: &str,
    number: usize,
    home: Option<&Path>,
    dirs: PiSessionDirs<'_>,
) -> Result<TaskSessionRecord, String> {
    let sessions_dir = pi_sessions_dir(scope, home, dirs)?;
    let allow_legacy = dirs.session_override().is_none();
    let legacy_dir = state_dir.join("sessions");
    let canonical_wt = fs::canonicalize(wt_path).unwrap_or_else(|_| wt_path.to_path_buf());
    let wt_str = canonical_wt.to_string_lossy().into_owned();

    let mut record = TaskSessionRecord {
        worktree: wt_str.clone(),
        branch: branch.to_owned(),
        ..Default::default()
    };

    let prior = match read_task_session(state_dir, number)? {
        Some(saved)
            if saved.worktree == wt_str && (saved.branch.is_empty() || saved.branch == branch) =>
        {
            Some(saved)
        }
        _ => {
            let fallback_path = checkout_session_path(state_dir, &wt_str, branch);
            match read_bounded_regular_file(&fallback_path, true, 64 << 10) {
                Ok((bytes, _)) => {
                    let previous: TaskSessionRecord = serde_json::from_slice(&bytes)
                        .map_err(|e| format!("parse {}: {e}", fallback_path.display()))?;
                    if previous.worktree != wt_str
                        || previous.branch != branch
                        || !Path::new(&previous.session_file).is_absolute()
                    {
                        return Err(
                            "saved session identifies a different task checkout".to_string()
                        );
                    }
                    Some(previous)
                }
                Err(crate::safe_fs::SafeFsError::NotFound) => None,
                Err(e) => return Err(format!("read {}: {e}", fallback_path.display())),
            }
        }
    };

    let mut crashed_start = None;
    if let Some(prior) = prior {
        if prior.elapsed_ms.is_some() {
            record.set_elapsed_duration(prior.elapsed_duration());
        }
        // Check the saved path before opening it. A sandboxed launch and an
        // unsandboxed launch may share a checkout, but not its transcript.
        if Path::new(&prior.session_file)
            .parent()
            .is_some_and(|parent| parent == sessions_dir || (allow_legacy && parent == legacy_dir))
        {
            crashed_start = parse_rfc3339_system_time(&prior.started_at);
            record.session_file = prior.session_file;
            record.session_id = prior.session_id;
        }
    }

    if allow_legacy && record.session_file.is_empty() {
        if let Some(legacy_path) = legacy_session(state_dir, &wt_str, number)? {
            record.session_file = lexically_clean(Path::new(&legacy_path))
                .to_string_lossy()
                .into_owned();
        }
    }

    if !record.session_file.is_empty() {
        if let Some(parent) = Path::new(&record.session_file).parent() {
            check_session_directory(parent)?;
        }
        match open_validated_session(&record) {
            Ok(Some(file)) => {
                if let Some(started) = crashed_start {
                    let mut segment = Duration::ZERO;
                    if let Ok(mut tracker) =
                        ActivityTracker::new(file, PathBuf::from(&record.session_file))
                    {
                        if let Ok(Some(act)) = tracker.poll_at(SystemTime::UNIX_EPOCH) {
                            if let Ok(delta) = act.at.duration_since(started) {
                                segment = delta;
                            }
                        }
                    }
                    let total = record.elapsed_duration().saturating_add(segment);
                    record.set_elapsed_duration(total);
                }
                return Ok(record);
            }
            Ok(None) => {}
            Err(e) => return Err(format!("open saved Pi session: {e}")),
        }
    }

    if crashed_start.is_some() {
        let d = record.elapsed_duration();
        record.set_elapsed_duration(d);
    }

    if let Some(parent) = sessions_dir.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create Pi sessions dir {}: {e}", sessions_dir.display()))?;
        }
    }
    match fs::DirBuilder::new().mode(0o700).create(&sessions_dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => {
            return Err(format!(
                "create Pi sessions dir {}: {e}",
                sessions_dir.display()
            ));
        }
    }
    check_session_directory(&sessions_dir)?;
    let id = generate_uuid_v4()?;
    let session_file = sessions_dir.join(format!("{id}.jsonl"));
    let header = serde_json::json!({
        "type": "session",
        "version": 3,
        "id": id,
        "cwd": wt_str,
        "timestamp": format_utc_rfc3339_nano(SystemTime::now()),
    });
    let mut line = serde_json::to_string(&header).map_err(|e| e.to_string())?;
    line.push('\n');
    atomic_write_with_mode(&session_file, line.as_bytes(), 0o600)?;

    record.session_id = Some(id);
    record.session_file = session_file.to_string_lossy().into_owned();
    write_task_session(state_dir, number, &record)?;
    Ok(record)
}

pub(super) fn open_validated_session(
    record: &TaskSessionRecord,
) -> Result<Option<fs::File>, String> {
    let session_path = Path::new(&record.session_file);
    let (file, _) = match open_regular_file(session_path, true) {
        Ok(v) => v,
        Err(SafeFsError::NotFound) => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", session_path.display())),
    };
    let mut reader = BufReader::new(file);
    let mut header_line = Vec::new();
    let n = reader
        .by_ref()
        .take(MAX_SESSION_HEADER_BYTES)
        .read_until(b'\n', &mut header_line)
        .map_err(|e| format!("read session header {}: {e}", session_path.display()))?;
    if n == 0 || header_line.last() != Some(&b'\n') {
        return Err(format!(
            "invalid Pi session header in {}",
            session_path.display()
        ));
    }
    validate_header(
        &header_line,
        Path::new(&record.worktree),
        record.session_id.as_deref(),
    )?;
    reader
        .seek(SeekFrom::Start(0))
        .map_err(|e| format!("seek session {}: {e}", session_path.display()))?;
    Ok(Some(reader.into_inner()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn task_lock_path_uses_prefix_and_guards_run_collision() {
        let dir = Path::new("/repo/.git/tasks");
        assert_eq!(task_lock_path(dir, "TASKS", 42), dir.join("tasks-42.lock"));
        assert_eq!(
            task_lock_path(dir, "EXAMPLE", 1),
            dir.join("example-1.lock")
        );
        assert_eq!(task_lock_path(dir, "RUN", 1), dir.join("task-run-1.lock"));
        assert_eq!(task_lock_path(dir, "run", 9), dir.join("task-run-9.lock"));
        assert_ne!(task_lock_path(dir, "RUN", 1), run_lock_path(dir, 1));
    }

    #[test]
    fn task_lock_busy_error_formats_with_and_without_saved_checkout() {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("tasks");
        fs::create_dir(&state_dir).unwrap();

        assert_eq!(
            task_lock_busy_error(&state_dir, "EXAMPLE", 7),
            "EXAMPLE-7 already has a running agent or task operation"
        );

        let wt = "/tmp/example-7-worktree";
        write_task_session(
            &state_dir,
            7,
            &TaskSessionRecord {
                worktree: wt.to_string(),
                branch: "refs/heads/task/example-7".to_string(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            task_lock_busy_error(&state_dir, "EXAMPLE", 7),
            format!("EXAMPLE-7 already has a running agent or task operation: {wt}")
        );
    }

    #[test]
    fn sha256_and_legacy_session_pointer_vectors() {
        let hex_of =
            |data: &[u8]| -> String { sha256(data).iter().map(|b| format!("{b:02x}")).collect() };
        assert_eq!(
            hex_of(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex_of(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex_of(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );

        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        fs::create_dir_all(state_dir.join("sessions")).unwrap();

        // Legacy session pointer hash vectors (ASCII, BMP non-ASCII, non-BMP surrogate pair, HTML chars).
        for (wt, n, want_hex) in [
            (
                "/tmp/wt",
                1,
                "d9d788d5118c1d9dfb08a9380de2a2babf2f58c211148b9c20ca64aad0c32736",
            ),
            (
                "/tmp/café",
                2,
                "b2b0effb413cae11800fb77ccd102345f690231bda06ac018c4e416267f64e7a",
            ),
            (
                "/tmp/😀",
                3,
                "436c2b320cb9c01d8c0eea6bcb327f58b42b5e74360f84d0d9327d96632e6129",
            ),
            (
                "/tmp/a\"b\\c<>&",
                4,
                "33f6d87ade74f6c9eff7eabd6d5155ac9028df53abed65bc666200c813da1c50",
            ),
        ] {
            let p = legacy_session_launch_path(&state_dir, wt, n);
            assert_eq!(
                p.file_name().unwrap().to_str().unwrap(),
                format!("session-{want_hex}.launch")
            );
        }

        // Absent file returns Ok(None).
        assert_eq!(legacy_session(&state_dir, "/tmp/wt", 1).unwrap(), None);

        // Valid pointer inside <state_dir>/sessions/ succeeds.
        let launch_path = legacy_session_launch_path(&state_dir, "/tmp/wt", 1);
        let valid_target = state_dir.join("sessions").join("old-session.jsonl");
        fs::write(&launch_path, format!("{}\n", valid_target.display())).unwrap();
        assert_eq!(
            legacy_session(&state_dir, "/tmp/wt", 1).unwrap().as_deref(),
            Some(valid_target.to_str().unwrap())
        );

        // Relative path, outside sessions/, traversal, and trailing slash are rejected.
        for bad in [
            "sessions/old.jsonl",
            "/tmp/elsewhere/old.jsonl",
            &format!("{}/sessions/../evil.jsonl", state_dir.display()),
            &format!("{}/sessions/", state_dir.display()),
        ] {
            fs::write(&launch_path, bad).unwrap();
            let err = legacy_session(&state_dir, "/tmp/wt", 1).unwrap_err();
            assert_eq!(err, "invalid saved task session path", "bad={bad:?}");
        }
    }

    #[test]
    fn prepare_pi_session_creates_0700_leaf_dir_and_0600_session_file() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let tmp = TempDir::new().unwrap();
        let scope = tmp.path().join("repo");
        let wt = tmp.path().join("wt-1");
        fs::create_dir_all(&scope).unwrap();
        fs::create_dir_all(&wt).unwrap();

        // 1. Fresh home where ancestor directories do not exist yet.
        let fresh_home = tmp.path().join("fresh-home");
        fs::create_dir_all(&fresh_home).unwrap();
        let state_fresh = tmp.path().join("state-fresh");
        let rec1 = prepare_pi_session(
            &state_fresh,
            &scope,
            &wt,
            "refs/heads/task/t-1",
            1,
            Some(&fresh_home),
            Default::default(),
        )
        .unwrap();
        let session_path1 = Path::new(&rec1.session_file);
        let leaf_dir1 = session_path1.parent().unwrap();
        assert_eq!(
            fs::symlink_metadata(leaf_dir1)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::symlink_metadata(session_path1)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        // 2. Existing 0o755 parent `sessions/` directory: leaf `dev.wincent.tasks`
        //    is still created 0o700 and the new session file is 0o600.
        let existing_home = tmp.path().join("existing-home");
        let sessions_parent = existing_home.join(".pi").join("agent").join("sessions");
        fs::create_dir_all(&sessions_parent).unwrap();
        fs::set_permissions(&sessions_parent, fs::Permissions::from_mode(0o755)).unwrap();
        let state_existing = tmp.path().join("state-existing");
        let rec2 = prepare_pi_session(
            &state_existing,
            &scope,
            &wt,
            "refs/heads/task/t-2",
            2,
            Some(&existing_home),
            Default::default(),
        )
        .unwrap();
        let session_path2 = Path::new(&rec2.session_file);
        let leaf_dir2 = session_path2.parent().unwrap();
        assert_eq!(
            fs::symlink_metadata(leaf_dir2)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::symlink_metadata(session_path2)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        // 3. Symlinked leaf `sessions_dir` (to an existing dir or dangling) is rejected.
        for (name, create_target) in [("sym-dir", true), ("sym-dangling", false)] {
            let sym_home = tmp.path().join(name);
            let sym_parent = sym_home.join(".pi").join("agent").join("sessions");
            fs::create_dir_all(&sym_parent).unwrap();
            let target = tmp.path().join(format!("{name}-target"));
            if create_target {
                fs::create_dir(&target).unwrap();
            }
            symlink(&target, sym_parent.join("dev.wincent.tasks")).unwrap();
            let state_sym = tmp.path().join(format!("state-{name}"));
            let err = prepare_pi_session(
                &state_sym,
                &scope,
                &wt,
                "refs/heads/task/t-3",
                3,
                Some(&sym_home),
                Default::default(),
            )
            .unwrap_err();
            assert!(
                err.contains("session directory is not a real directory"),
                "{name}: expected real-dir error, got: {err}"
            );
        }
    }

    #[test]
    fn prepare_pi_session_uses_pi_dir_valid_v3_header_and_reuses_on_resume() {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        let wt = tmp.path().join("wt-3");
        let sess_home = tmp.path().join("pi-home");
        let state_dir = tmp.path().join("state");
        fs::create_dir_all(&repo_dir).unwrap();
        fs::create_dir_all(&wt).unwrap();
        fs::create_dir_all(&sess_home).unwrap();

        let rec1 = prepare_pi_session(
            &state_dir,
            &repo_dir,
            &wt,
            "refs/heads/task/fix-3",
            3,
            Some(&sess_home),
            Default::default(),
        )
        .unwrap();
        assert!(
            rec1.session_file.contains("sessions/dev.wincent.tasks/"),
            "expected Pi session dir, got: {}",
            rec1.session_file
        );
        let header_line = fs::read_to_string(&rec1.session_file).unwrap();
        crate::tail::validate_header(header_line.as_bytes(), &wt, rec1.session_id.as_deref())
            .unwrap();

        let rec2 = prepare_pi_session(
            &state_dir,
            &repo_dir,
            &wt,
            "refs/heads/task/fix-3",
            3,
            Some(&sess_home),
            Default::default(),
        )
        .unwrap();
        assert_eq!(rec1.session_file, rec2.session_file);
        assert_eq!(rec1.session_id, rec2.session_id);
    }

    #[test]
    fn pi_sessions_dir_resolves_explicit_override_without_reading_host_env() {
        let scope = Path::new("/repo/container");
        let home = Path::new("/users/tester");

        let under_agent = |home, agent_dir| {
            pi_sessions_dir(
                scope,
                home,
                PiSessionDirs {
                    agent_dir,
                    session_dir: None,
                },
            )
        };
        assert_eq!(
            under_agent(Some(home), None).unwrap(),
            home.join(".pi/agent/sessions/dev.wincent.tasks")
        );
        assert_eq!(
            under_agent(Some(home), Some(Path::new(""))).unwrap(),
            home.join(".pi/agent/sessions/dev.wincent.tasks")
        );
        assert_eq!(
            under_agent(Some(home), Some(Path::new("~"))).unwrap(),
            home.join("sessions/dev.wincent.tasks")
        );
        assert_eq!(
            under_agent(Some(home), Some(Path::new("~/"))).unwrap(),
            home.join("sessions/dev.wincent.tasks")
        );
        assert_eq!(
            under_agent(Some(home), Some(Path::new("~/custom-pi"))).unwrap(),
            home.join("custom-pi/sessions/dev.wincent.tasks")
        );
        assert_eq!(
            under_agent(None, Some(Path::new("/abs/pi"))).unwrap(),
            PathBuf::from("/abs/pi/sessions/dev.wincent.tasks")
        );
        assert_eq!(
            under_agent(None, Some(Path::new("rel/pi"))).unwrap(),
            scope.join("rel/pi/sessions/dev.wincent.tasks")
        );
        assert_eq!(
            under_agent(Some(home), Some(Path::new("~other"))).unwrap(),
            scope.join("~other/sessions/dev.wincent.tasks")
        );
        assert_eq!(
            under_agent(Some(home), Some(Path::new("./~"))).unwrap(),
            scope.join("./~/sessions/dev.wincent.tasks")
        );
        for missing_home_case in [None, Some(Path::new("~")), Some(Path::new("~/sub"))] {
            let err = under_agent(None, missing_home_case).unwrap_err();
            assert_eq!(err, "locate Pi session store: HOME is unset");
        }
    }

    #[test]
    fn pi_session_dir_takes_precedence_over_agent_dir() {
        let scope = Path::new("/repo/container");
        let home = Path::new("/users/tester");
        for (root, expected) in [
            ("/other/sessions", PathBuf::from("/other/sessions")),
            ("~/sandbox-sessions", home.join("sandbox-sessions")),
            ("sandbox-sessions", scope.join("sandbox-sessions")),
            ("", home.join("agent/sessions")),
        ] {
            let dirs = PiSessionDirs {
                agent_dir: Some(Path::new("~/agent")),
                session_dir: Some(Path::new(root)),
            };
            assert_eq!(
                pi_sessions_dir(scope, Some(home), dirs).unwrap(),
                expected.join("dev.wincent.tasks"),
            );
        }
    }
}
