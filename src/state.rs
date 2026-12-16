use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::Write;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::safe_fs::FileIdentity;
use crate::sys;

#[derive(Clone, Copy)]
enum LockMode {
    Exclusive,
    Shared,
}

/// Permanent-inode `flock` lock.
/// Closing releases the flock without ever unlinking the lock file.
/// File descriptors are not inherited by subprocesses unless explicitly lent
/// via [`StateLock::lend_cloexec`] and cleared of `FD_CLOEXEC` in the target
/// child's `pre_exec` hook.
#[must_use = "dropping StateLock immediately releases the flock"]
pub struct StateLock {
    file: Option<File>,
    lent: bool,
}

#[derive(Debug)]
pub enum LockError {
    Busy,
    Io(String),
}

impl std::fmt::Display for LockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LockError::Busy => f.write_str("task operation is already running"),
            LockError::Io(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for LockError {}

fn is_non_regular_open_error(err: &std::io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::EISDIR | libc::ELOOP | libc::ENXIO | libc::EOPNOTSUPP)
    )
}

fn open_lock_file(path: &Path) -> Result<File, LockError> {
    let file = OpenOptions::new()
        .read(true)
        .mode(0o600)
        .custom_flags(libc::O_CREAT | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|err| {
            if is_non_regular_open_error(&err) {
                LockError::Io(format!(
                    "task lock is not a regular file: {}",
                    path.display()
                ))
            } else {
                LockError::Io(format!("open lock {}: {err}", path.display()))
            }
        })?;
    let meta = file.metadata().map_err(|e| LockError::Io(e.to_string()))?;
    if !meta.file_type().is_file() {
        return Err(LockError::Io(format!(
            "task lock is not a regular file: {}",
            path.display()
        )));
    }
    Ok(file)
}

fn try_flock(file: &File, path: &Path, mode: LockMode) -> Result<(), LockError> {
    if flock_nonblock(file, mode)? {
        return Err(LockError::Busy);
    }
    let actual = fs::symlink_metadata(path).map_err(|e| {
        unlock_flock(file);
        LockError::Io(e.to_string())
    })?;
    let opened = file.metadata().map_err(|e| {
        unlock_flock(file);
        LockError::Io(e.to_string())
    })?;
    if !actual.file_type().is_file()
        || FileIdentity::from_metadata(&actual) != FileIdentity::from_metadata(&opened)
    {
        unlock_flock(file);
        return Err(LockError::Io(format!(
            "task lock inode changed while waiting: {}",
            path.display()
        )));
    }
    Ok(())
}

fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

fn normalize_state_dir(dir: &Path) -> PathBuf {
    let clean: PathBuf = dir.components().collect();
    if clean.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        clean
    }
}

fn open_state_dir_fd(target: &Path) -> std::io::Result<OwnedFd> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(target)?;
    Ok(OwnedFd::from(file))
}

fn is_non_dir_open_error(err: &std::io::Error) -> bool {
    matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR))
}

fn ensure_and_open_state_dir(dir: &Path) -> Result<(PathBuf, OwnedFd), String> {
    use std::os::unix::fs::DirBuilderExt;
    let target = normalize_state_dir(dir);
    match open_state_dir_fd(&target) {
        Ok(fd) => return Ok((target, fd)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) if is_non_dir_open_error(&e) => {
            return Err("task state must be a real directory".to_string());
        }
        Err(e) => return Err(e.to_string()),
    }
    match fs::DirBuilder::new().mode(0o700).create(&target) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.to_string()),
    }
    match open_state_dir_fd(&target) {
        Ok(fd) => Ok((target, fd)),
        Err(e) if is_non_dir_open_error(&e) => {
            Err("task state must be a real directory".to_string())
        }
        Err(e) => Err(e.to_string()),
    }
}

/// Ensure a local state directory exists with mode `0o700` and is a real
/// directory (not a symlink or non-directory).
pub fn ensure_state_dir(dir: &Path) -> Result<PathBuf, String> {
    ensure_and_open_state_dir(dir).map(|(target, _)| target)
}

/// Check an existing state directory without creating it.
/// Returns `Ok(false)` when absent, `Ok(true)` when it is a real directory,
/// and `Err("task state must be a real directory")` when it is a symlink or
/// non-directory.
pub(crate) fn validate_existing_state_dir(dir: &Path) -> Result<bool, String> {
    let target = normalize_state_dir(dir);
    match fs::symlink_metadata(&target) {
        Ok(meta) => {
            if !meta.file_type().is_dir() || meta.file_type().is_symlink() {
                return Err("task state must be a real directory".to_string());
            }
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.to_string()),
    }
}

/// Brief backoff for `StateLock::try_exclusive` / `StateLock::try_shared` when
/// an initial non-blocking `flock` collides with a concurrent read-only probe
/// (`probe_lock_held`, `probe_any_lock_held`, `LockProbeCache::held`) between
/// `flock_nonblock` and `unlock_flock`.
const PROBE_RETRY_DELAYS: [Duration; 6] = [
    Duration::ZERO,
    Duration::from_millis(1),
    Duration::from_millis(2),
    Duration::from_millis(5),
    Duration::from_millis(10),
    Duration::from_millis(20),
];

fn try_flock_absorbing_probe(file: &File, path: &Path, mode: LockMode) -> Result<(), LockError> {
    match try_flock(file, path, mode) {
        Err(LockError::Busy) => {}
        other => return other,
    }
    for delay in PROBE_RETRY_DELAYS {
        if delay.is_zero() {
            std::thread::yield_now();
        } else {
            std::thread::sleep(delay);
        }
        match try_flock(file, path, mode) {
            Err(LockError::Busy) => {}
            other => return other,
        }
    }
    Err(LockError::Busy)
}

impl StateLock {
    pub fn try_exclusive(path: &Path) -> Result<Self, LockError> {
        ensure_state_dir(parent_dir(path)).map_err(LockError::Io)?;
        let file = open_lock_file(path)?;
        try_flock_absorbing_probe(&file, path, LockMode::Exclusive)?;
        Ok(Self {
            file: Some(file),
            lent: false,
        })
    }

    pub fn try_shared(path: &Path) -> Result<Self, LockError> {
        ensure_state_dir(parent_dir(path)).map_err(LockError::Io)?;
        let file = open_lock_file(path)?;
        try_flock_absorbing_probe(&file, path, LockMode::Shared)?;
        Ok(Self {
            file: Some(file),
            lent: false,
        })
    }

