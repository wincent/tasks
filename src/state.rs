use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::path::{Path, PathBuf};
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

impl StateLock {
    pub fn try_exclusive(path: &Path) -> Result<Self, LockError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| LockError::Io(e.to_string()))?;
        }
        let file = open_lock_file(path)?;
        try_flock(&file, path, libc::LOCK_EX)?;
        Ok(Self {
            file: Some(file),
            path: path.to_path_buf(),
        })
    }

    pub fn try_shared(path: &Path) -> Result<Self, LockError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| LockError::Io(e.to_string()))?;
        }
        let file = open_lock_file(path)?;
        try_flock(&file, path, libc::LOCK_SH)?;
        Ok(Self {
            file: Some(file),
            path: path.to_path_buf(),
        })
    }

    pub fn acquire_with_timeout(path: &Path, timeout: Duration) -> Result<Self, LockError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| LockError::Io(e.to_string()))?;
        }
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

/// Durable atomic write: writes temp file in target dir, `fsync`s file, renames,
/// and `fsync`s containing directory (ADR-0010).
pub fn atomic_write(path: &Path, data: &[u8]) -> Result<(), String> {
    atomic_write_inner(path, data, true)
}

fn atomic_write_inner(path: &Path, data: &[u8], sync_dir: bool) -> Result<(), String> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir).map_err(|e| format!("create state dir {}: {e}", dir.display()))?;
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = dir.join(format!(".task-{pid}-{nanos}"));
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|e| format!("create temp state: {e}"))?;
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
        if let Some(dir) = path.parent() {
            let clean = dir.to_path_buf();
            if self.seen.insert(clean.clone()) {
                self.dirs.push(clean);
            }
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
