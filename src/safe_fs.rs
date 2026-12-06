use std::fmt::Write as _;
use std::fs::{self, DirBuilder, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::io::FromRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub const MAX_CONFIG_BYTES: u64 = 8 << 20; // 8 MiB (matches configurationParseCacheBytes)
pub const MAX_COMMONDIR_BYTES: u64 = 64 << 10; // 64 KiB
pub const MAX_HEAD_BYTES: u64 = 64 << 10; // 64 KiB

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileIdentity {
    pub dev: u64,
    pub ino: u64,
}

impl FileIdentity {
    pub fn from_metadata(meta: &Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
        }
    }
}

#[derive(Debug)]
pub enum SafeFsError {
    NotFound,
    NotRegularFile,
    TooLarge,
    Io(io::Error),
}

impl std::fmt::Display for SafeFsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SafeFsError::NotFound => f.write_str("file not found"),
            SafeFsError::NotRegularFile => f.write_str("path is not a regular file"),
            SafeFsError::TooLarge => f.write_str("file exceeds maximum allowed size"),
            SafeFsError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for SafeFsError {}

/// Single-open regular-file primitive using `O_RDONLY | O_NONBLOCK` (and
/// `O_NOFOLLOW` when `no_follow` is true), verified with `fstat`.
/// Never blocks on FIFOs or device nodes and eliminates Lstat-to-Open TOCTOU.
pub fn open_regular_file(path: &Path, no_follow: bool) -> Result<(File, Metadata), SafeFsError> {
    let bytes = path.as_os_str().as_bytes();
    if bytes.contains(&0) {
        return Err(SafeFsError::NotRegularFile);
    }
    let mut c_path = Vec::with_capacity(bytes.len() + 1);
    c_path.extend_from_slice(bytes);
    c_path.push(0);

    let mut flags = libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC;
    if no_follow {
        flags |= libc::O_NOFOLLOW;
    }

    // SAFETY: `c_path` is NUL-terminated and lives across the syscall.
    let fd = unsafe { libc::open(c_path.as_ptr().cast(), flags) };
    if fd < 0 {
        let err = io::Error::last_os_error();
        let raw = err.raw_os_error().unwrap_or(0);
        if err.kind() == io::ErrorKind::NotFound {
            return Err(SafeFsError::NotFound);
        }
        if raw == libc::ELOOP || raw == libc::EISDIR || raw == libc::ENXIO {
            return Err(SafeFsError::NotRegularFile);
        }
        return Err(SafeFsError::Io(err));
    }

    // SAFETY: `fd` is a valid, freshly opened file descriptor owned by us.
    let file = unsafe { File::from_raw_fd(fd) };
    let meta = file.metadata().map_err(SafeFsError::Io)?;
    if !meta.file_type().is_file() {
        return Err(SafeFsError::NotRegularFile);
    }
    Ok((file, meta))
}

/// Reads at most `max_bytes` from a verified regular file.
pub fn read_bounded_regular_file(
    path: &Path,
    no_follow: bool,
    max_bytes: u64,
) -> Result<(Vec<u8>, Metadata), SafeFsError> {
    let (file, meta) = open_regular_file(path, no_follow)?;
    if meta.len() > max_bytes {
        return Err(SafeFsError::TooLarge);
    }
    let cap = (meta.len().min(max_bytes) as usize).min(1 << 20);
    let mut buf = Vec::with_capacity(cap);
    let mut limited = file.take(max_bytes.saturating_add(1));
    limited.read_to_end(&mut buf).map_err(SafeFsError::Io)?;
    if (buf.len() as u64) > max_bytes {
        return Err(SafeFsError::TooLarge);
    }
    Ok((buf, meta))
}

/// Checks whether `path` itself (via `lstat`, without following a trailing
/// symlink) is owned by the effective UID (or `SUDO_UID` when running as root).
pub fn path_owned_by_current_user(path: &Path) -> io::Result<bool> {
    let meta = std::fs::symlink_metadata(path)?;
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    let euid = unsafe { libc::geteuid() };
    if meta.uid() == euid {
        return Ok(true);
    }
    if euid == 0 {
        if let Ok(raw) = std::env::var("SUDO_UID") {
            if let Ok(sudo_uid) = raw.parse::<u32>() {
                if meta.uid() == sudo_uid {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

fn random_temp_suffix() -> io::Result<String> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut bytes = [0u8; 16];
    let mut f = File::open("/dev/urandom")?;
    f.read_exact(&mut bytes)?;
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut suffix = String::with_capacity(32 + 1 + 20);
    for b in bytes {
        let _ = write!(&mut suffix, "{b:02x}");
    }
    let _ = write!(&mut suffix, "-{seq}");
    Ok(suffix)
}

/// Create a private (`0o700`) temporary directory under `parent` with a
/// collision-safe random + monotonic counter suffix, retrying on `AlreadyExists`.
pub fn create_private_temp_dir(parent: &Path, prefix: &str) -> io::Result<PathBuf> {
    let pid = std::process::id();
    for _ in 0..64 {
        let suffix = random_temp_suffix()?;
        let dir = parent.join(format!("{prefix}{pid}-{suffix}"));
        match DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to create unique temporary directory",
    ))
}

/// Create a new private (`0o600`) file using `O_CREAT | O_EXCL` (`create_new`)
/// and write `data` into it.
pub fn write_private_new_file(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    if let Err(err) = file.write_all(data) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(err);
    }
    Ok(())
}