    pub fn acquire_with_timeout(path: &Path, timeout: Duration) -> Result<Self, LockError> {
        ensure_state_dir(parent_dir(path)).map_err(LockError::Io)?;
        let file = open_lock_file(path)?;
        let deadline = Instant::now() + timeout;
        loop {
            match try_flock(&file, path, LockMode::Exclusive) {
                Ok(()) => {
                    return Ok(Self {
                        file: Some(file),
                        lent: false,
                    });
                }
                Err(LockError::Busy) => {
                    if Instant::now() >= deadline {
                        return Err(LockError::Busy);
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Duplicate the open-file description with `O_CLOEXEC` set in the parent,
    /// so unrelated concurrent
    /// `spawn()` calls in the same process never inherit the descriptor. Callers
    /// clear `FD_CLOEXEC` only in the intended child's `pre_exec` hook. Once
    /// lent, dropping `StateLock` closes only this descriptor without calling
    /// `LOCK_UN`, so any child or descendant holding the inherited descriptor
    /// keeps the lock held until the last descriptor closes.
    pub(crate) fn lend_cloexec(&mut self) -> Result<File, LockError> {
        let Some(ref file) = self.file else {
            return Err(LockError::Io("task operation lock is closed".to_string()));
        };
        let dup = file
            .try_clone()
            .map_err(|err| LockError::Io(err.to_string()))?;
        self.lent = true;
        Ok(dup)
    }

    /// Explicitly unlock before closing even if [`StateLock::lend_cloexec`] was
    /// called. Call only after any child that received a lent descriptor has
    /// exited.
    pub(crate) fn release(&mut self) {
        self.close_inner(true);
    }

    fn close_inner(&mut self, force_unlock: bool) {
        if let Some(file) = self.file.take() {
            if force_unlock || !self.lent {
                // Explicitly unlock before closing so a concurrent fork() in
                // another thread cannot keep the flock alive until its execve()
                // closes the inherited O_CLOEXEC descriptor.
                unlock_flock(&file);
            }
            drop(file);
        }
    }
}

impl Drop for StateLock {
    fn drop(&mut self) {
        self.close_inner(false);
    }
}

fn unlock_flock(file: &File) {
    loop {
        match file.unlock() {
            Ok(()) => break,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

fn probe_lock_mode(path: &Path, mode: LockMode) -> Result<bool, LockError> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(false);
        }
        Err(err) if is_non_regular_open_error(&err) => {
            return Err(LockError::Io(format!(
                "lock probe requires a regular file: {}",
                path.display()
            )));
        }
        Err(err) => {
            return Err(LockError::Io(format!(
                "probe lock {}: {err}",
                path.display()
            )));
        }
    };
    let meta = file.metadata().map_err(|e| LockError::Io(e.to_string()))?;
    if !meta.file_type().is_file() {
        return Err(LockError::Io(format!(
            "lock probe requires a regular file: {}",
            path.display()
        )));
    }
    let held = flock_nonblock(&file, mode)?;
    if !held {
        unlock_flock(&file);
    }
    let actual = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(LockError::Io(e.to_string())),
    };
    if !actual.file_type().is_file()
        || FileIdentity::from_metadata(&actual) != FileIdentity::from_metadata(&meta)
    {
        return Err(LockError::Io(format!(
            "lock identity changed during probe: {}",
            path.display()
        )));
    }
    Ok(held)
}

/// Probe read-only whether an exclusive lock is held on `path` without creating
/// the lock file or parent directory.
pub fn probe_lock_held(path: &Path) -> Result<bool, LockError> {
    probe_lock_mode(path, LockMode::Shared)
}

/// Probe read-only whether any shared or exclusive lock is held on `path`
/// without creating the lock file or parent directory.
pub fn probe_any_lock_held(path: &Path) -> Result<bool, LockError> {
    probe_lock_mode(path, LockMode::Exclusive)
}

const MAX_CACHED_LOCK_PROBES: usize = 128;

struct CachedLockProbe {
    file: File,
    identity: FileIdentity,
}

/// Reuses read-only descriptors for repeated non-blocking shared lock probes
/// against permanent lock inodes without creating files or holding locks
/// between calls.
#[derive(Default)]
pub struct LockProbeCache {
    entries: HashMap<PathBuf, CachedLockProbe>,
}

fn flock_nonblock(file: &File, mode: LockMode) -> Result<bool, LockError> {
    loop {
        let res = match mode {
            LockMode::Exclusive => file.try_lock(),
            LockMode::Shared => file.try_lock_shared(),
        };
        match res {
            Ok(()) => return Ok(false),
            Err(TryLockError::WouldBlock) => return Ok(true),
            Err(TryLockError::Error(err)) if err.kind() == std::io::ErrorKind::Interrupted => {
                continue;
            }
            Err(TryLockError::Error(err)) => return Err(LockError::Io(err.to_string())),
        }
    }
}

impl LockProbeCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn held(&mut self, path: &Path) -> Result<bool, LockError> {
        if let Some(entry) = self.entries.get(path) {
            let held = match flock_nonblock(&entry.file, LockMode::Shared) {
                Ok(h) => h,
                Err(e) => {
                    self.entries.remove(path);
                    return Err(e);
                }
            };
            if !held {
                unlock_flock(&entry.file);
            }
            let actual = fs::symlink_metadata(path);
            match actual {
                Ok(meta)
                    if meta.file_type().is_file()
                        && FileIdentity::from_metadata(&meta) == entry.identity =>
                {
                    return Ok(held);
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    self.entries.remove(path);
                    return Ok(false);
                }
                Err(e) => {
                    self.entries.remove(path);
                    return Err(LockError::Io(e.to_string()));
                }
                Ok(_) => {
                    self.entries.remove(path);
                }
            }
        }

        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(false);
            }
            Err(err) if is_non_regular_open_error(&err) => {
                return Err(LockError::Io(format!(
                    "lock probe requires a regular file: {}",
                    path.display()
                )));
            }
            Err(err) => {
                return Err(LockError::Io(format!(
                    "probe lock {}: {err}",
                    path.display()
                )));
            }
        };
        let meta = file.metadata().map_err(|e| LockError::Io(e.to_string()))?;
        if !meta.file_type().is_file() {
            return Err(LockError::Io(format!(
                "lock probe requires a regular file: {}",
                path.display()
            )));
        }
        let identity = FileIdentity::from_metadata(&meta);
        let held = flock_nonblock(&file, LockMode::Shared)?;
        if !held {
            unlock_flock(&file);
        }
        let actual = fs::symlink_metadata(path);
        match actual {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(LockError::Io(e.to_string())),
            Ok(actual_meta) => {
                if !actual_meta.file_type().is_file()
                    || FileIdentity::from_metadata(&actual_meta) != identity
                {
                    return Err(LockError::Io(format!(
                        "lock identity changed during probe: {}",
                        path.display()
                    )));
                }
                if self.entries.len() < MAX_CACHED_LOCK_PROBES {
                    self.entries
                        .insert(path.to_path_buf(), CachedLockProbe { file, identity });
                }
                Ok(held)
            }
        }
    }

    pub(crate) fn prune(&mut self, keep: &HashSet<PathBuf>) {
        self.entries.retain(|path, _| keep.contains(path));
    }

    pub fn close(&mut self) {
        self.entries.clear();
    }
}

/// Durable atomic write: writes temp file in target dir, `fsync`s file, renames,
/// and `fsync`s containing directory (ADR-0010).
pub fn atomic_write(path: &Path, data: &[u8]) -> Result<(), String> {
    atomic_write_inner(path, data, None, true)
}

/// Durable atomic write that applies `mode` on the open temporary file
/// descriptor before rename, avoiding post-rename path-based `chmod` races.
pub(crate) fn atomic_write_with_mode(path: &Path, data: &[u8], mode: u32) -> Result<(), String> {
    atomic_write_inner(path, data, Some(mode), true)
}

fn atomic_write_inner(
    path: &Path,
    data: &[u8],
    mode: Option<u32>,
    sync_dir: bool,
) -> Result<(), String> {
    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    let path_bytes = path.as_os_str().as_bytes();
    if path_bytes.ends_with(b"/") || path_bytes.ends_with(b"/.") {
        return Err(format!(
            "install state {}: target path must name a file",
            path.display()
        ));
    }
    let file_name = path
        .file_name()
        .ok_or_else(|| format!("install state {}: missing file name", path.display()))?;
    let c_target = CString::new(file_name.as_bytes())
        .map_err(|_| format!("install state {}: path contains NUL byte", path.display()))?;

    let dir = parent_dir(path);
    let (_target_dir, dir_fd) = ensure_and_open_state_dir(dir)?;

    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let create_mode = mode.unwrap_or(0o666);

    let mut opened = None;
    for _ in 0..64 {
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = format!(".task-{pid}-{nanos}-{seq}");
        let c_tmp = CString::new(candidate.as_bytes())
            .map_err(|_| "create temp state: temp filename contains NUL byte".to_string())?;
        match sys::openat_create_excl_nofollow(&dir_fd, &c_tmp, create_mode) {
            Ok(file) => {
                opened = Some((c_tmp, file));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("create temp state: {e}")),
        }
    }
    let (c_tmp, mut f) = opened.ok_or_else(|| {
        "create temp state: failed to allocate unique temporary filename".to_string()
    })?;
    let write_res = (|| -> Result<(), String> {
        f.write_all(data)
            .map_err(|e| format!("write temp state: {e}"))?;
        if let Some(m) = mode {
            f.set_permissions(fs::Permissions::from_mode(m))
                .map_err(|e| format!("chmod temp state: {e}"))?;
        }
        f.sync_all().map_err(|e| format!("sync temp state: {e}"))?;
        Ok(())
    })();
    drop(f);
    if let Err(e) = write_res {
        let _ = sys::unlinkat(&dir_fd, &c_tmp, false);
        return Err(e);
    }
    if let Err(e) = sys::renameat(&dir_fd, &c_tmp, &dir_fd, &c_target) {
        let _ = sys::unlinkat(&dir_fd, &c_tmp, false);
        return Err(format!("install state {}: {e}", path.display()));
    }
    if sync_dir {
        File::from(dir_fd)
            .sync_all()
            .map_err(|e| format!("sync dir {}: {e}", dir.display()))?;
    }
    Ok(())
}

/// Flush directory metadata for a real (non-symlink) directory.
pub(crate) fn sync_directory(dir: &Path) -> Result<(), String> {
    let target: PathBuf = dir.components().collect();
    let fd = open_state_dir_fd(&target)
        .map_err(|err| format!("open dir for sync {}: {err}", dir.display()))?;
    File::from(fd)
        .sync_all()
        .map_err(|e| format!("sync dir {}: {e}", dir.display()))
}

/// Batched durable writes: `fsync`s each file on install, then `fsync`s each
/// unique containing directory once (ADR-0010).
#[derive(Default)]
#[must_use = "DurableBatch records directories that must be flushed via sync_directories()"]
pub struct DurableBatch {
    dirs: Vec<PathBuf>,
    seen: HashSet<PathBuf>,
}

impl DurableBatch {
    pub fn atomic_write(&mut self, path: &Path, data: &[u8]) -> Result<(), String> {
        atomic_write_inner(path, data, None, false)?;
        self.record_directory(parent_dir(path));
        Ok(())
    }

