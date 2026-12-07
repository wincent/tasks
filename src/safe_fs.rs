use std::fmt::Write as _;
use std::fs::{self, DirBuilder, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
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
    TooLarge(u64),
    Io(io::Error),
}

impl std::fmt::Display for SafeFsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SafeFsError::NotFound => f.write_str("file not found"),
            SafeFsError::NotRegularFile => f.write_str("not a regular file"),
            SafeFsError::TooLarge(limit) => {
                write!(f, "file exceeds maximum size of {limit} bytes")
            }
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
        if (no_follow && raw == libc::ELOOP)
            || raw == libc::EISDIR
            || raw == libc::ENXIO
            || raw == libc::EOPNOTSUPP
        {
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

/// Open or create `path` for writing with `mode` without following a final
/// symlink or blocking on FIFOs/devices, verify via `fstat` that the opened
/// descriptor refers to a regular file, clear `O_NONBLOCK`, and truncate it to
/// zero length only after regular-file verification succeeds (matching Go
/// `state.OpenRegularTruncate`).
pub fn open_regular_truncate(path: &Path, mode: u32) -> Result<File, SafeFsError> {
    let bytes = path.as_os_str().as_bytes();
    if bytes.contains(&0) {
        return Err(SafeFsError::NotRegularFile);
    }
    let mut c_path = Vec::with_capacity(bytes.len() + 1);
    c_path.extend_from_slice(bytes);
    c_path.push(0);

    let flags =
        libc::O_CREAT | libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    // SAFETY: `c_path` is NUL-terminated and lives across the syscall.
    let fd = unsafe { libc::open(c_path.as_ptr().cast(), flags, mode as libc::c_uint) };
    if fd < 0 {
        let err = io::Error::last_os_error();
        let raw = err.raw_os_error().unwrap_or(0);
        if raw == libc::ELOOP
            || raw == libc::EISDIR
            || raw == libc::ENXIO
            || raw == libc::EOPNOTSUPP
        {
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
    // Clear O_NONBLOCK now that regular-file verification succeeded.
    unsafe {
        let cur = libc::fcntl(file.as_raw_fd(), libc::F_GETFL);
        if cur >= 0 && (cur & libc::O_NONBLOCK) != 0 {
            libc::fcntl(file.as_raw_fd(), libc::F_SETFL, cur & !libc::O_NONBLOCK);
        }
    }
    file.set_len(0).map_err(SafeFsError::Io)?;
    Ok(file)
}

/// Open or create `path` for appending with `mode` using
/// `O_CREAT | O_WRONLY | O_APPEND | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`,
/// verify via `fstat` that the opened descriptor refers to a regular file, and
/// clear `O_NONBLOCK` (matching Go `openRegularAppend`). Preserves existing
/// file permissions and inode.
pub fn open_regular_append(path: &Path, mode: u32) -> Result<File, SafeFsError> {
    let bytes = path.as_os_str().as_bytes();
    if bytes.contains(&0) {
        return Err(SafeFsError::NotRegularFile);
    }
    let mut c_path = Vec::with_capacity(bytes.len() + 1);
    c_path.extend_from_slice(bytes);
    c_path.push(0);

    let flags = libc::O_CREAT
        | libc::O_WRONLY
        | libc::O_APPEND
        | libc::O_NOFOLLOW
        | libc::O_NONBLOCK
        | libc::O_CLOEXEC;
    // SAFETY: `c_path` is NUL-terminated and lives across the syscall.
    let fd = unsafe { libc::open(c_path.as_ptr().cast(), flags, mode as libc::c_uint) };
    if fd < 0 {
        let err = io::Error::last_os_error();
        let raw = err.raw_os_error().unwrap_or(0);
        if raw == libc::ELOOP
            || raw == libc::EISDIR
            || raw == libc::ENXIO
            || raw == libc::EOPNOTSUPP
        {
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
    // Clear O_NONBLOCK now that regular-file verification succeeded.
    unsafe {
        let cur = libc::fcntl(file.as_raw_fd(), libc::F_GETFL);
        if cur >= 0 && (cur & libc::O_NONBLOCK) != 0 {
            libc::fcntl(file.as_raw_fd(), libc::F_SETFL, cur & !libc::O_NONBLOCK);
        }
    }
    Ok(file)
}

/// Reads all bytes from a verified regular file without a size cap (matching Go
/// `state.ReadRegular`). Uses `open_regular_file` (`O_NONBLOCK` and optional
/// `O_NOFOLLOW`) so symlinks (when `no_follow` is true), FIFOs, directories,
/// and device nodes are rejected without blocking.
pub fn read_regular_file(path: &Path, no_follow: bool) -> Result<(Vec<u8>, Metadata), SafeFsError> {
    let (mut file, meta) = open_regular_file(path, no_follow)?;
    let cap = (meta.len() as usize).min(1 << 20);
    let mut buf = Vec::with_capacity(cap);
    file.read_to_end(&mut buf).map_err(SafeFsError::Io)?;
    Ok((buf, meta))
}

/// Reads at most `max_bytes` from a verified regular file.
pub fn read_bounded_regular_file(
    path: &Path,
    no_follow: bool,
    max_bytes: u64,
) -> Result<(Vec<u8>, Metadata), SafeFsError> {
    let (file, meta) = open_regular_file(path, no_follow)?;
    if meta.len() > max_bytes {
        return Err(SafeFsError::TooLarge(max_bytes));
    }
    let cap = (meta.len().min(max_bytes) as usize).min(1 << 20);
    let mut buf = Vec::with_capacity(cap);
    let mut limited = file.take(max_bytes.saturating_add(1));
    limited.read_to_end(&mut buf).map_err(SafeFsError::Io)?;
    if (buf.len() as u64) > max_bytes {
        return Err(SafeFsError::TooLarge(max_bytes));
    }
    Ok((buf, meta))
}

/// Reads at most `max_bytes` from a user-supplied file or stream (such as a
/// regular file, symlink, FIFO/named pipe, or shell process substitution fd
/// like `/dev/fd/*`), rejecting directories while enforcing the byte cap.
pub fn read_bounded_stream(path: &Path, max_bytes: u64) -> Result<Vec<u8>, SafeFsError> {
    let file = File::open(path).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            SafeFsError::NotFound
        } else {
            SafeFsError::Io(err)
        }
    })?;
    let meta = file.metadata().map_err(SafeFsError::Io)?;
    if meta.file_type().is_dir() {
        return Err(SafeFsError::Io(io::Error::from_raw_os_error(libc::EISDIR)));
    }
    if meta.file_type().is_file() && meta.len() > max_bytes {
        return Err(SafeFsError::TooLarge(max_bytes));
    }
    let cap = if meta.file_type().is_file() {
        (meta.len().min(max_bytes) as usize).min(1 << 20)
    } else {
        4096usize.min(max_bytes.min(usize::MAX as u64) as usize)
    };
    let mut buf = Vec::with_capacity(cap);
    let mut limited = file.take(max_bytes.saturating_add(1));
    limited.read_to_end(&mut buf).map_err(SafeFsError::Io)?;
    if (buf.len() as u64) > max_bytes {
        return Err(SafeFsError::TooLarge(max_bytes));
    }
    Ok(buf)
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

fn to_c_path_bytes(bytes: &[u8]) -> Result<Vec<u8>, String> {
    if bytes.contains(&0) {
        return Err("path contains NUL byte".to_string());
    }
    let mut out = Vec::with_capacity(bytes.len() + 1);
    out.extend_from_slice(bytes);
    out.push(0);
    Ok(out)
}

/// Validate a slash-separated repository-relative worktree path.
/// Rejects empty paths, NUL bytes, leading/trailing slashes, empty segments,
/// `.`, `..`, and any `.git` component (ASCII case-insensitive).
pub fn validate_worktree_rel_path(rela_path: &[u8]) -> Result<Vec<&[u8]>, String> {
    if rela_path.is_empty()
        || rela_path.contains(&0)
        || rela_path.starts_with(b"/")
        || rela_path.ends_with(b"/")
    {
        return Err(format!(
            "refusing unsafe worktree path '{}'",
            String::from_utf8_lossy(rela_path)
        ));
    }
    let mut parts = Vec::new();
    for seg in rela_path.split(|&b| b == b'/') {
        if seg.is_empty() || seg == b"." || seg == b".." || seg.eq_ignore_ascii_case(b".git") {
            return Err(format!(
                "refusing unsafe worktree path '{}'",
                String::from_utf8_lossy(rela_path)
            ));
        }
        parts.push(seg);
    }
    Ok(parts)
}

fn open_worktree_root_dir(root: &Path) -> Result<OwnedFd, String> {
    let c_root = to_c_path_bytes(root.as_os_str().as_bytes())?;
    // SAFETY: `c_root` is NUL-terminated and lives across the syscall.
    let fd = unsafe {
        libc::open(
            c_root.as_ptr().cast(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(format!(
            "open worktree root {}: {}",
            root.display(),
            io::Error::last_os_error()
        ));
    }
    // SAFETY: `fd` is a valid, freshly opened directory descriptor owned by us.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn open_or_create_parent_dir(
    root: &Path,
    parents: &[&[u8]],
    create_missing: bool,
    full_label: &[u8],
) -> Result<Option<OwnedFd>, String> {
    let mut dir = open_worktree_root_dir(root)?;
    for &comp in parents {
        let c_comp = to_c_path_bytes(comp)?;
        // SAFETY: `dir` is a valid directory fd and `c_comp` is NUL-terminated.
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                c_comp.as_ptr().cast(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd >= 0 {
            // SAFETY: `fd` is a valid directory descriptor owned by us.
            dir = unsafe { OwnedFd::from_raw_fd(fd) };
            continue;
        }
        let err = io::Error::last_os_error();
        let raw = err.raw_os_error().unwrap_or(0);
        if err.kind() == io::ErrorKind::NotFound {
            if !create_missing {
                return Ok(None);
            }
            // SAFETY: `dir` is a valid directory fd and `c_comp` is NUL-terminated.
            let mk = unsafe { libc::mkdirat(dir.as_raw_fd(), c_comp.as_ptr().cast(), 0o777) };
            if mk < 0 {
                let mk_err = io::Error::last_os_error();
                if mk_err.kind() != io::ErrorKind::AlreadyExists {
                    return Err(format!(
                        "create parent directory for '{}': {mk_err}",
                        String::from_utf8_lossy(full_label)
                    ));
                }
            }
            // SAFETY: `dir` is a valid directory fd and `c_comp` is NUL-terminated.
            let fd2 = unsafe {
                libc::openat(
                    dir.as_raw_fd(),
                    c_comp.as_ptr().cast(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd2 < 0 {
                let retry_err = io::Error::last_os_error();
                return Err(format!(
                    "refusing symlinked or non-directory parent for '{}': {retry_err}",
                    String::from_utf8_lossy(full_label)
                ));
            }
            // SAFETY: `fd2` is a valid directory descriptor owned by us.
            dir = unsafe { OwnedFd::from_raw_fd(fd2) };
            continue;
        }
        if raw == libc::ELOOP || raw == libc::ENOTDIR {
            return Err(format!(
                "refusing symlinked or non-directory parent for '{}': {err}",
                String::from_utf8_lossy(full_label)
            ));
        }
        return Err(format!(
            "open parent directory for '{}': {err}",
            String::from_utf8_lossy(full_label)
        ));
    }
    Ok(Some(dir))
}

fn fstatat_nofollow(parent_fd: &OwnedFd, c_leaf: &[u8]) -> io::Result<Option<libc::stat>> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `parent_fd` is a valid directory fd and `c_leaf` is NUL-terminated.
    let rc = unsafe {
        libc::fstatat(
            parent_fd.as_raw_fd(),
            c_leaf.as_ptr().cast(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc == 0 {
        return Ok(Some(st));
    }
    let err = io::Error::last_os_error();
    if err.kind() == io::ErrorKind::NotFound {
        Ok(None)
    } else {
        Err(err)
    }
}

fn remove_entry_at(parent_fd: &OwnedFd, c_leaf: &[u8]) -> io::Result<bool> {
    let Some(st) = fstatat_nofollow(parent_fd, c_leaf)? else {
        return Ok(false);
    };
    let flags = if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
        libc::AT_REMOVEDIR
    } else {
        0
    };
    // SAFETY: `parent_fd` is a valid directory fd and `c_leaf` is NUL-terminated.
    let rc = unsafe { libc::unlinkat(parent_fd.as_raw_fd(), c_leaf.as_ptr().cast(), flags) };
    if rc < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            return Ok(false);
        }
        return Err(err);
    }
    Ok(true)
}

/// Preflight that no existing parent directory component of `rela_path` is a
/// symlink (unless that exact prefix is explicitly scheduled for deletion
/// before writes happen).
pub fn check_no_symlinked_parents(
    root: &Path,
    rela_path: &[u8],
    scheduled_deletes: &std::collections::HashSet<&[u8]>,
) -> Result<(), String> {
    let parts = validate_worktree_rel_path(rela_path)?;
    let parents = &parts[..parts.len() - 1];
    if parents.is_empty() {
        return Ok(());
    }
    let mut dir = open_worktree_root_dir(root)?;
    let mut prefix = Vec::new();
    for &comp in parents {
        if !prefix.is_empty() {
            prefix.push(b'/');
        }
        prefix.extend_from_slice(comp);
        let c_comp = to_c_path_bytes(comp)?;
        let st = fstatat_nofollow(&dir, &c_comp).map_err(|e| {
            format!(
                "inspect parent directory for '{}': {e}",
                String::from_utf8_lossy(rela_path)
            )
        })?;
        let Some(st) = st else {
            return Ok(());
        };
        let kind = st.st_mode & libc::S_IFMT;
        if kind == libc::S_IFLNK {
            if scheduled_deletes.contains(prefix.as_slice()) {
                return Ok(());
            }
            return Err(format!(
                "refusing symlinked parent directory '{}' for '{}'",
                String::from_utf8_lossy(&prefix),
                String::from_utf8_lossy(rela_path)
            ));
        }
        if kind != libc::S_IFDIR {
            if scheduled_deletes.contains(prefix.as_slice()) {
                return Ok(());
            }
            return Err(format!(
                "refusing non-directory parent '{}' for '{}'",
                String::from_utf8_lossy(&prefix),
                String::from_utf8_lossy(rela_path)
            ));
        }
        // SAFETY: `dir` is a valid directory fd and `c_comp` is NUL-terminated.
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                c_comp.as_ptr().cast(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let err = io::Error::last_os_error();
            return Err(format!(
                "refusing symlinked or non-directory parent '{}' for '{}': {err}",
                String::from_utf8_lossy(&prefix),
                String::from_utf8_lossy(rela_path)
            ));
        }
        // SAFETY: `fd` is a valid directory descriptor owned by us.
        dir = unsafe { OwnedFd::from_raw_fd(fd) };
    }
    Ok(())
}

/// Write a regular file under `root` at slash-separated `rela_path` without
/// ever traversing symlinked parent directories or `.git` components.
pub fn write_worktree_file(
    root: &Path,
    rela_path: &[u8],
    data: &[u8],
    replace: bool,
    perm_mode: Option<u32>,
) -> Result<(), String> {
    let parts = validate_worktree_rel_path(rela_path)?;
    let (&leaf, parents) = parts.split_last().unwrap();
    let parent_fd = open_or_create_parent_dir(root, parents, true, rela_path)?
        .ok_or_else(|| "missing parent directory".to_string())?;
    let c_leaf = to_c_path_bytes(leaf)?;
    if replace {
        remove_entry_at(&parent_fd, &c_leaf)
            .map_err(|e| format!("replace '{}': {e}", String::from_utf8_lossy(rela_path)))?;
    }
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `parent_fd` is a valid directory fd and `c_leaf` is NUL-terminated.
    let fd = unsafe {
        libc::openat(
            parent_fd.as_raw_fd(),
            c_leaf.as_ptr().cast(),
            flags,
            0o666 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(format!(
            "create '{}': {}",
            String::from_utf8_lossy(rela_path),
            io::Error::last_os_error()
        ));
    }
    // SAFETY: `fd` is a valid, freshly created file descriptor owned by us.
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.write_all(data)
        .map_err(|e| format!("write '{}': {e}", String::from_utf8_lossy(rela_path)))?;
    if let Some(mode) = perm_mode {
        file.set_permissions(fs::Permissions::from_mode(mode))
            .map_err(|e| format!("chmod '{}': {e}", String::from_utf8_lossy(rela_path)))?;
    }
    Ok(())
}

/// Create a symlink under `root` at slash-separated `rela_path` without ever
/// traversing symlinked parent directories or `.git` components.
pub fn write_worktree_symlink(
    root: &Path,
    rela_path: &[u8],
    target: &[u8],
    replace: bool,
) -> Result<(), String> {
    let parts = validate_worktree_rel_path(rela_path)?;
    let (&leaf, parents) = parts.split_last().unwrap();
    let parent_fd = open_or_create_parent_dir(root, parents, true, rela_path)?
        .ok_or_else(|| "missing parent directory".to_string())?;
    let c_leaf = to_c_path_bytes(leaf)?;
    let c_target = to_c_path_bytes(target).map_err(|e| {
        format!(
            "invalid symlink target '{}': {e}",
            String::from_utf8_lossy(rela_path)
        )
    })?;
    if replace {
        remove_entry_at(&parent_fd, &c_leaf)
            .map_err(|e| format!("replace '{}': {e}", String::from_utf8_lossy(rela_path)))?;
    }
    // SAFETY: `parent_fd` is a valid directory fd and `c_target`/`c_leaf` are NUL-terminated.
    let rc = unsafe {
        libc::symlinkat(
            c_target.as_ptr().cast(),
            parent_fd.as_raw_fd(),
            c_leaf.as_ptr().cast(),
        )
    };
    if rc < 0 {
        return Err(format!(
            "create symlink '{}': {}",
            String::from_utf8_lossy(rela_path),
            io::Error::last_os_error()
        ));
    }
    Ok(())
}

/// Ensure a real (non-symlink) directory exists at `rela_path` under `root`
/// (used to materialize `Mode::COMMIT` submodule entries as empty directories)
/// without ever traversing symlinked parent directories or `.git` components.
pub fn ensure_worktree_empty_dir(
    root: &Path,
    rela_path: &[u8],
    replace_non_dir: bool,
) -> Result<(), String> {
    let parts = validate_worktree_rel_path(rela_path)?;
    let (&leaf, parents) = parts.split_last().unwrap();
    let parent_fd = open_or_create_parent_dir(root, parents, true, rela_path)?
        .ok_or_else(|| "missing parent directory".to_string())?;
    let c_leaf = to_c_path_bytes(leaf)?;
    if let Some(st) = fstatat_nofollow(&parent_fd, &c_leaf).map_err(|e| {
        format!(
            "inspect submodule dir '{}': {e}",
            String::from_utf8_lossy(rela_path)
        )
    })? {
        if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
            return Ok(());
        }
        if !replace_non_dir {
            return Err(format!(
                "create submodule dir '{}': non-directory already exists",
                String::from_utf8_lossy(rela_path)
            ));
        }
        // SAFETY: `parent_fd` is a valid directory fd and `c_leaf` is NUL-terminated.
        let rc = unsafe { libc::unlinkat(parent_fd.as_raw_fd(), c_leaf.as_ptr().cast(), 0) };
        if rc < 0 {
            return Err(format!(
                "replace '{}' with submodule dir: {}",
                String::from_utf8_lossy(rela_path),
                io::Error::last_os_error()
            ));
        }
    }
    // SAFETY: `parent_fd` is a valid directory fd and `c_leaf` is NUL-terminated.
    let mk = unsafe { libc::mkdirat(parent_fd.as_raw_fd(), c_leaf.as_ptr().cast(), 0o777) };
    if mk < 0 {
        return Err(format!(
            "create submodule dir '{}': {}",
            String::from_utf8_lossy(rela_path),
            io::Error::last_os_error()
        ));
    }
    Ok(())
}

/// Remove a file, symlink, or empty directory at `rela_path` under `root`
/// without ever traversing symlinked parent directories or `.git` components.
pub fn remove_worktree_entry(root: &Path, rela_path: &[u8]) -> Result<bool, String> {
    let parts = validate_worktree_rel_path(rela_path)?;
    let (&leaf, parents) = parts.split_last().unwrap();
    let Some(parent_fd) = open_or_create_parent_dir(root, parents, false, rela_path)? else {
        return Ok(false);
    };
    let c_leaf = to_c_path_bytes(leaf)?;
    remove_entry_at(&parent_fd, &c_leaf)
        .map_err(|e| format!("remove '{}': {e}", String::from_utf8_lossy(rela_path)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn validate_worktree_rel_path_rejects_dot_git_and_traversal() {
        for bad in [
            &b""[..],
            b".",
            b"..",
            b".git",
            b".GIT",
            b".git/config",
            b"sub/.git/hooks/post-checkout",
            b"sub/.GiT/evil",
            b"a/../b",
            b"/abs/path",
            b"trailing/",
            b"a//b",
            b"nul\0byte",
        ] {
            assert!(
                validate_worktree_rel_path(bad).is_err(),
                "expected {:?} to be rejected",
                String::from_utf8_lossy(bad)
            );
        }
        assert_eq!(
            validate_worktree_rel_path(b"dir/sub/file.txt").unwrap(),
            vec![&b"dir"[..], &b"sub"[..], &b"file.txt"[..]]
        );
    }

    #[test]
    fn worktree_writes_refuse_symlinked_parent_directories() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        let outside = tmp.path().join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();
        symlink(&outside, root.join("link")).unwrap();

        let err = write_worktree_file(&root, b"link/pwned.txt", b"x", true, None).unwrap_err();
        assert!(err.contains("symlinked or non-directory parent"), "{err}");
        assert!(!outside.join("pwned.txt").exists());

        let sym_err = write_worktree_symlink(&root, b"link/s", b"target", true).unwrap_err();
        assert!(
            sym_err.contains("symlinked or non-directory parent"),
            "{sym_err}"
        );
        assert!(!outside.join("s").exists());

        let dir_err = ensure_worktree_empty_dir(&root, b"link/submod", true).unwrap_err();
        assert!(
            dir_err.contains("symlinked or non-directory parent"),
            "{dir_err}"
        );
        assert!(!outside.join("submod").exists());

        let dotgit_err =
            write_worktree_file(&root, b".git/hooks/post-checkout", b"x", true, None).unwrap_err();
        assert!(dotgit_err.contains("unsafe worktree path"), "{dotgit_err}");
    }

    #[test]
    fn open_regular_truncate_truncates_regular_and_refuses_symlinks_dirs_and_fifos() {
        let tmp = tempfile::TempDir::new().unwrap();

        // 1. Creates new regular file with mode <= 0o600 and writes cleanly.
        let regular = tmp.path().join("run-1.log");
        {
            let mut f = open_regular_truncate(&regular, 0o600).unwrap();
            f.write_all(b"old-content-longer\n").unwrap();
        }
        let meta = fs::symlink_metadata(&regular).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(meta.permissions().mode() & 0o077, 0);

        // 2. Truncates existing regular file cleanly.
        {
            let mut f = open_regular_truncate(&regular, 0o600).unwrap();
            f.write_all(b"new\n").unwrap();
        }
        assert_eq!(fs::read_to_string(&regular).unwrap(), "new\n");

        // 3. Refuses symlink without modifying target.
        let target = tmp.path().join("target.txt");
        fs::write(&target, b"keep-me").unwrap();
        let link = tmp.path().join("run-2.log");
        symlink(&target, &link).unwrap();
        assert!(matches!(
            open_regular_truncate(&link, 0o600),
            Err(SafeFsError::NotRegularFile)
        ));
        assert_eq!(fs::read_to_string(&target).unwrap(), "keep-me");

        // 4. Refuses directory.
        let dir = tmp.path().join("dir.log");
        fs::create_dir(&dir).unwrap();
        assert!(matches!(
            open_regular_truncate(&dir, 0o600),
            Err(SafeFsError::NotRegularFile)
        ));

        // 5. Refuses FIFO without blocking.
        let fifo = tmp.path().join("fifo.log");
        let c_fifo = to_c_path_bytes(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr().cast(), 0o600) }, 0);
        assert!(matches!(
            open_regular_truncate(&fifo, 0o600),
            Err(SafeFsError::NotRegularFile)
        ));
    }

    #[test]
    fn open_regular_file_handles_sockets_symlink_loops_and_error_wording() {
        use std::os::unix::net::UnixListener;

        let tmp = tempfile::TempDir::new().unwrap();

        // Unix domain socket and symlink-to-socket map to NotRegularFile ("not a regular file").
        let sock = tmp.path().join("s");
        let _listener = UnixListener::bind(&sock).unwrap();
        let sock_err = open_regular_file(&sock, false).unwrap_err();
        assert!(matches!(sock_err, SafeFsError::NotRegularFile));
        assert_eq!(sock_err.to_string(), "not a regular file");

        let sock_link = tmp.path().join("sl");
        symlink(&sock, &sock_link).unwrap();
        let link_err = open_regular_file(&sock_link, false).unwrap_err();
        assert!(matches!(link_err, SafeFsError::NotRegularFile));
        assert_eq!(link_err.to_string(), "not a regular file");

        // Symlink loop: no_follow == true -> NotRegularFile; no_follow == false -> ELOOP Io error.
        let loop_a = tmp.path().join("a");
        let loop_b = tmp.path().join("b");
        symlink(&loop_b, &loop_a).unwrap();
        symlink(&loop_a, &loop_b).unwrap();

        assert!(matches!(
            open_regular_file(&loop_a, true),
            Err(SafeFsError::NotRegularFile)
        ));
        match open_regular_file(&loop_a, false) {
            Err(SafeFsError::Io(e)) => {
                assert_eq!(e.raw_os_error(), Some(libc::ELOOP));
                assert!(
                    e.to_string()
                        .to_ascii_lowercase()
                        .contains("too many levels of symbolic links"),
                    "unexpected ELOOP message: {e}"
                );
            }
            other => panic!("expected ELOOP Io error, got {other:?}"),
        }

        // TooLarge carries the byte limit and matches Go diagnostic wording.
        let big = tmp.path().join("big.txt");
        fs::write(&big, b"0123456789").unwrap();
        let too_large = read_bounded_regular_file(&big, false, 4).unwrap_err();
        assert!(matches!(too_large, SafeFsError::TooLarge(4)));
        assert_eq!(
            too_large.to_string(),
            "file exceeds maximum size of 4 bytes"
        );
    }

    #[test]
    fn read_bounded_stream_supports_regular_and_fifo_rejects_dirs_and_enforces_cap() {
        let tmp = tempfile::TempDir::new().unwrap();

        // 1. Regular file within cap.
        let regular = tmp.path().join("body.txt");
        fs::write(&regular, b"hello stream\n").unwrap();
        assert_eq!(
            read_bounded_stream(&regular, 64).unwrap(),
            b"hello stream\n"
        );
        let err = read_bounded_stream(&regular, 4).unwrap_err();
        assert!(matches!(err, SafeFsError::TooLarge(4)));
        assert_eq!(err.to_string(), "file exceeds maximum size of 4 bytes");

        // 2. Directory (and symlink to directory) rejected with EISDIR.
        let dir = tmp.path().join("dir");
        fs::create_dir(&dir).unwrap();
        match read_bounded_stream(&dir, 64) {
            Err(SafeFsError::Io(e)) => assert_eq!(e.raw_os_error(), Some(libc::EISDIR)),
            other => panic!("expected EISDIR for directory, got {other:?}"),
        }
        let dir_link = tmp.path().join("dir-link");
        symlink(&dir, &dir_link).unwrap();
        match read_bounded_stream(&dir_link, 64) {
            Err(SafeFsError::Io(e)) => assert_eq!(e.raw_os_error(), Some(libc::EISDIR)),
            other => panic!("expected EISDIR for symlinked directory, got {other:?}"),
        }

        // 3. FIFO within cap succeeds.
        let fifo = tmp.path().join("body.fifo");
        let c_fifo = to_c_path_bytes(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr().cast(), 0o600) }, 0);
        let fifo_writer = fifo.clone();
        let handle = std::thread::spawn(move || {
            let mut f = OpenOptions::new().write(true).open(&fifo_writer).unwrap();
            f.write_all(b"from named pipe\n").unwrap();
        });
        let data = read_bounded_stream(&fifo, 64).unwrap();
        handle.join().unwrap();
        assert_eq!(data, b"from named pipe\n");

        // 4. FIFO exceeding cap returns TooLarge(cap).
        let fifo2 = tmp.path().join("big.fifo");
        let c_fifo2 = to_c_path_bytes(fifo2.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo2.as_ptr().cast(), 0o600) }, 0);
        let fifo2_writer = fifo2.clone();
        let handle2 = std::thread::spawn(move || {
            if let Ok(mut f) = OpenOptions::new().write(true).open(&fifo2_writer) {
                let _ = f.write_all(b"0123456789");
            }
        });
        let err = read_bounded_stream(&fifo2, 5).unwrap_err();
        let _ = handle2.join();
        assert!(matches!(err, SafeFsError::TooLarge(5)));
        assert_eq!(err.to_string(), "file exceeds maximum size of 5 bytes");

        // 5. Missing path returns NotFound.
        assert!(matches!(
            read_bounded_stream(&tmp.path().join("missing"), 64),
            Err(SafeFsError::NotFound)
        ));
    }

    #[test]
    fn open_regular_append_preserves_mode_and_inode_and_rejects_symlinks_fifos_and_dirs() {
        let tmp = tempfile::TempDir::new().unwrap();

        // 1. Regular file preserves mode and inode.
        let regular = tmp.path().join("exclude");
        fs::write(&regular, b"existing\n").unwrap();
        fs::set_permissions(&regular, fs::Permissions::from_mode(0o600)).unwrap();
        let before = fs::symlink_metadata(&regular).unwrap();
        let mut f = open_regular_append(&regular, 0o644).unwrap();
        f.write_all(b"/tasks/\n").unwrap();
        f.sync_all().unwrap();
        drop(f);
        let after = fs::symlink_metadata(&regular).unwrap();
        assert_eq!(after.ino(), before.ino());
        assert_eq!(after.mode() & 0o777, 0o600);
        assert_eq!(fs::read(&regular).unwrap(), b"existing\n/tasks/\n");

        // 2. Symlink to existing file refused without modifying target.
        let outside = tmp.path().join("outside");
        fs::write(&outside, b"precious\n").unwrap();
        let link = tmp.path().join("link");
        symlink(&outside, &link).unwrap();
        assert!(matches!(
            open_regular_append(&link, 0o644),
            Err(SafeFsError::NotRegularFile)
        ));
        assert_eq!(fs::read(&outside).unwrap(), b"precious\n");

        // 3. Dangling symlink refused without creating target.
        let absent = tmp.path().join("absent");
        let dangling = tmp.path().join("dangling");
        symlink(&absent, &dangling).unwrap();
        assert!(matches!(
            open_regular_append(&dangling, 0o644),
            Err(SafeFsError::NotRegularFile)
        ));
        assert!(fs::symlink_metadata(&absent).is_err());

        // 4. FIFO without reader and with reader refused without blocking.
        let fifo = tmp.path().join("trap.fifo");
        let c_fifo = to_c_path_bytes(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr().cast(), 0o600) }, 0);
        assert!(matches!(
            open_regular_append(&fifo, 0o644),
            Err(SafeFsError::NotRegularFile)
        ));
        let _reader = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo)
            .unwrap();
        assert!(matches!(
            open_regular_append(&fifo, 0o644),
            Err(SafeFsError::NotRegularFile)
        ));

        // 5. Directory refused.
        let subdir = tmp.path().join("subdir");
        fs::create_dir(&subdir).unwrap();
        assert!(matches!(
            open_regular_append(&subdir, 0o644),
            Err(SafeFsError::NotRegularFile)
        ));
    }
}
