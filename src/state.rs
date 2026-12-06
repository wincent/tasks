use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::safe_fs::FileIdentity;

/// Permanent-inode `flock` lock matching `internal/state/lock.go`.
/// Closing releases the flock without ever unlinking the lock file.
pub struct StateLock {
    file: Option<File>,
    path: PathBuf,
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

fn open_lock_file(path: &Path) -> Result<File, LockError> {
    let bytes = path.as_os_str().as_bytes();
    let mut c_path = Vec::with_capacity(bytes.len() + 1);
    c_path.extend_from_slice(bytes);
    c_path.push(0);
    let flags =
        libc::O_CREAT | libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    let fd = unsafe { libc::open(c_path.as_ptr().cast(), flags, 0o600 as libc::c_uint) };
    if fd < 0 {
        return Err(LockError::Io(format!(
            "open lock {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        )));
    }
    let file = unsafe { File::from_raw_fd(fd) };
    let meta = file.metadata().map_err(|e| LockError::Io(e.to_string()))?;
    if !meta.file_type().is_file() {
        return Err(LockError::Io(format!(
            "task lock is not a regular file: {}",
            path.display()
        )));
    }
    Ok(file)
}

fn try_flock(file: &File, path: &Path, mode: libc::c_int) -> Result<(), LockError> {
    loop {
        let rc = unsafe { libc::flock(file.as_raw_fd(), mode | libc::LOCK_NB) };
        if rc == 0 {
            let actual = fs::symlink_metadata(path).map_err(|e| {
                unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
                LockError::Io(e.to_string())
            })?;
            let opened = file.metadata().map_err(|e| {
                unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
                LockError::Io(e.to_string())
            })?;
            if !actual.file_type().is_file()
                || FileIdentity::from_metadata(&actual) != FileIdentity::from_metadata(&opened)
            {
                unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
                return Err(LockError::Io(format!(
                    "task lock inode changed while waiting: {}",
                    path.display()
                )));
            }
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        let raw = err.raw_os_error().unwrap_or(0);
        if raw == libc::EINTR {
            continue;
        }
        if raw == libc::EWOULDBLOCK || raw == libc::EAGAIN {
            return Err(LockError::Busy);
        }
        return Err(LockError::Io(err.to_string()));
    }
}

fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

impl StateLock {
    pub fn try_exclusive(path: &Path) -> Result<Self, LockError> {
        fs::create_dir_all(parent_dir(path)).map_err(|e| LockError::Io(e.to_string()))?;
        let file = open_lock_file(path)?;
        try_flock(&file, path, libc::LOCK_EX)?;
        Ok(Self {
            file: Some(file),
            path: path.to_path_buf(),
        })
    }

    pub fn try_shared(path: &Path) -> Result<Self, LockError> {
        fs::create_dir_all(parent_dir(path)).map_err(|e| LockError::Io(e.to_string()))?;
        let file = open_lock_file(path)?;
        try_flock(&file, path, libc::LOCK_SH)?;
        Ok(Self {
            file: Some(file),
            path: path.to_path_buf(),
        })
    }

    pub fn acquire_with_timeout(path: &Path, timeout: Duration) -> Result<Self, LockError> {
        fs::create_dir_all(parent_dir(path)).map_err(|e| LockError::Io(e.to_string()))?;
        let file = open_lock_file(path)?;
        let deadline = Instant::now() + timeout;
        loop {
            match try_flock(&file, path, libc::LOCK_EX) {
                Ok(()) => {
                    return Ok(Self {
                        file: Some(file),
                        path: path.to_path_buf(),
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

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for StateLock {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
            drop(file);
        }
    }
}

fn unlock_flock(file: &File) {
    loop {
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        if rc == 0 {
            break;
        }
        if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            break;
        }
    }
}

fn probe_lock_mode(path: &Path, mode: libc::c_int) -> Result<bool, LockError> {
    let bytes = path.as_os_str().as_bytes();
    let mut c_path = Vec::with_capacity(bytes.len() + 1);
    c_path.extend_from_slice(bytes);
    c_path.push(0);
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    let fd = unsafe { libc::open(c_path.as_ptr().cast(), flags) };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::NotFound || err.raw_os_error() == Some(libc::ENOTDIR) {
            return Ok(false);
        }
        return Err(LockError::Io(format!(
            "probe lock {}: {err}",
            path.display()
        )));
    }
    let file = unsafe { File::from_raw_fd(fd) };
    let meta = file.metadata().map_err(|e| LockError::Io(e.to_string()))?;
    if !meta.file_type().is_file() {
        return Err(LockError::Io(format!(
            "lock probe requires a regular file: {}",
            path.display()
        )));
    }
    let held = loop {
        let rc = unsafe { libc::flock(file.as_raw_fd(), mode | libc::LOCK_NB) };
        if rc == 0 {
            break false;
        }
        let err = std::io::Error::last_os_error();
        let raw = err.raw_os_error().unwrap_or(0);
        if raw == libc::EINTR {
            continue;
        }
        if raw == libc::EWOULDBLOCK || raw == libc::EAGAIN {
            break true;
        }
        return Err(LockError::Io(err.to_string()));
    };
    let actual = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if !held {
                unlock_flock(&file);
            }
            return Ok(false);
        }
        Err(e) => {
            if !held {
                unlock_flock(&file);
            }
            return Err(LockError::Io(e.to_string()));
        }
    };
    if !actual.file_type().is_file()
        || FileIdentity::from_metadata(&actual) != FileIdentity::from_metadata(&meta)
    {
        if !held {
            unlock_flock(&file);
        }
        return Err(LockError::Io(format!(
            "lock identity changed during probe: {}",
            path.display()
        )));
    }
    if !held {
        unlock_flock(&file);
    }
    Ok(held)
}

/// Probe read-only whether an exclusive lock is held on `path` without creating
/// the lock file or parent directory.
pub fn probe_lock_held(path: &Path) -> Result<bool, LockError> {
    probe_lock_mode(path, libc::LOCK_SH)
}

/// Probe read-only whether any shared or exclusive lock is held on `path`
/// without creating the lock file or parent directory.
pub fn probe_any_lock_held(path: &Path) -> Result<bool, LockError> {
    probe_lock_mode(path, libc::LOCK_EX)
}

const MAX_CACHED_LOCK_PROBES: usize = 128;

struct CachedLockProbe {
    file: File,
    identity: FileIdentity,
}

/// Reuses read-only descriptors for repeated non-blocking shared lock probes
/// against permanent lock inodes without creating files or holding locks
/// between calls (matching Go `internal/state/probe.go`).
#[derive(Default)]
pub struct LockProbeCache {
    entries: HashMap<PathBuf, CachedLockProbe>,
}

fn flock_nonblock(file: &File, mode: libc::c_int) -> Result<bool, LockError> {
    loop {
        let rc = unsafe { libc::flock(file.as_raw_fd(), mode | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(false);
        }
        let err = std::io::Error::last_os_error();
        let raw = err.raw_os_error().unwrap_or(0);
        if raw == libc::EINTR {
            continue;
        }
        if raw == libc::EWOULDBLOCK || raw == libc::EAGAIN {
            return Ok(true);
        }
        return Err(LockError::Io(err.to_string()));
    }
}

impl LockProbeCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn held(&mut self, path: &Path) -> Result<bool, LockError> {
        if let Some(entry) = self.entries.get(path) {
            let held = match flock_nonblock(&entry.file, libc::LOCK_SH) {
                Ok(h) => h,
                Err(e) => {
                    self.entries.remove(path);
                    return Err(e);
                }
            };
            let actual = fs::symlink_metadata(path);
            if !held {
                unlock_flock(&entry.file);
            }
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

        let bytes = path.as_os_str().as_bytes();
        let mut c_path = Vec::with_capacity(bytes.len() + 1);
        c_path.extend_from_slice(bytes);
        c_path.push(0);
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
        let fd = unsafe { libc::open(c_path.as_ptr().cast(), flags) };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::NotFound
                || err.raw_os_error() == Some(libc::ENOTDIR)
            {
                return Ok(false);
            }
            return Err(LockError::Io(format!(
                "probe lock {}: {err}",
                path.display()
            )));
        }
        let file = unsafe { File::from_raw_fd(fd) };
        let meta = file.metadata().map_err(|e| LockError::Io(e.to_string()))?;
        if !meta.file_type().is_file() {
            return Err(LockError::Io(format!(
                "lock probe requires a regular file: {}",
                path.display()
            )));
        }
        let identity = FileIdentity::from_metadata(&meta);
        let held = flock_nonblock(&file, libc::LOCK_SH)?;
        let actual = fs::symlink_metadata(path);
        if !held {
            unlock_flock(&file);
        }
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

    pub fn prune(&mut self, keep: &HashSet<PathBuf>) {
        self.entries.retain(|path, _| keep.contains(path));
    }

    pub fn close(&mut self) {
        self.entries.clear();
    }
}

/// Durable atomic write: writes temp file in target dir, `fsync`s file, renames,
/// and `fsync`s containing directory (ADR-0010).
pub fn atomic_write(path: &Path, data: &[u8]) -> Result<(), String> {
    atomic_write_inner(path, data, true)
}

fn atomic_write_inner(path: &Path, data: &[u8], sync_dir: bool) -> Result<(), String> {
    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    let dir = parent_dir(path);
    fs::create_dir_all(dir).map_err(|e| format!("create state dir {}: {e}", dir.display()))?;
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut opened = None;
    for _ in 0..64 {
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!(".task-{pid}-{nanos}-{seq}"));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => {
                opened = Some((candidate, file));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("create temp state: {e}")),
        }
    }
    let (tmp, mut f) = opened.ok_or_else(|| {
        "create temp state: failed to allocate unique temporary filename".to_string()
    })?;
    let write_res = (|| -> Result<(), String> {
        f.write_all(data)
            .map_err(|e| format!("write temp state: {e}"))?;
        f.sync_all().map_err(|e| format!("sync temp state: {e}"))?;
        Ok(())
    })();
    drop(f);
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("install state {}: {e}", path.display()));
    }
    if sync_dir {
        sync_directory(dir)?;
    }
    Ok(())
}

pub fn sync_directory(dir: &Path) -> Result<(), String> {
    let bytes = dir.as_os_str().as_bytes();
    let mut c_path = Vec::with_capacity(bytes.len() + 1);
    c_path.extend_from_slice(bytes);
    c_path.push(0);
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NONBLOCK | libc::O_CLOEXEC;
    let fd = unsafe { libc::open(c_path.as_ptr().cast(), flags) };
    if fd < 0 {
        return Err(format!(
            "open dir for sync {}: {}",
            dir.display(),
            std::io::Error::last_os_error()
        ));
    }
    let file = unsafe { File::from_raw_fd(fd) };
    file.sync_all()
        .map_err(|e| format!("sync dir {}: {e}", dir.display()))
}

/// Batched durable writes: `fsync`s each file on install, then `fsync`s each
/// unique containing directory once (ADR-0010).
#[derive(Default)]
pub struct DurableBatch {
    dirs: Vec<PathBuf>,
    seen: HashSet<PathBuf>,
}

impl DurableBatch {
    pub fn atomic_write(&mut self, path: &Path, data: &[u8]) -> Result<(), String> {
        atomic_write_inner(path, data, false)?;
        let clean = parent_dir(path).to_path_buf();
        if self.seen.insert(clean.clone()) {
            self.dirs.push(clean);
        }
        Ok(())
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

/// Compute local state directory under `<common_dir>/tasks-state` (or custom root).
pub fn repo_state_dir(common_dir: &Path) -> PathBuf {
    common_dir.join("tasks-state")
}

#[allow(dead_code)]
fn _keep_meta_ext(m: &fs::Metadata) -> u64 {
    m.ino()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    #[test]
    fn parent_dir_normalizes_empty_parent_to_dot() {
        assert_eq!(parent_dir(Path::new("bare.txt")), Path::new("."));
        assert_eq!(parent_dir(Path::new("./bare.txt")), Path::new("."));
        assert_eq!(parent_dir(Path::new("sub/file.txt")), Path::new("sub"));
        assert_eq!(parent_dir(Path::new("/")), Path::new("."));
    }

    #[test]
    fn atomic_write_and_batch_succeed_for_bare_relative_paths() {
        let tmp = tempfile::TempDir::new().unwrap();
        let orig = std::env::current_dir().unwrap();
        std::env::set_current_dir(tmp.path()).unwrap();
        let res = (|| -> Result<(), String> {
            atomic_write(Path::new("bare.txt"), b"hello-bare\n")?;
            let mut batch = DurableBatch::default();
            batch.atomic_write(Path::new("batch-bare.txt"), b"hello-batch\n")?;
            batch.sync_directories()?;
            Ok(())
        })();
        std::env::set_current_dir(&orig).unwrap();
        res.unwrap();
        assert_eq!(
            fs::read(tmp.path().join("bare.txt")).unwrap(),
            b"hello-bare\n"
        );
        assert_eq!(
            fs::read(tmp.path().join("batch-bare.txt")).unwrap(),
            b"hello-batch\n"
        );
    }

    #[test]
    fn atomic_write_handles_concurrent_same_dir_writes() {
        let tmp = tempfile::TempDir::new().unwrap();
        let threads = 8;
        let iters = 25;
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
}