    pub(crate) fn record_directory(&mut self, dir: &Path) {
        let target = normalize_state_dir(dir);
        if self.seen.insert(target.clone()) {
            self.dirs.push(target);
        }
    }

    pub fn sync_directories(&mut self) -> Result<(), String> {
        while !self.dirs.is_empty() {
            let dir = &self.dirs[0];
            sync_directory(dir)?;
            let done = self.dirs.remove(0);
            self.seen.remove(&done);
        }
        Ok(())
    }
}

/// Compute local state directory under `<common_dir>/tasks`.
pub fn repo_state_dir(common_dir: &Path) -> PathBuf {
    common_dir.join("tasks")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::process::Command;
    use std::sync::{Arc, Barrier};

    /// Poll briefly for an implicitly released `flock` (dropped without explicit
    /// `LOCK_UN`) so a concurrent sibling test's `fork()`->`execve()` window
    /// cannot transiently fail the check before `FD_CLOEXEC` closes its copy.
    fn wait_until_unlocked(check_held: impl Fn() -> bool, desc: &str) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while check_held() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for lock release: {desc}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn ensure_state_dir_creates_0700_dir_and_rejects_symlinks_and_files() {
        let tmp = tempfile::TempDir::new().unwrap();

        // 1. Creates a new 0700 real directory.
        let state_dir = tmp.path().join("tasks");
        assert!(!validate_existing_state_dir(&state_dir).unwrap());
        let created = ensure_state_dir(&state_dir).unwrap();
        assert_eq!(created, state_dir);
        let meta = fs::symlink_metadata(&state_dir).unwrap();
        assert!(meta.file_type().is_dir() && !meta.file_type().is_symlink());
        assert_eq!(meta.permissions().mode() & 0o777, 0o700);
        assert!(validate_existing_state_dir(&state_dir).unwrap());

        // 2. Existing real directory succeeds.
        assert_eq!(ensure_state_dir(&state_dir).unwrap(), state_dir);

        // 3. Symlink to a real directory (with and without trailing slash) fails closed.
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let sym_dir = tmp.path().join("sym-tasks");
        symlink(&outside, &sym_dir).unwrap();
        assert_eq!(
            ensure_state_dir(&sym_dir).unwrap_err(),
            "task state must be a real directory"
        );
        let sym_with_slash = PathBuf::from(format!("{}/", sym_dir.display()));
        assert_eq!(
            ensure_state_dir(&sym_with_slash).unwrap_err(),
            "task state must be a real directory"
        );
        assert_eq!(
            validate_existing_state_dir(&sym_dir).unwrap_err(),
            "task state must be a real directory"
        );

        // All lock and atomic-write primitives refuse to follow the symlinked state dir.
        let lock_in_sym = sym_dir.join("op.lock");
        assert!(matches!(
            StateLock::try_exclusive(&lock_in_sym),
            Err(LockError::Io(ref m)) if m == "task state must be a real directory"
        ));
        assert!(matches!(
            StateLock::try_shared(&lock_in_sym),
            Err(LockError::Io(ref m)) if m == "task state must be a real directory"
        ));
        assert!(matches!(
            StateLock::acquire_with_timeout(&lock_in_sym, Duration::from_millis(10)),
            Err(LockError::Io(ref m)) if m == "task state must be a real directory"
        ));
        assert_eq!(
            atomic_write(&sym_dir.join("claim-1.json"), b"{}\n").unwrap_err(),
            "task state must be a real directory"
        );
        let mut batch = DurableBatch::default();
        assert_eq!(
            batch
                .atomic_write(&sym_dir.join("claim-2.json"), b"{}\n")
                .unwrap_err(),
            "task state must be a real directory"
        );
        assert!(
            fs::read_dir(&outside).unwrap().next().is_none(),
            "symlink target directory must remain completely untouched"
        );

        // 4. Dangling symlink fails closed.
        let dangling = tmp.path().join("dangling-tasks");
        symlink(tmp.path().join("does-not-exist"), &dangling).unwrap();
        assert_eq!(
            ensure_state_dir(&dangling).unwrap_err(),
            "task state must be a real directory"
        );

        // 5. Regular file fails closed.
        let file_path = tmp.path().join("file-tasks");
        fs::write(&file_path, b"not a dir").unwrap();
        assert_eq!(
            ensure_state_dir(&file_path).unwrap_err(),
            "task state must be a real directory"
        );
        assert_eq!(
            validate_existing_state_dir(&file_path).unwrap_err(),
            "task state must be a real directory"
        );
    }

    #[test]
    fn state_lock_lend_cloexec_preserves_flock_across_parent_drop_and_is_cloexec_and_readonly() {
        let tmp = tempfile::TempDir::new().unwrap();

        // Exclusive lock lending.
        let excl_path = tmp.path().join("excl.lock");
        fs::write(&excl_path, b"keep").unwrap();
        let mut excl = StateLock::try_exclusive(&excl_path).unwrap();
        let mut lent_excl = excl.lend_cloexec().unwrap();
        assert!(
            crate::test_common::fd_has_cloexec(&lent_excl),
            "lent descriptor must have FD_CLOEXEC set in parent"
        );
        drop(excl);

        // Lent descriptor is read-only (cannot write or truncate lock file).
        assert!(lent_excl.write_all(b"mutate").is_err());
        assert!(lent_excl.set_len(0).is_err());
        assert_eq!(fs::read(&excl_path).unwrap(), b"keep");

        // Lock stays held after parent StateLock dropped.
        assert!(matches!(
            StateLock::try_exclusive(&excl_path),
            Err(LockError::Busy)
        ));
        assert!(probe_lock_held(&excl_path).unwrap());

        // Closing the lent descriptor releases the lock.
        drop(lent_excl);
        wait_until_unlocked(
            || probe_lock_held(&excl_path).unwrap(),
            "exclusive lent handle drop",
        );
        let _reacquired = StateLock::try_exclusive(&excl_path).unwrap();
        drop(_reacquired);

        // Shared lock lending.
        let shared_path = tmp.path().join("shared.lock");
        let mut shared = StateLock::try_shared(&shared_path).unwrap();
        let lent_shared = shared.lend_cloexec().unwrap();
        assert!(
            crate::test_common::fd_has_cloexec(&lent_shared),
            "lent shared descriptor must have FD_CLOEXEC set in parent"
        );
        drop(shared);

        assert!(matches!(
            StateLock::try_exclusive(&shared_path),
            Err(LockError::Busy)
        ));
        assert!(probe_any_lock_held(&shared_path).unwrap());
        let concurrent_shared = StateLock::try_shared(&shared_path).unwrap();
        drop(concurrent_shared);

        drop(lent_shared);
        wait_until_unlocked(
            || probe_any_lock_held(&shared_path).unwrap(),
            "shared lent handle drop",
        );
        let _excl_after = StateLock::try_exclusive(&shared_path).unwrap();
        drop(_excl_after);

        // Explicit release() unlocks even after lend_cloexec(), and lend_cloexec() after release() fails.
        let rel_path = tmp.path().join("release.lock");
        let mut rel = StateLock::try_exclusive(&rel_path).unwrap();
        let _still_open = rel.lend_cloexec().unwrap();
        rel.release();
        assert!(matches!(rel.lend_cloexec(), Err(LockError::Io(_))));
        let _reacquired_rel = StateLock::try_exclusive(&rel_path).unwrap();
    }

    #[test]
    fn state_lock_lend_cloexec_persists_in_child_process_after_parent_drop() {
        let tmp = tempfile::TempDir::new().unwrap();
        let lock_path = tmp.path().join("child.lock");
        let ready = tmp.path().join("ready");
        let gate = tmp.path().join("gate");

        let mut lock = StateLock::try_exclusive(&lock_path).unwrap();
        let lent = lock.lend_cloexec().unwrap();
        let mut cmd = Command::new("/bin/sh");
        cmd.current_dir(tmp.path()).args([
            "-c",
            "touch \"$1\"; while [ ! -f \"$2\" ]; do sleep 0.02; done",
            "sh",
            ready.to_str().unwrap(),
            gate.to_str().unwrap(),
        ]);
        // Spawns child with `FD_CLOEXEC` cleared on `lent` and drops parent's
        // lent duplicate immediately.
        let mut guard = crate::test_common::PidGuard::new();
        let mut child = crate::test_common::spawn_with_inherited_fd(cmd, lent).unwrap();
        guard.push(child.id() as libc::pid_t);
        // Drop parent's StateLock immediately as well.
        drop(lock);

        crate::test_common::wait_until(
            Duration::from_secs(5),
            "child holding lent lock to start",
            || ready.exists(),
        );
        assert!(
            matches!(StateLock::try_exclusive(&lock_path), Err(LockError::Busy)),
            "lock must remain busy in child after parent dropped lock"
        );
        assert!(probe_lock_held(&lock_path).unwrap());

        fs::write(&gate, b"go").unwrap();
        let status = child.wait().unwrap();
        drop(guard);
        assert!(status.success());

        wait_until_unlocked(
            || probe_lock_held(&lock_path).unwrap(),
            "lock must be released once child exits",
        );
        let _reacquired = StateLock::try_exclusive(&lock_path).unwrap();
    }

    #[test]
    fn parent_dir_normalizes_empty_parent_to_dot() {
        assert_eq!(parent_dir(Path::new("bare.txt")), Path::new("."));
        assert_eq!(parent_dir(Path::new("./bare.txt")), Path::new("."));
        assert_eq!(parent_dir(Path::new("sub/file.txt")), Path::new("sub"));
        assert_eq!(parent_dir(Path::new("/")), Path::new("."));
    }

    #[test]
    fn atomic_write_handles_concurrent_same_dir_writes() {
        let tmp = tempfile::TempDir::new().unwrap();
        let threads = 4;
        let iters = 10;
        let barrier = Arc::new(Barrier::new(threads));
        std::thread::scope(|s| {
            for t in 0..threads {
                let dir = tmp.path();
                let b = Arc::clone(&barrier);
                s.spawn(move || {
                    b.wait();
                    for i in 0..iters {
                        let p = dir.join(format!("out-{t}-{i}.txt"));
                        atomic_write(&p, format!("v-{t}-{i}").as_bytes()).unwrap();
                    }
                });
            }
        });
        for t in 0..threads {
            for i in 0..iters {
                let p = tmp.path().join(format!("out-{t}-{i}.txt"));
                assert_eq!(fs::read(&p).unwrap(), format!("v-{t}-{i}").as_bytes());
            }
        }
    }

    #[test]
    fn lock_and_sync_helpers_reject_interior_nul_paths_and_preserve_lock_mode() {
        let tmp = tempfile::TempDir::new().unwrap();
        let lock_path = tmp.path().join("op.lock");

        // Fresh lock file is created with mode <= 0o600 and observed by LockProbeCache.
        let lock = StateLock::try_exclusive(&lock_path).unwrap();
        let meta = fs::symlink_metadata(&lock_path).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(meta.permissions().mode() & 0o077, 0);

        let mut cache = LockProbeCache::new();
        assert!(cache.held(&lock_path).unwrap());
        drop(lock);
        assert!(!cache.held(&lock_path).unwrap());

        // Interior-NUL paths must fail instead of truncating at NUL.
        let nul_lock = PathBuf::from(format!("{}\0ignored", lock_path.display()));
        assert!(matches!(open_lock_file(&nul_lock), Err(LockError::Io(_))));
        assert!(matches!(probe_lock_held(&nul_lock), Err(LockError::Io(_))));
        assert!(matches!(
            probe_any_lock_held(&nul_lock),
            Err(LockError::Io(_))
        ));
        assert!(matches!(cache.held(&nul_lock), Err(LockError::Io(_))));

        let nul_dir = PathBuf::from(format!("{}\0ignored", tmp.path().display()));
        assert!(sync_directory(&nul_dir).is_err());
    }

    #[test]
    fn lock_probes_fail_closed_on_enotdir_and_return_false_on_enoent() {
        let tmp = tempfile::TempDir::new().unwrap();

        // Missing parent directory is ENOENT -> Ok(false).
        let missing_lock = tmp.path().join("missing-dir").join("merge.lock");
        assert!(!probe_lock_held(&missing_lock).unwrap());
        assert!(!probe_any_lock_held(&missing_lock).unwrap());
        let mut cache = LockProbeCache::new();
        assert!(!cache.held(&missing_lock).unwrap());

        // Regular file in place of parent directory is ENOTDIR -> fail closed.
        let file_as_dir = tmp.path().join("tasks");
        fs::write(&file_as_dir, b"not a directory\n").unwrap();
        let blocked_lock = file_as_dir.join("merge.lock");

        for err in [
            probe_lock_held(&blocked_lock).unwrap_err(),
            probe_any_lock_held(&blocked_lock).unwrap_err(),
            cache.held(&blocked_lock).unwrap_err(),
        ] {
            let msg = err.to_string().to_ascii_lowercase();
            assert!(
                msg.contains("not a directory"),
                "expected ENOTDIR fail-closed error, got: {err}"
            );
        }
    }

    #[test]
    fn state_dir_lock_timeout_non_regular_and_readonly_atomic_write_errors() {
        let tmp = tempfile::TempDir::new().unwrap();

        // Empty paths normalize to ".".
        assert_eq!(ensure_state_dir(Path::new("")).unwrap(), Path::new("."));
        assert!(validate_existing_state_dir(Path::new("")).unwrap());

        // Missing ancestor causes ensure_state_dir creation error.
        assert!(ensure_state_dir(&tmp.path().join("no-parent").join("state")).is_err());

        // Regular file parent causes ENOTDIR on both ensure_state_dir and validate_existing_state_dir.
        let reg_parent = tmp.path().join("reg-parent");
        fs::write(&reg_parent, b"file").unwrap();
        assert!(ensure_state_dir(&reg_parent.join("sub")).is_err());
        assert!(validate_existing_state_dir(&reg_parent.join("sub")).is_err());

        // open_lock_file rejects a FIFO, directory, and symlink as non-regular.
        let fifo = tmp.path().join("lock.fifo");
        crate::test_common::make_fifo(&fifo);
        let fifo_err = open_lock_file(&fifo).unwrap_err().to_string();
        assert!(fifo_err.contains("not a regular file"), "{fifo_err}");
        let dir_lock = tmp.path().join("lock.dir");
        fs::create_dir(&dir_lock).unwrap();
        let dir_err = open_lock_file(&dir_lock).unwrap_err().to_string();
        assert!(dir_err.contains("not a regular file"), "{dir_err}");
        let sym_target = tmp.path().join("lock.target");
        fs::write(&sym_target, b"").unwrap();
        let sym_lock = tmp.path().join("lock.sym");
        std::os::unix::fs::symlink(&sym_target, &sym_lock).unwrap();
        let sym_err = open_lock_file(&sym_lock).unwrap_err().to_string();
        assert!(sym_err.contains("not a regular file"), "{sym_err}");
        let probe_sym_err = probe_lock_held(&sym_lock).unwrap_err().to_string();
        assert!(
            probe_sym_err.contains("lock probe requires a regular file"),
            "{probe_sym_err}"
        );

        // acquire_with_timeout expiring with LockError::Busy.
        let lock_path = tmp.path().join("busy.lock");
        let held = StateLock::try_exclusive(&lock_path).unwrap();
        assert!(matches!(
            StateLock::acquire_with_timeout(&lock_path, Duration::from_millis(25)),
            Err(LockError::Busy)
        ));
        drop(held);

        // atomic_write under read-only directory reports temp file creation failure.
        if !crate::test_common::skip_if_root(
            "read-only atomic_write check in state_dir_lock_timeout_non_regular_and_readonly_atomic_write_errors",
        ) {
            let mut perms = crate::test_common::PermissionsGuard::new();
            let ro_dir = tmp.path().join("ro");
            fs::create_dir(&ro_dir).unwrap();
            perms.set_mode(&ro_dir, 0o500, 0o700);
            let err = atomic_write(&ro_dir.join("out.json"), b"{}").unwrap_err();
            perms.restore_now(&ro_dir);
            assert!(err.contains("create temp state:"), "{err}");
        }
    }

    #[test]
    fn lock_probe_cache_handles_deletion_replacement_non_regular_and_cap() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut cache = LockProbeCache::new();

        // 1. Non-regular file (FIFO / dir) rejected on cache miss.
        let fifo = tmp.path().join("probe.fifo");
        crate::test_common::make_fifo(&fifo);
        let err = cache.held(&fifo).unwrap_err().to_string();
        assert!(err.contains("lock probe requires a regular file"), "{err}");

        let dir = tmp.path().join("probe.dir");
        fs::create_dir(&dir).unwrap();
        let err = cache.held(&dir).unwrap_err().to_string();
        assert!(err.contains("lock probe requires a regular file"), "{err}");

        // 2. Cached entry whose file is deleted returns Ok(false) and evicts entry.
        let p = tmp.path().join("evict.lock");
        fs::write(&p, b"").unwrap();
        assert!(!cache.held(&p).unwrap());
        assert!(cache.entries.contains_key(&p));
        fs::remove_file(&p).unwrap();
        assert!(!cache.held(&p).unwrap());
        assert!(!cache.entries.contains_key(&p));

        // 3. Cached entry replaced with a new inode evicts stale fd and probes the new inode.
        fs::write(&p, b"").unwrap();
        assert!(!cache.held(&p).unwrap());
        fs::remove_file(&p).unwrap();
        let new_lock = StateLock::try_exclusive(&p).unwrap();
        assert!(cache.held(&p).unwrap());
        drop(new_lock);
        assert!(!cache.held(&p).unwrap());

        // 4. Cached entry whose parent turns into a regular file returns ENOTDIR and evicts entry.
        let sub = tmp.path().join("sub");
        fs::create_dir(&sub).unwrap();
        let sub_lock = sub.join("x.lock");
        fs::write(&sub_lock, b"").unwrap();
        assert!(!cache.held(&sub_lock).unwrap());
        fs::remove_dir_all(&sub).unwrap();
        fs::write(&sub, b"now a file").unwrap();
        assert!(matches!(cache.held(&sub_lock), Err(LockError::Io(_))));
        assert!(!cache.entries.contains_key(&sub_lock));

        // 5. Cache size is bounded by MAX_CACHED_LOCK_PROBES.
        cache.close();
        for i in 0..(MAX_CACHED_LOCK_PROBES + 4) {
            let lp = tmp.path().join(format!("cap-{i}.lock"));
            fs::write(&lp, b"").unwrap();
            assert!(!cache.held(&lp).unwrap());
        }
        assert_eq!(cache.entries.len(), MAX_CACHED_LOCK_PROBES);
    }

