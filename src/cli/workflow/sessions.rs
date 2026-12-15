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

use super::paths::PathFormatter;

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
fn task_lock_busy_error(
    state_dir: &Path,
    prefix: &str,
    number: usize,
    paths: &PathFormatter,
) -> String {
    let id = format_id(prefix, number);
    if let Ok(Some(saved)) = read_task_session(state_dir, number) {
        if !saved.worktree.is_empty() {
            return format!(
                "{id} already has a running agent or task operation: {}",
                paths.format(&saved.worktree)
            );
        }
    }
    format!("{id} already has a running agent or task operation")
}

/// Probe whether the task lock for `(prefix, number)` is currently held
/// without acquiring or creating the lock file.
pub fn check_task_unlocked(
    state_dir: &Path,
    prefix: &str,
    number: usize,
    paths: &PathFormatter,
) -> Result<(), String> {
    if !validate_existing_state_dir(state_dir)? {
        return Ok(());
    }
    let path = task_lock_path(state_dir, prefix, number);
    let held = probe_lock_held(&path).map_err(|e| e.to_string())?;
    if held {
        return Err(task_lock_busy_error(state_dir, prefix, number, paths));
    }
    Ok(())
}

/// Acquire the exclusive task operation lock for `(prefix, number)`, formatting
/// contention with `task_lock_busy_error`.
pub fn acquire_task_lock(
    state_dir: &Path,
    prefix: &str,
    number: usize,
    paths: &PathFormatter,
) -> Result<StateLock, String> {
    let path = task_lock_path(state_dir, prefix, number);
    StateLock::try_exclusive(&path).map_err(|e| match e {
        LockError::Busy => task_lock_busy_error(state_dir, prefix, number, paths),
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

fn require_home(home: Option<&Path>) -> Result<&Path, String> {
    home.filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| "locate Pi session store: HOME is unset".to_string())
}

fn resolve_pi_directory(scope: &Path, home: Option<&Path>, raw: &Path) -> Result<PathBuf, String> {
    let expanded = if let Ok(rest) = raw.strip_prefix("~") {
        require_home(home)?.join(rest)
    } else {
        raw.to_path_buf()
    };
    Ok(lexically_clean(&scope.join(expanded)))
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
            None => lexically_clean(&scope.join(require_home(home)?).join(".pi/agent")),
        };
        lexically_clean(&agent_dir.join("sessions"))
    };
    Ok(lexically_clean(&root.join("dev.wincent.tasks")))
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
    let legacy_dir = lexically_clean(&state_dir.join("sessions"));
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
    let has_saved_transcript = prior
        .as_ref()
        .is_some_and(|saved| !saved.session_file.is_empty());
    if let Some(prior) = prior {
        if prior.elapsed_ms.is_some() {
            record.set_elapsed_duration(prior.elapsed_duration());
        }
        // Check the saved path before opening it. A sandboxed launch and an
        // unsandboxed launch may share a checkout, but not its transcript.
        if !prior.session_file.is_empty() && !prior.session_file.ends_with('/') {
            let prior_path = lexically_clean(Path::new(&prior.session_file));
            if prior_path.parent().is_some_and(|parent| {
                parent == sessions_dir || (allow_legacy && parent == legacy_dir)
            }) {
                crashed_start = parse_rfc3339_system_time(&prior.started_at);
                record.session_file = prior_path.to_string_lossy().into_owned();
                record.session_id = prior.session_id;
            }
        }
    }

    if allow_legacy && !has_saved_transcript {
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
        let default_paths = PathFormatter::default();

        assert_eq!(
            task_lock_busy_error(&state_dir, "EXAMPLE", 7, &default_paths),
            "EXAMPLE-7 already has a running agent or task operation"
        );

        let wt = "/Users/alice/code/project/.agent-worktrees/example-7";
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
            task_lock_busy_error(&state_dir, "EXAMPLE", 7, &default_paths),
            format!("EXAMPLE-7 already has a running agent or task operation: {wt}")
        );

        let repo_paths = PathFormatter::new(
            Some(Path::new("/Users/alice/code/project")),
            Some(Path::new("/Users/alice")),
        );
        assert_eq!(
            task_lock_busy_error(&state_dir, "EXAMPLE", 7, &repo_paths),
            "EXAMPLE-7 already has a running agent or task operation: .agent-worktrees/example-7"
        );

        let sub_paths = PathFormatter::new(
            Some(Path::new("/Users/alice/code/project/sub")),
            Some(Path::new("/Users/alice")),
        );
        assert_eq!(
            task_lock_busy_error(&state_dir, "EXAMPLE", 7, &sub_paths),
            "EXAMPLE-7 already has a running agent or task operation: ~/code/project/.agent-worktrees/example-7"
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
            under_agent(Some(home), Some(Path::new("./~")))
                .unwrap()
                .to_str()
                .unwrap(),
            "/repo/container/~/sessions/dev.wincent.tasks"
        );
        for missing_home_case in [None, Some(Path::new("~")), Some(Path::new("~/sub"))] {
            let err = under_agent(None, missing_home_case).unwrap_err();
            assert_eq!(err, "locate Pi session store: HOME is unset");
            let err_empty = under_agent(Some(Path::new("")), missing_home_case).unwrap_err();
            assert_eq!(err_empty, "locate Pi session store: HOME is unset");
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

    #[test]
    fn pi_sessions_dir_lexically_normalizes_parent_and_dot_segments() {
        let scope = Path::new("/repo/container");
        let home = Path::new("/users/tester");

        for (dirs, home_opt, expected) in [
            (
                PiSessionDirs {
                    agent_dir: None,
                    session_dir: Some(Path::new("/stores/link/../real-store//./")),
                },
                Some(home),
                "/stores/real-store/dev.wincent.tasks",
            ),
            (
                PiSessionDirs {
                    agent_dir: None,
                    session_dir: Some(Path::new("~/link/../sandbox-store")),
                },
                Some(home),
                "/users/tester/sandbox-store/dev.wincent.tasks",
            ),
            (
                PiSessionDirs {
                    agent_dir: None,
                    session_dir: Some(Path::new("~/../shared-store")),
                },
                Some(home),
                "/users/shared-store/dev.wincent.tasks",
            ),
            (
                PiSessionDirs {
                    agent_dir: None,
                    session_dir: Some(Path::new("link/../rel-store/./")),
                },
                Some(home),
                "/repo/container/rel-store/dev.wincent.tasks",
            ),
            (
                PiSessionDirs {
                    agent_dir: None,
                    session_dir: Some(Path::new("../sibling-store")),
                },
                Some(home),
                "/repo/sibling-store/dev.wincent.tasks",
            ),
            (
                PiSessionDirs {
                    agent_dir: Some(Path::new("/agents/link/../custom-agent/..")),
                    session_dir: None,
                },
                Some(home),
                "/agents/sessions/dev.wincent.tasks",
            ),
            (
                PiSessionDirs {
                    agent_dir: Some(Path::new("./~/link/../agent")),
                    session_dir: None,
                },
                Some(home),
                "/repo/container/~/agent/sessions/dev.wincent.tasks",
            ),
            (
                PiSessionDirs::default(),
                Some(Path::new("/users/link/../tester")),
                "/users/tester/.pi/agent/sessions/dev.wincent.tasks",
            ),
            (
                PiSessionDirs::default(),
                Some(Path::new("rel/home")),
                "/repo/container/rel/home/.pi/agent/sessions/dev.wincent.tasks",
            ),
        ] {
            let resolved = pi_sessions_dir(scope, home_opt, dirs).unwrap();
            assert_eq!(
                resolved.to_str().unwrap(),
                expected,
                "dirs={dirs:?} home={home_opt:?}"
            );
        }
    }

    #[test]
    fn prepare_pi_session_normalizes_symlink_parent_path_before_writing_header() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        let scope = tmp.path().join("repo");
        let wt = tmp.path().join("wt-norm");
        let state_dir = tmp.path().join("state");
        let elsewhere_nested = tmp.path().join("elsewhere/nested");
        fs::create_dir_all(&scope).unwrap();
        fs::create_dir_all(&wt).unwrap();
        fs::create_dir_all(&elsewhere_nested).unwrap();

        let link = tmp.path().join("link");
        symlink(&elsewhere_nested, &link).unwrap();

        let raw_store = link.join("..").join("real-store");
        let lexical_store = tmp.path().join("real-store");
        let symlink_sibling_store = tmp.path().join("elsewhere/real-store");

        let rec1 = prepare_pi_session(
            &state_dir,
            &scope,
            &wt,
            "refs/heads/task/t-1",
            1,
            Some(tmp.path()),
            PiSessionDirs {
                agent_dir: None,
                session_dir: Some(&raw_store),
            },
        )
        .unwrap();

        let expected_dir = lexically_clean(&lexical_store.join("dev.wincent.tasks"));
        assert_eq!(
            Path::new(&rec1.session_file).parent(),
            Some(expected_dir.as_path()),
            "expected lexically resolved session dir, got: {}",
            rec1.session_file
        );
        assert!(
            !rec1.session_file.contains(".."),
            "session_file must be normalized: {}",
            rec1.session_file
        );
        assert!(
            !symlink_sibling_store.exists(),
            "symlink-traversed sibling store must never be created: {}",
            symlink_sibling_store.display()
        );

        let canonical_wt = fs::canonicalize(&wt).unwrap();
        let header = fs::read_to_string(&rec1.session_file).unwrap();
        crate::tail::validate_header(header.as_bytes(), &canonical_wt, rec1.session_id.as_deref())
            .unwrap();

        // Resuming with both the raw symlink+.. path and the already-clean path reuses the session.
        for candidate in [&raw_store, &lexical_store] {
            let resumed = prepare_pi_session(
                &state_dir,
                &scope,
                &wt,
                "refs/heads/task/t-1",
                1,
                Some(tmp.path()),
                PiSessionDirs {
                    agent_dir: None,
                    session_dir: Some(candidate),
                },
            )
            .unwrap();
            assert_eq!(resumed.session_file, rec1.session_file);
            assert_eq!(resumed.session_id, rec1.session_id);
        }

        // An unnormalized saved claim path within the same store is normalized on resume.
        let mut unnormalized = read_task_session(&state_dir, 1).unwrap().unwrap();
        let file_name = Path::new(&rec1.session_file)
            .file_name()
            .unwrap()
            .to_str()
            .unwrap();
        unnormalized.session_file =
            format!("{}/dev.wincent.tasks/./{file_name}", raw_store.display());
        write_task_session(&state_dir, 1, &unnormalized).unwrap();
        let resumed = prepare_pi_session(
            &state_dir,
            &scope,
            &wt,
            "refs/heads/task/t-1",
            1,
            Some(tmp.path()),
            PiSessionDirs {
                agent_dir: None,
                session_dir: Some(&lexical_store),
            },
        )
        .unwrap();
        assert_eq!(resumed.session_file, rec1.session_file);
        assert_eq!(resumed.session_id, rec1.session_id);
    }

    fn write_valid_legacy_session(state_dir: &Path, wt: &Path, number: usize) -> PathBuf {
        let canonical_wt = fs::canonicalize(wt).unwrap();
        let wt_str = canonical_wt.to_string_lossy().into_owned();
        let legacy_dir = state_dir.join("sessions");
        fs::create_dir_all(&legacy_dir).unwrap();
        let legacy_file = legacy_dir.join(format!("legacy-{number}.jsonl"));
        let header = serde_json::json!({
            "type": "session",
            "version": 3,
            "id": format!("legacy-{number}"),
            "cwd": wt_str,
            "timestamp": "2026-01-01T00:00:00.000000000Z",
        });
        fs::write(&legacy_file, format!("{header}\n")).unwrap();
        let launch_path = legacy_session_launch_path(state_dir, &wt_str, number);
        fs::write(&launch_path, format!("{}\n", legacy_file.display())).unwrap();
        legacy_file
    }

    #[test]
    fn prepare_pi_session_store_switch_does_not_revive_legacy_pointer() {
        let tmp = TempDir::new().unwrap();
        let scope = tmp.path().join("repo");
        let wt = tmp.path().join("wt-switch");
        let home = tmp.path().join("home");
        let state_dir = tmp.path().join("state");
        let isolated = tmp.path().join("isolated-store");
        fs::create_dir_all(&scope).unwrap();
        fs::create_dir_all(&wt).unwrap();
        fs::create_dir_all(&home).unwrap();

        let legacy_file = write_valid_legacy_session(&state_dir, &wt, 1);
        let legacy_before = fs::read_to_string(&legacy_file).unwrap();

        // Start in an isolated store.
        let rec_iso = prepare_pi_session(
            &state_dir,
            &scope,
            &wt,
            "refs/heads/task/t-1",
            1,
            Some(&home),
            PiSessionDirs {
                agent_dir: None,
                session_dir: Some(&isolated),
            },
        )
        .unwrap();
        assert!(rec_iso.session_file.starts_with(isolated.to_str().unwrap()));

        // Poison the isolated transcript so opening it during switch-back would fail.
        fs::write(&rec_iso.session_file, "corrupt isolated transcript\n").unwrap();

        // Switch back to the default store while the valid legacy pointer still exists.
        let rec_default = prepare_pi_session(
            &state_dir,
            &scope,
            &wt,
            "refs/heads/task/t-1",
            1,
            Some(&home),
            PiSessionDirs::default(),
        )
        .unwrap();
        let default_dir = lexically_clean(&home.join(".pi/agent/sessions/dev.wincent.tasks"));
        assert_eq!(rec_default.worktree, rec_iso.worktree);
        assert_ne!(rec_default.session_id, rec_iso.session_id);
        assert_ne!(rec_default.session_file, legacy_file.to_string_lossy());
        assert_eq!(
            Path::new(&rec_default.session_file).parent(),
            Some(default_dir.as_path()),
            "expected fresh default-store transcript, got: {}",
            rec_default.session_file
        );
        assert_eq!(
            fs::read_to_string(&rec_iso.session_file).unwrap(),
            "corrupt isolated transcript\n"
        );
        assert_eq!(fs::read_to_string(&legacy_file).unwrap(), legacy_before);

        // Switching to another PI_CODING_AGENT_DIR must not even consult a corrupt legacy pointer.
        let canonical_wt = fs::canonicalize(&wt).unwrap();
        let launch_path =
            legacy_session_launch_path(&state_dir, &canonical_wt.to_string_lossy(), 1);
        fs::write(&launch_path, "not-an-absolute-path\n").unwrap();
        fs::write(&rec_default.session_file, "corrupt default transcript\n").unwrap();
        let other_agent = tmp.path().join("other-agent");
        let rec_other = prepare_pi_session(
            &state_dir,
            &scope,
            &wt,
            "refs/heads/task/t-1",
            1,
            Some(&home),
            PiSessionDirs {
                agent_dir: Some(&other_agent),
                session_dir: None,
            },
        )
        .unwrap();
        let other_dir = lexically_clean(&other_agent.join("sessions/dev.wincent.tasks"));
        assert_eq!(rec_other.worktree, rec_default.worktree);
        assert_eq!(
            Path::new(&rec_other.session_file).parent(),
            Some(other_dir.as_path())
        );
        assert_eq!(
            fs::read_to_string(&rec_default.session_file).unwrap(),
            "corrupt default transcript\n"
        );
    }

    #[test]
    fn prepare_pi_session_preserves_intentional_legacy_fallback_without_saved_transcript() {
        let tmp = TempDir::new().unwrap();
        let scope = tmp.path().join("repo");
        let wt1 = tmp.path().join("wt-1");
        let wt2 = tmp.path().join("wt-2");
        let wt3 = tmp.path().join("wt-3");
        let home = tmp.path().join("home");
        let state_dir = tmp.path().join("state");
        fs::create_dir_all(&scope).unwrap();
        fs::create_dir_all(&wt1).unwrap();
        fs::create_dir_all(&wt2).unwrap();
        fs::create_dir_all(&wt3).unwrap();
        fs::create_dir_all(&home).unwrap();

        // 1. No saved claim at all -> default store falls back to legacy pointer.
        let legacy1 = write_valid_legacy_session(&state_dir, &wt1, 1);
        let rec1 = prepare_pi_session(
            &state_dir,
            &scope,
            &wt1,
            "refs/heads/task/t-1",
            1,
            Some(&home),
            PiSessionDirs::default(),
        )
        .unwrap();
        assert_eq!(
            rec1.session_file,
            lexically_clean(&legacy1).to_string_lossy()
        );

        // 2. Claim exists with empty session_file (no saved transcript) -> default store falls back.
        let legacy2 = write_valid_legacy_session(&state_dir, &wt2, 2);
        let canonical_wt2 = fs::canonicalize(&wt2).unwrap();
        write_task_session(
            &state_dir,
            2,
            &TaskSessionRecord {
                worktree: canonical_wt2.to_string_lossy().into_owned(),
                branch: "refs/heads/task/t-2".to_string(),
                ..Default::default()
            },
        )
        .unwrap();
        let rec2 = prepare_pi_session(
            &state_dir,
            &scope,
            &wt2,
            "refs/heads/task/t-2",
            2,
            Some(&home),
            PiSessionDirs::default(),
        )
        .unwrap();
        assert_eq!(
            rec2.session_file,
            lexically_clean(&legacy2).to_string_lossy()
        );

        // 3. Explicit PI_CODING_AGENT_SESSION_DIR skips legacy pointer even without a saved claim.
        let legacy3 = write_valid_legacy_session(&state_dir, &wt3, 3);
        let isolated = tmp.path().join("iso");
        let rec3 = prepare_pi_session(
            &state_dir,
            &scope,
            &wt3,
            "refs/heads/task/t-3",
            3,
            Some(&home),
            PiSessionDirs {
                agent_dir: None,
                session_dir: Some(&isolated),
            },
        )
        .unwrap();
        let iso_dir = lexically_clean(&isolated.join("dev.wincent.tasks"));
        assert_ne!(rec3.session_file, legacy3.to_string_lossy());
        assert_eq!(
            Path::new(&rec3.session_file).parent(),
            Some(iso_dir.as_path())
        );
    }
}