    #[test]
    fn atomic_write_with_mode_applies_mode_on_temp_fd_before_rename() {
        let tmp = tempfile::TempDir::new().unwrap();

        // 1. Private 0o600 file.
        let private = tmp.path().join("private.jsonl");
        atomic_write_with_mode(&private, b"{\"secret\":1}\n", 0o600).unwrap();
        assert_eq!(fs::read(&private).unwrap(), b"{\"secret\":1}\n");
        let meta = fs::symlink_metadata(&private).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);

        // 2. Executable 0o755 file, including overwriting an existing 0o644 file.
        let exec = tmp.path().join("tool.sh");
        fs::write(&exec, b"old\n").unwrap();
        fs::set_permissions(&exec, fs::Permissions::from_mode(0o644)).unwrap();
        atomic_write_with_mode(&exec, b"#!/bin/sh\n", 0o755).unwrap();
        assert_eq!(fs::read(&exec).unwrap(), b"#!/bin/sh\n");
        let exec_meta = fs::symlink_metadata(&exec).unwrap();
        assert!(exec_meta.file_type().is_file());
        assert_eq!(exec_meta.permissions().mode() & 0o777, 0o755);

        // 3. Replacing a symlink applies mode on the temp FD before rename and
        //    never follows the symlink to chmod its target.
        let outside = tmp.path().join("outside-secret");
        fs::write(&outside, b"keep-0600\n").unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o600)).unwrap();
        let link = tmp.path().join("swapped-exec");
        symlink(&outside, &link).unwrap();

        atomic_write_with_mode(&link, b"replaced\n", 0o755).unwrap();
        let link_meta = fs::symlink_metadata(&link).unwrap();
        assert!(link_meta.file_type().is_file());
        assert!(!link_meta.file_type().is_symlink());
        assert_eq!(link_meta.permissions().mode() & 0o777, 0o755);
        assert_eq!(fs::read(&link).unwrap(), b"replaced\n");

        let outside_meta = fs::symlink_metadata(&outside).unwrap();
        assert_eq!(outside_meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read(&outside).unwrap(), b"keep-0600\n");
    }

    #[test]
    fn durable_batch_and_shared_exclusive_lock_semantics() {
        let tmp = tempfile::TempDir::new().unwrap();

        let b1 = tmp.path().join("b1.txt");
        let b2 = tmp.path().join("b2.txt");
        let mut batch = DurableBatch::default();
        batch.atomic_write(&b1, b"one").unwrap();
        batch.atomic_write(&b2, b"two").unwrap();
        assert_eq!(batch.dirs.len(), 1);
        batch.sync_directories().unwrap();
        assert!(batch.dirs.is_empty());
        assert!(batch.seen.is_empty());
        assert_eq!(fs::read(&b1).unwrap(), b"one");
        assert_eq!(fs::read(&b2).unwrap(), b"two");

        // record_directory deduplicates and sync_directories resumes after a
        // partial failure without losing remaining directories.
        let missing_dir = tmp.path().join("retry-later");
        let ok_dir = tmp.path().join("after-missing");
        fs::create_dir(&ok_dir).unwrap();
        batch.record_directory(tmp.path());
        batch.record_directory(&missing_dir);
        batch.record_directory(&ok_dir);
        batch.record_directory(&ok_dir.join("."));
        assert_eq!(batch.dirs.len(), 3);
        assert!(batch.sync_directories().is_err());
        assert_eq!(batch.dirs, vec![missing_dir.clone(), ok_dir.clone()]);
        fs::create_dir(&missing_dir).unwrap();
        batch.sync_directories().unwrap();
        assert!(batch.dirs.is_empty());
        assert!(batch.seen.is_empty());

        let lp = tmp.path().join("shared.lock");
        let s1 = StateLock::try_shared(&lp).unwrap();
        let s2 = StateLock::try_shared(&lp).unwrap();
        assert!(StateLock::try_exclusive(&lp).is_err());
        drop(s1);
        drop(s2);
        assert!(StateLock::acquire_with_timeout(&lp, Duration::from_millis(50)).is_ok());
    }

    #[test]
    fn atomic_write_and_replace_anchor_on_real_dir_and_cleanup_temp_files() {
        use std::io::Read;

        let tmp = tempfile::TempDir::new().unwrap();
        let state_dir = tmp.path().join("tasks");
        let target = state_dir.join("claim-1.json");

        // 1. Auto-creates missing 0o700 state dir and writes file with no stray temp files.
        atomic_write(&target, b"{\"v\":1}\n").unwrap();
        let dir_meta = fs::symlink_metadata(&state_dir).unwrap();
        assert!(dir_meta.file_type().is_dir() && !dir_meta.file_type().is_symlink());
        assert_eq!(dir_meta.permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::read(&target).unwrap(), b"{\"v\":1}\n");

        // Pin v1's inode so atomic replacement must install a distinct inode
        // rather than truncating in place.
        let v1_id = FileIdentity::from_metadata(&fs::symlink_metadata(&target).unwrap());
        let mut pinned_v1 = File::open(&target).unwrap();

        // 2. Atomic replace swaps in a new inode and leaves only the target entry.
        atomic_write(&target, b"{\"v\":2}\n").unwrap();
        let v2_id = FileIdentity::from_metadata(&fs::symlink_metadata(&target).unwrap());
        assert_ne!(v1_id, v2_id);
        assert_eq!(fs::read(&target).unwrap(), b"{\"v\":2}\n");

        let mut old_bytes = Vec::new();
        pinned_v1.read_to_end(&mut old_bytes).unwrap();
        assert_eq!(old_bytes, b"{\"v\":1}\n");
        drop(pinned_v1);

        let entries: Vec<_> = fs::read_dir(&state_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("claim-1.json")]);

        // 3. When renameat fails (target is an existing directory), temp file is unlinked.
        let blocking_dir = state_dir.join("existing-dir");
        fs::create_dir(&blocking_dir).unwrap();
        let rename_err = atomic_write(&blocking_dir, b"nope\n").unwrap_err();
        assert!(rename_err.contains("install state"), "{rename_err}");
        let mut after_err: Vec<_> = fs::read_dir(&state_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        after_err.sort();
        assert_eq!(
            after_err,
            vec![
                std::ffi::OsString::from("claim-1.json"),
                std::ffi::OsString::from("existing-dir"),
            ]
        );

        // 4. Invalid target paths fail cleanly without creating stray temp files.
        let trailing_slash = PathBuf::from(format!("{}/", target.display()));
        assert!(atomic_write(&trailing_slash, b"x").is_err());
        assert!(atomic_write(Path::new("/"), b"x").is_err());
        assert!(atomic_write(Path::new("."), b"x").is_err());
        assert!(atomic_write(Path::new(".."), b"x").is_err());
        let nul_leaf = PathBuf::from(format!("{}\0ignored", target.display()));
        assert!(atomic_write(&nul_leaf, b"x").is_err());
        let nul_parent = PathBuf::from(format!("{}\0bad/claim.json", state_dir.display()));
        assert!(atomic_write(&nul_parent, b"x").is_err());
    }

    #[test]
    fn atomic_write_variants_reject_symlink_dangling_file_and_fifo_parents() {
        let tmp = tempfile::TempDir::new().unwrap();

        // Opened state directory FD has FD_CLOEXEC set.
        let real_dir = tmp.path().join("real");
        let (_, dir_fd) = ensure_and_open_state_dir(&real_dir).unwrap();
        let dir_file = File::from(dir_fd);
        assert!(
            crate::test_common::fd_has_cloexec(&dir_file),
            "state directory descriptor must have FD_CLOEXEC set"
        );
        drop(dir_file);

        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let sym_parent = tmp.path().join("sym-parent");
        symlink(&outside, &sym_parent).unwrap();

        let dangling_parent = tmp.path().join("dangling-parent");
        symlink(tmp.path().join("does-not-exist"), &dangling_parent).unwrap();

        let file_parent = tmp.path().join("file-parent");
        fs::write(&file_parent, b"not a dir").unwrap();

        let fifo_parent = tmp.path().join("fifo-parent");
        crate::test_common::make_fifo(&fifo_parent);

        let mut batch = DurableBatch::default();
        for parent in [&sym_parent, &dangling_parent, &file_parent, &fifo_parent] {
            let p1 = parent.join("a.json");
            let p2 = parent.join("b.json");
            let p3 = parent.join("c.json");
            assert_eq!(
                atomic_write(&p1, b"{}\n").unwrap_err(),
                "task state must be a real directory"
            );
            assert_eq!(
                atomic_write_with_mode(&p2, b"{}\n", 0o600).unwrap_err(),
                "task state must be a real directory"
            );
            assert_eq!(
                batch.atomic_write(&p3, b"{}\n").unwrap_err(),
                "task state must be a real directory"
            );
        }
        assert!(batch.dirs.is_empty());
        assert!(
            fs::read_dir(&outside).unwrap().next().is_none(),
            "symlink target directory must remain completely untouched"
        );
    }

    #[test]
    fn sync_directory_and_durable_batch_reject_symlinked_and_non_dir_targets() {
        let tmp = tempfile::TempDir::new().unwrap();

        // 1. Real directories (including trailing slash / dot) sync cleanly.
        let real_dir = tmp.path().join("real");
        fs::create_dir(&real_dir).unwrap();
        sync_directory(&real_dir).unwrap();
        sync_directory(&PathBuf::from(format!("{}/", real_dir.display()))).unwrap();
        sync_directory(&real_dir.join(".")).unwrap();

        // 2. Symlink to a real directory (with or without trailing slash / dot),
        //    dangling symlink, regular file, FIFO, and empty path fail closed.
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let sym_dir = tmp.path().join("sym-dir");
        symlink(&outside, &sym_dir).unwrap();
        let sym_with_slash = PathBuf::from(format!("{}/", sym_dir.display()));
        let sym_with_dot = sym_dir.join(".");

        let dangling = tmp.path().join("dangling");
        symlink(tmp.path().join("does-not-exist"), &dangling).unwrap();

        let regular = tmp.path().join("regular");
        fs::write(&regular, b"not a dir").unwrap();

        let fifo = tmp.path().join("fifo");
        crate::test_common::make_fifo(&fifo);

        for bad in [
            sym_dir.as_path(),
            sym_with_slash.as_path(),
            sym_with_dot.as_path(),
            dangling.as_path(),
            regular.as_path(),
            fifo.as_path(),
            Path::new(""),
        ] {
            let err = sync_directory(bad).unwrap_err();
            assert!(
                err.contains("open dir for sync"),
                "expected open dir for sync error for {}: {err}",
                bad.display()
            );
        }

        // 3. DurableBatch::sync_directories rejects a symlinked directory recorded
        //    directly via record_directory.
        let mut direct_batch = DurableBatch::default();
        direct_batch.record_directory(&sym_dir);
        let direct_err = direct_batch.sync_directories().unwrap_err();
        assert!(direct_err.contains("open dir for sync"), "{direct_err}");
        assert_eq!(direct_batch.dirs, vec![sym_dir.clone()]);

        // 4. DurableBatch::sync_directories rejects a state directory swapped to a
        //    symlink between atomic_write and sync_directories, and resumes once
        //    restored to a real directory.
        let state_dir = tmp.path().join("state");
        let backup_dir = tmp.path().join("state-backup");
        let mut swapped_batch = DurableBatch::default();
        swapped_batch
            .atomic_write(&state_dir.join("claim-1.json"), b"{\"v\":1}\n")
            .unwrap();
        fs::rename(&state_dir, &backup_dir).unwrap();
        symlink(&outside, &state_dir).unwrap();

        let swap_err = swapped_batch.sync_directories().unwrap_err();
        assert!(swap_err.contains("open dir for sync"), "{swap_err}");
        assert_eq!(swapped_batch.dirs, vec![state_dir.clone()]);

        fs::remove_file(&state_dir).unwrap();
        fs::rename(&backup_dir, &state_dir).unwrap();
        swapped_batch.sync_directories().unwrap();
        assert!(swapped_batch.dirs.is_empty());
        assert!(swapped_batch.seen.is_empty());
    }

    #[test]
    fn try_locks_absorb_concurrent_read_only_probes() {
        use std::sync::atomic::AtomicBool;

        let tmp = tempfile::TempDir::new().unwrap();
        let lock_path = tmp.path().join("probe-race.lock");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_shared = Arc::clone(&stop);
        let stop_cached = Arc::clone(&stop);
        let stop_any = Arc::clone(&stop);

        std::thread::scope(|scope| {
            let p1 = lock_path.clone();
            scope.spawn(move || {
                while !stop_shared.load(Ordering::Acquire) {
                    let _ = probe_lock_held(&p1).unwrap();
                }
            });
            let p2 = lock_path.clone();
            scope.spawn(move || {
                let mut cache = LockProbeCache::new();
                while !stop_cached.load(Ordering::Acquire) {
                    let _ = cache.held(&p2).unwrap();
                }
            });
            let p3 = lock_path.clone();
            scope.spawn(move || {
                while !stop_any.load(Ordering::Acquire) {
                    let _ = probe_any_lock_held(&p3).unwrap();
                }
            });

            for i in 0..200 {
                let guard = if i % 2 == 0 {
                    StateLock::try_exclusive(&lock_path)
                } else {
                    StateLock::try_shared(&lock_path)
                };
                if let Err(err) = guard {
                    panic!("iteration {i} spuriously failed under concurrent lock probes: {err:?}");
                }
            }
            stop.store(true, Ordering::Release);
        });
    }
}
