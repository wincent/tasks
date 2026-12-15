use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, OsStr};
use std::fmt::Write as _;
use std::fs::{self, DirBuilder, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::sys::{self, EntryKind, EntryStat};

pub const MAX_CONFIG_BYTES: u64 = 8 << 20; // 8 MiB (matches configurationParseCacheBytes)
pub const MAX_COMMONDIR_BYTES: u64 = 64 << 10; // 64 KiB
pub const MAX_HEAD_BYTES: u64 = 64 << 10; // 64 KiB

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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

fn map_open_regular_error(err: io::Error, no_follow: bool, allow_not_found: bool) -> SafeFsError {
    let raw = err.raw_os_error().unwrap_or(0);
    if allow_not_found && err.kind() == io::ErrorKind::NotFound {
        return SafeFsError::NotFound;
    }
    if (no_follow && raw == libc::ELOOP)
        || raw == libc::EISDIR
        || raw == libc::ENXIO
        || raw == libc::EOPNOTSUPP
    {
        return SafeFsError::NotRegularFile;
    }
    SafeFsError::Io(err)
}

fn read_bounded_from_file(
    file: File,
    meta: Metadata,
    max_bytes: u64,
) -> Result<(Vec<u8>, Metadata), SafeFsError> {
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

/// Single-open regular-file primitive using `O_RDONLY | O_NONBLOCK` (and
/// `O_NOFOLLOW` when `no_follow` is true), verified with `fstat`.
/// Never blocks on FIFOs or device nodes and eliminates Lstat-to-Open TOCTOU.
pub fn open_regular_file(path: &Path, no_follow: bool) -> Result<(File, Metadata), SafeFsError> {
    if path.as_os_str().as_bytes().contains(&0) {
        return Err(SafeFsError::NotRegularFile);
    }

    let mut flags = libc::O_NONBLOCK;
    if no_follow {
        flags |= libc::O_NOFOLLOW;
    }

    let file = OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)
        .map_err(|err| map_open_regular_error(err, no_follow, true))?;

    let meta = file.metadata().map_err(SafeFsError::Io)?;
    if !meta.file_type().is_file() {
        return Err(SafeFsError::NotRegularFile);
    }
    Ok((file, meta))
}

/// Open or create `path` for writing with `mode` without following a final
/// symlink or blocking on FIFOs/devices, verify via `fstat` that the opened
/// descriptor refers to a regular file, clear `O_NONBLOCK`, and truncate it to
/// zero length only after regular-file verification succeeds.
pub fn open_regular_truncate(path: &Path, mode: u32) -> Result<File, SafeFsError> {
    if path.as_os_str().as_bytes().contains(&0) {
        return Err(SafeFsError::NotRegularFile);
    }

    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .mode(mode)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|err| map_open_regular_error(err, true, false))?;

    let meta = file.metadata().map_err(SafeFsError::Io)?;
    if !meta.file_type().is_file() {
        return Err(SafeFsError::NotRegularFile);
    }
    // Clear O_NONBLOCK now that regular-file verification succeeded.
    sys::set_nonblocking(&file, false).map_err(SafeFsError::Io)?;
    file.set_len(0).map_err(SafeFsError::Io)?;
    Ok(file)
}

/// Open or create `name` relative to directory descriptor `dir` for appending
/// with `mode` using
/// `O_CREAT | O_WRONLY | O_APPEND | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`,
/// verify via `fstat` that the opened descriptor refers to a regular file, and
/// clear `O_NONBLOCK`. Preserves existing file permissions and inode.
pub fn open_regular_append_at(
    dir: &impl AsFd,
    name: &CStr,
    mode: u32,
) -> Result<File, SafeFsError> {
    let file = sys::openat_append_nofollow(dir, name, mode)
        .map_err(|err| map_open_regular_error(err, true, false))?;
    let meta = file.metadata().map_err(SafeFsError::Io)?;
    if !meta.file_type().is_file() {
        return Err(SafeFsError::NotRegularFile);
    }
    // Clear O_NONBLOCK now that regular-file verification succeeded.
    sys::set_nonblocking(&file, false).map_err(SafeFsError::Io)?;
    Ok(file)
}

/// Reads all bytes from a verified regular file without a size cap. Uses
/// `open_regular_file` (`O_NONBLOCK` and optional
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
    read_bounded_from_file(file, meta, max_bytes)
}

/// Open and read at most `max_bytes` from regular file `name` relative to
/// directory descriptor `dir` without following symlinks or blocking on
/// FIFOs/devices (`O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` + `fstat`).
pub fn read_bounded_regular_file_at(
    dir: &impl AsFd,
    name: &CStr,
    max_bytes: u64,
) -> Result<(Vec<u8>, Metadata), SafeFsError> {
    let file = sys::openat_readonly_nofollow(dir, name)
        .map_err(|err| map_open_regular_error(err, true, true))?;
    let meta = file.metadata().map_err(SafeFsError::Io)?;
    if !meta.file_type().is_file() {
        return Err(SafeFsError::NotRegularFile);
    }
    read_bounded_from_file(file, meta, max_bytes)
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

/// Checks whether `meta` is owned by the effective UID (or `SUDO_UID` when
/// running as root).
pub fn metadata_owned_by_current_user(meta: &Metadata) -> bool {
    let euid = sys::geteuid();
    if meta.uid() == euid {
        return true;
    }
    if euid == 0 {
        if let Ok(raw) = std::env::var("SUDO_UID") {
            if let Ok(sudo_uid) = raw.parse::<u32>() {
                if meta.uid() == sudo_uid {
                    return true;
                }
            }
        }
    }
    false
}

/// Checks whether the open file descriptor `fd` (via `fstat`) is owned by the
/// effective UID (or `SUDO_UID` when running as root).
pub fn fd_owned_by_current_user(fd: &impl AsFd) -> io::Result<bool> {
    let owned = fd.as_fd().try_clone_to_owned()?;
    let meta = File::from(owned).metadata()?;
    Ok(metadata_owned_by_current_user(&meta))
}

/// Checks whether `path` itself (via `lstat`, without following a trailing
/// symlink) is owned by the effective UID (or `SUDO_UID` when running as root).
pub fn path_owned_by_current_user(path: &Path) -> io::Result<bool> {
    let meta = std::fs::symlink_metadata(path)?;
    Ok(metadata_owned_by_current_user(&meta))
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

fn to_c_path(bytes: &[u8]) -> Result<CString, String> {
    CString::new(bytes).map_err(|_| "path contains NUL byte".to_string())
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
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NONBLOCK)
        .open(root)
        .map_err(|e| format!("open worktree root {}: {e}", root.display()))?;
    Ok(OwnedFd::from(file))
}

fn open_worktree_root_dir_nofollow(root: &Path) -> Result<OwnedFd, String> {
    let normalized: PathBuf = root.components().collect();
    let target = if normalized.as_os_str().is_empty() {
        Path::new(".")
    } else {
        normalized.as_path()
    };
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(target)
        .map_err(|e| format!("open worktree root {}: {e}", root.display()))?;
    Ok(OwnedFd::from(file))
}

struct TraversedDir {
    fd: OwnedFd,
    label: String,
    depth: usize,
    created_child: bool,
}

enum CreatedParentTracker<'a> {
    None,
    Paths {
        cur_path: PathBuf,
        out: &'a mut Vec<PathBuf>,
    },
    Fds(&'a mut Vec<OwnedFd>),
    Chain {
        cur_label: String,
        out: &'a mut Vec<TraversedDir>,
    },
}

fn open_or_create_parent_dir(
    root: &Path,
    parents: &[&[u8]],
    create_missing: bool,
    full_label: &[u8],
) -> Result<Option<OwnedFd>, String> {
    open_or_create_parent_dir_with_tracker(
        root,
        parents,
        create_missing,
        full_label,
        CreatedParentTracker::None,
    )
}

fn open_or_create_parent_dir_with_tracker(
    root: &Path,
    parents: &[&[u8]],
    create_missing: bool,
    full_label: &[u8],
    mut tracker: CreatedParentTracker<'_>,
) -> Result<Option<OwnedFd>, String> {
    let mut dir = open_worktree_root_dir(root)?;
    for &comp in parents {
        let c_comp = to_c_path(comp)?;
        let (next, created) = match sys::openat_dir_nofollow(&dir, &c_comp) {
            Ok(next) => (next, false),
            Err(err) => {
                let raw = err.raw_os_error().unwrap_or(0);
                if err.kind() == io::ErrorKind::NotFound {
                    if !create_missing {
                        return Ok(None);
                    }
                    let created = match sys::mkdirat(&dir, &c_comp, 0o777) {
                        Ok(()) => true,
                        Err(mk_err) if mk_err.kind() == io::ErrorKind::AlreadyExists => false,
                        Err(mk_err) => {
                            return Err(format!(
                                "create parent directory for '{}': {mk_err}",
                                String::from_utf8_lossy(full_label)
                            ));
                        }
                    };
                    let next = sys::openat_dir_nofollow(&dir, &c_comp).map_err(|retry_err| {
                        format!(
                            "refusing symlinked or non-directory parent for '{}': {retry_err}",
                            String::from_utf8_lossy(full_label)
                        )
                    })?;
                    (next, created)
                } else if raw == libc::ELOOP || raw == libc::ENOTDIR {
                    return Err(format!(
                        "refusing symlinked or non-directory parent for '{}': {err}",
                        String::from_utf8_lossy(full_label)
                    ));
                } else {
                    return Err(format!(
                        "open parent directory for '{}': {err}",
                        String::from_utf8_lossy(full_label)
                    ));
                }
            }
        };
        match &mut tracker {
            CreatedParentTracker::None => {}
            CreatedParentTracker::Paths { cur_path, out } => {
                if created {
                    out.push(cur_path.clone());
                }
                cur_path.push(OsStr::from_bytes(comp));
            }
            CreatedParentTracker::Fds(out) => {
                if created {
                    out.push(dir);
                }
            }
            CreatedParentTracker::Chain { cur_label, out } => {
                let depth = out.len();
                out.push(TraversedDir {
                    fd: dir,
                    label: cur_label.clone(),
                    depth,
                    created_child: created,
                });
                let comp_str = String::from_utf8_lossy(comp);
                if cur_label == "." {
                    *cur_label = comp_str.into_owned();
                } else {
                    cur_label.push('/');
                    cur_label.push_str(&comp_str);
                }
            }
        }
        dir = next;
    }
    Ok(Some(dir))
}

fn open_or_create_parent_chain(
    root: &Path,
    parents: &[&[u8]],
    full_label: &[u8],
) -> Result<(Vec<TraversedDir>, OwnedFd, String), String> {
    let mut ancestors = Vec::with_capacity(parents.len());
    let parent_fd = open_or_create_parent_dir_with_tracker(
        root,
        parents,
        true,
        full_label,
        CreatedParentTracker::Chain {
            cur_label: ".".to_string(),
            out: &mut ancestors,
        },
    )?
    .ok_or_else(|| "missing parent directory".to_string())?;
    let leaf_parent_label = if parents.is_empty() {
        ".".to_string()
    } else {
        parents
            .iter()
            .map(|p| String::from_utf8_lossy(p))
            .collect::<Vec<_>>()
            .join("/")
    };
    Ok((ancestors, parent_fd, leaf_parent_label))
}

enum DirHandle<'a> {
    Borrowed(BorrowedFd<'a>),
    Owned(OwnedFd),
}

impl AsFd for DirHandle<'_> {
    fn as_fd(&self) -> BorrowedFd<'_> {
        match self {
            DirHandle::Borrowed(fd) => *fd,
            DirHandle::Owned(fd) => fd.as_fd(),
        }
    }
}

fn open_or_create_parent_dir_from_fd<'a>(
    root_fd: &'a impl AsFd,
    parents: &[&[u8]],
    create_missing: bool,
    full_label: &[u8],
) -> Result<Option<DirHandle<'a>>, String> {
    let mut dir = DirHandle::Borrowed(root_fd.as_fd());
    for &comp in parents {
        let c_comp = to_c_path(comp)?;
        let next = match sys::openat_dir_nofollow(&dir, &c_comp) {
            Ok(next) => next,
            Err(err) => {
                let raw = err.raw_os_error().unwrap_or(0);
                if err.kind() == io::ErrorKind::NotFound {
                    if !create_missing {
                        return Ok(None);
                    }
                    match sys::mkdirat(&dir, &c_comp, 0o777) {
                        Ok(()) => {}
                        Err(mk_err) if mk_err.kind() == io::ErrorKind::AlreadyExists => {}
                        Err(mk_err) => {
                            return Err(format!(
                                "create parent directory for '{}': {mk_err}",
                                String::from_utf8_lossy(full_label)
                            ));
                        }
                    }
                    sys::openat_dir_nofollow(&dir, &c_comp).map_err(|retry_err| {
                        format!(
                            "refusing symlinked or non-directory parent for '{}': {retry_err}",
                            String::from_utf8_lossy(full_label)
                        )
                    })?
                } else if raw == libc::ELOOP || raw == libc::ENOTDIR {
                    return Err(format!(
                        "refusing symlinked or non-directory parent for '{}': {err}",
                        String::from_utf8_lossy(full_label)
                    ));
                } else {
                    return Err(format!(
                        "open parent directory for '{}': {err}",
                        String::from_utf8_lossy(full_label)
                    ));
                }
            }
        };
        dir = DirHandle::Owned(next);
    }
    Ok(Some(dir))
}

fn remove_entry_at(parent_fd: &impl AsFd, c_leaf: &CStr) -> io::Result<bool> {
    let Some(kind) = sys::fstatat_nofollow(parent_fd, c_leaf)? else {
        return Ok(false);
    };
    let remove_dir = kind == EntryKind::Dir;
    if let Err(err) = sys::unlinkat(parent_fd, c_leaf, remove_dir) {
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
        let c_comp = to_c_path(comp)?;
        let kind = sys::fstatat_nofollow(&dir, &c_comp).map_err(|e| {
            format!(
                "inspect parent directory for '{}': {e}",
                String::from_utf8_lossy(rela_path)
            )
        })?;
        let Some(kind) = kind else {
            return Ok(());
        };
        if kind == EntryKind::Symlink {
            if scheduled_deletes.contains(prefix.as_slice()) {
                return Ok(());
            }
            return Err(format!(
                "refusing symlinked parent directory '{}' for '{}'",
                String::from_utf8_lossy(&prefix),
                String::from_utf8_lossy(rela_path)
            ));
        }
        if kind != EntryKind::Dir {
            if scheduled_deletes.contains(prefix.as_slice()) {
                return Ok(());
            }
            return Err(format!(
                "refusing non-directory parent '{}' for '{}'",
                String::from_utf8_lossy(&prefix),
                String::from_utf8_lossy(rela_path)
            ));
        }
        dir = sys::openat_dir_nofollow(&dir, &c_comp).map_err(|err| {
            format!(
                "refusing symlinked or non-directory parent '{}' for '{}': {err}",
                String::from_utf8_lossy(&prefix),
                String::from_utf8_lossy(rela_path)
            )
        })?;
    }
    Ok(())
}

/// Write a regular file under an already-opened worktree root directory
/// descriptor `root_fd` at slash-separated `rela_path` without ever traversing
/// symlinked parent directories or `.git` components, returning the created
/// file's `fstat` metadata captured from the open descriptor after writing data
/// and applying permissions.
pub fn write_worktree_file_at(
    root_fd: &impl AsFd,
    rela_path: &[u8],
    data: &[u8],
    replace: bool,
    perm_mode: Option<u32>,
) -> Result<Metadata, String> {
    let parts = validate_worktree_rel_path(rela_path)?;
    let (&leaf, parents) = parts.split_last().unwrap();
    let parent_fd = open_or_create_parent_dir_from_fd(root_fd, parents, true, rela_path)?
        .ok_or_else(|| "missing parent directory".to_string())?;
    let c_leaf = to_c_path(leaf)?;
    if replace {
        remove_entry_at(&parent_fd, &c_leaf)
            .map_err(|e| format!("replace '{}': {e}", String::from_utf8_lossy(rela_path)))?;
    }
    let mut file = sys::openat_create_excl_nofollow(&parent_fd, &c_leaf, 0o666)
        .map_err(|e| format!("create '{}': {e}", String::from_utf8_lossy(rela_path)))?;
    let write_res = (|| -> Result<Metadata, String> {
        file.write_all(data)
            .map_err(|e| format!("write '{}': {e}", String::from_utf8_lossy(rela_path)))?;
        if let Some(mode) = perm_mode {
            file.set_permissions(fs::Permissions::from_mode(mode))
                .map_err(|e| format!("chmod '{}': {e}", String::from_utf8_lossy(rela_path)))?;
        }
        file.metadata()
            .map_err(|e| format!("stat '{}': {e}", String::from_utf8_lossy(rela_path)))
    })();
    drop(file);
    match write_res {
        Ok(meta) => Ok(meta),
        Err(e) => {
            let _ = sys::unlinkat(&parent_fd, &c_leaf, false);
            Err(e)
        }
    }
}

/// Write a regular file under `root` at slash-separated `rela_path` without
/// ever traversing symlinked parent directories or `.git` components, returning
/// the created file's `fstat` metadata captured from the open descriptor after
/// writing data and applying permissions.
pub fn write_worktree_file(
    root: &Path,
    rela_path: &[u8],
    data: &[u8],
    replace: bool,
    perm_mode: Option<u32>,
) -> Result<Metadata, String> {
    let root_fd = open_worktree_root_dir(root)?;
    write_worktree_file_at(&root_fd, rela_path, data, replace, perm_mode)
}

/// Durable variant of [`write_worktree_file`] that installs the file
/// atomically per ADR-0010 from a private (`0o700`) staging directory inside
/// the verified `parent_fd` while keeping the synced file descriptor open to
/// pin and verify its `(dev, ino)` source identity across publication.
///
/// When `replace == false`, prefers an atomic no-replace rename
/// (`renameatx_np(..., RENAME_EXCL)` on macOS, `renameat2(..., RENAME_NOREPLACE)`
/// on Linux) so hard links are not required on supported filesystems, falling
/// back to `linkat` only when no-replace rename is unsupported and failing
/// closed (never partial-copying) if neither is supported. Always cleans up
/// staging entries and returns touched directories in bottom-up order (the
/// file's parent directory followed by any parent directory in which a missing
/// subdirectory was created). Callers needing pinned directory-descriptor sync
/// and destination-binding verification before dependent deletes should use
/// [`WorktreeDurableBatch`].
pub fn write_worktree_file_durable(
    root: &Path,
    rela_path: &[u8],
    data: &[u8],
    replace: bool,
    perm_mode: Option<u32>,
) -> Result<Vec<PathBuf>, String> {
    let parts = validate_worktree_rel_path(rela_path)?;
    let (&leaf, parents) = parts.split_last().unwrap();
    let mut created_parents = Vec::new();
    let parent_fd = open_or_create_parent_dir_with_tracker(
        root,
        parents,
        true,
        rela_path,
        CreatedParentTracker::Paths {
            cur_path: root.to_path_buf(),
            out: &mut created_parents,
        },
    )?
    .ok_or_else(|| "missing parent directory".to_string())?;
    let c_leaf = to_c_path(leaf)?;
    let label = format!("'{}'", String::from_utf8_lossy(rela_path));
    publish_staged_file_at(&parent_fd, &c_leaf, data, replace, perm_mode, &label)?;

    let mut leaf_parent = root.to_path_buf();
    for &comp in parents {
        leaf_parent.push(OsStr::from_bytes(comp));
    }
    let mut touched_dirs = Vec::with_capacity(created_parents.len() + 1);
    touched_dirs.push(leaf_parent);
    touched_dirs.extend(created_parents.into_iter().rev());
    Ok(touched_dirs)
}

/// Preflight that each distinct real destination parent directory (or deepest
/// existing ancestor when missing intermediate subdirectories have not yet been
/// created) for `create_only_paths` under `root` permits durable atomic
/// create-only file publication (atomic no-replace rename or hard-link
/// publication from protected staging directly into that parent directory)
/// without creating missing subdirectories or mutating any target path.
///
/// Deduplicates probes by pinned directory `(dev, ino)` identity rather than
/// `st_dev` alone so per-directory permissions, ACLs, bind mounts, or policy
/// refusals are verified at every distinct destination parent before advancing
/// a Git ref or removing archive sources.
pub fn preflight_worktree_durable_create_only(
    root: &Path,
    create_only_paths: &[&[u8]],
) -> Result<(), String> {
    if create_only_paths.is_empty() {
        return Ok(());
    }
    let mut probed_dirs: HashMap<FileIdentity, OwnedFd> = HashMap::new();
    for &rela_path in create_only_paths {
        let parts = validate_worktree_rel_path(rela_path)?;
        let parents = &parts[..parts.len() - 1];
        let mut dir = open_worktree_root_dir(root)?;
        for &comp in parents {
            let c_comp = to_c_path(comp)?;
            match sys::openat_dir_nofollow(&dir, &c_comp) {
                Ok(next) => dir = next,
                Err(err) if err.kind() == io::ErrorKind::NotFound => break,
                Err(err) if matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) => {
                    return Err(format!(
                        "refusing symlinked or non-directory parent for '{}': {err}",
                        String::from_utf8_lossy(rela_path)
                    ));
                }
                Err(err) => {
                    return Err(format!(
                        "open parent directory for '{}': {err}",
                        String::from_utf8_lossy(rela_path)
                    ));
                }
            }
        }
        let dir_stat = sys::fstatat_stat_nofollow(&dir, c".")
            .map_err(|e| {
                format!(
                    "inspect parent directory for '{}': {e}",
                    String::from_utf8_lossy(rela_path)
                )
            })?
            .ok_or_else(|| {
                format!(
                    "inspect parent directory for '{}': missing",
                    String::from_utf8_lossy(rela_path)
                )
            })?;
        let dir_id = FileIdentity {
            dev: dir_stat.dev,
            ino: dir_stat.ino,
        };
        if probed_dirs.contains_key(&dir_id) {
            continue;
        }
        probe_durable_create_only_at(&dir, &format!("'{}'", String::from_utf8_lossy(rela_path)))?;
        probed_dirs.insert(dir_id, dir);
    }
    Ok(())
}

struct StageDirGuard<'a> {
    parent_fd: BorrowedFd<'a>,
    stage_name: CString,
    stage_stat: EntryStat,
    stage_fd: Option<OwnedFd>,
    staged_entries: Vec<CString>,
}

impl<'a> StageDirGuard<'a> {
    fn create(parent_fd: &'a impl AsFd, prefix: &str, label: &str) -> Result<Self, String> {
        let parent_fd = parent_fd.as_fd();
        let pid = std::process::id();
        for _ in 0..64 {
            let suffix =
                random_temp_suffix().map_err(|e| format!("create staging dir for {label}: {e}"))?;
            let candidate = format!("{prefix}{pid}-{suffix}");
            let c_dir = to_c_path(candidate.as_bytes())?;
            match sys::mkdirat(&parent_fd, &c_dir, 0o700) {
                Ok(()) => {
                    let stage_fd = match sys::openat_dir_nofollow(&parent_fd, &c_dir) {
                        Ok(fd) => fd,
                        Err(e) => {
                            let _ = sys::unlinkat(&parent_fd, &c_dir, true);
                            return Err(format!("open staging dir for {label}: {e}"));
                        }
                    };
                    let dot_stat = sys::fstatat_stat_nofollow(&stage_fd, c".")
                        .map_err(|e| format!("stat staging dir for {label}: {e}"))?
                        .ok_or_else(|| format!("stat staging dir for {label}: missing"))?;
                    let parent_stat = sys::fstatat_stat_nofollow(&parent_fd, &c_dir)
                        .map_err(|e| format!("verify staging dir for {label}: {e}"))?;
                    if dot_stat.kind != EntryKind::Dir || parent_stat != Some(dot_stat) {
                        return Err(format!("staging dir identity changed for {label}"));
                    }
                    return Ok(Self {
                        parent_fd,
                        stage_name: c_dir,
                        stage_stat: dot_stat,
                        stage_fd: Some(stage_fd),
                        staged_entries: Vec::new(),
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("create staging dir for {label}: {e}")),
            }
        }
        Err(format!(
            "create staging dir for {label}: failed to allocate unique directory name"
        ))
    }

    fn fd(&self) -> &OwnedFd {
        self.stage_fd.as_ref().expect("stage_fd is live until drop")
    }

    fn track_entry(&mut self, name: CString) {
        self.staged_entries.push(name);
    }
}

impl Drop for StageDirGuard<'_> {
    fn drop(&mut self) {
        if let Some(stage_fd) = self.stage_fd.take() {
            for name in self.staged_entries.iter().rev() {
                let _ = remove_entry_at(&stage_fd, name);
            }
            let owned_now = sys::fstatat_stat_nofollow(&self.parent_fd, &self.stage_name)
                .ok()
                .flatten()
                == Some(self.stage_stat);
            if owned_now {
                match sys::unlinkat(&self.parent_fd, &self.stage_name, true) {
                    Ok(()) => {
                        drop(stage_fd);
                        return;
                    }
                    Err(err) if err.raw_os_error() == Some(libc::EBUSY) => {
                        drop(stage_fd);
                        if sys::fstatat_stat_nofollow(&self.parent_fd, &self.stage_name)
                            .ok()
                            .flatten()
                            == Some(self.stage_stat)
                        {
                            let _ = sys::unlinkat(&self.parent_fd, &self.stage_name, true);
                        }
                        return;
                    }
                    Err(_) => {}
                }
            }
            drop(stage_fd);
        }
    }
}

/// Exclusively acquired lock file anchored to a pinned directory descriptor.
///
/// Keeps its open descriptor alive so the kernel cannot reclaim or reuse its
/// `(dev, ino)` identity, and verifies live lock ownership before every unlink
/// so cleanup never removes an unowned lock entry.
pub(crate) struct OwnedLockFile<'a> {
    dir_fd: BorrowedFd<'a>,
    name: &'static CStr,
    file: Option<File>,
    expected_id: FileIdentity,
    active: bool,
}

impl<'a> OwnedLockFile<'a> {
    pub(crate) fn acquire(
        dir_fd: &'a impl AsFd,
        name: &'static CStr,
        mode: u32,
        context: &str,
    ) -> Result<Self, String> {
        let dir_fd = dir_fd.as_fd();
        let file = sys::openat_create_excl_nofollow(&dir_fd, name, mode)
            .map_err(|e| format!("{context}: {e}"))?;
        let meta = file
            .metadata()
            .map_err(|e| format!("{context}: stat lock file: {e}"))?;
        if !meta.file_type().is_file() {
            return Err(format!("{context}: lock entry is not a regular file"));
        }
        let expected_id = FileIdentity::from_metadata(&meta);
        Ok(Self {
            dir_fd,
            name,
            file: Some(file),
            expected_id,
            active: true,
        })
    }

    pub(crate) fn verify_owned(&self, context: &str) -> Result<(), String> {
        let Some(file) = self.file.as_ref() else {
            return Err(format!("{context}: lock descriptor already closed"));
        };
        let live_meta = file
            .metadata()
            .map_err(|e| format!("{context}: stat lock descriptor: {e}"))?;
        if !live_meta.file_type().is_file()
            || FileIdentity::from_metadata(&live_meta) != self.expected_id
        {
            return Err(format!("{context}: lock descriptor identity mismatch"));
        }
        let Some(st) = sys::fstatat_stat_nofollow(&self.dir_fd, self.name)
            .map_err(|e| format!("{context}: inspect lock identity: {e}"))?
        else {
            return Err(format!("{context}: lock entry disappeared"));
        };
        if st.kind != EntryKind::File
            || (FileIdentity {
                dev: st.dev,
                ino: st.ino,
            }) != self.expected_id
        {
            return Err(format!("{context}: lock identity mismatch"));
        }
        Ok(())
    }

    pub(crate) fn release(mut self, context: &str) -> Result<(), String> {
        let verify_res = self.verify_owned(context);
        self.active = false;
        verify_res?;
        let unlink_res =
            sys::unlinkat(&self.dir_fd, self.name, false).map_err(|e| format!("{context}: {e}"));
        drop(self.file.take());
        unlink_res
    }
}

impl Drop for OwnedLockFile<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        if self.verify_owned("cleanup lock").is_ok() {
            let _ = sys::unlinkat(&self.dir_fd, self.name, false);
        }
        drop(self.file.take());
    }
}

fn is_rename_noreplace_unsupported(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(raw)
            if raw == libc::ENOSYS
                || raw == libc::EINVAL
                || raw == libc::EOPNOTSUPP
                || raw == libc::ENOTSUP
    )
}

fn is_linkat_unsupported(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(raw)
            if raw == libc::ENOSYS
                || raw == libc::EOPNOTSUPP
                || raw == libc::ENOTSUP
                || raw == libc::EPERM
                || raw == libc::EINVAL
                || raw == libc::EMLINK
    )
}

fn verify_entry_identity(
    dir_fd: &impl AsFd,
    name: &CStr,
    expected: FileIdentity,
    context: &str,
) -> Result<(), String> {
    let Some(st) = sys::fstatat_stat_nofollow(dir_fd, name)
        .map_err(|e| format!("{context}: inspect identity: {e}"))?
    else {
        return Err(format!("{context}: entry disappeared before verification"));
    };
    if st.kind != EntryKind::File
        || (FileIdentity {
            dev: st.dev,
            ino: st.ino,
        }) != expected
    {
        return Err(format!("{context}: source identity mismatch"));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod publish_test_seam {
    use std::cell::RefCell;
    use std::ffi::CStr;
    use std::io;
    use std::os::fd::BorrowedFd;

    pub(crate) type BeforePublishHook =
        Box<dyn FnMut(BorrowedFd<'_>, &CStr, BorrowedFd<'_>, &CStr)>;
    pub(crate) type RenameNoreplaceHook =
        Box<dyn FnMut(BorrowedFd<'_>, &CStr, BorrowedFd<'_>, &CStr) -> io::Result<()>>;
    pub(crate) type LinkatHook =
        Box<dyn FnMut(BorrowedFd<'_>, &CStr, BorrowedFd<'_>, &CStr) -> io::Result<()>>;
    pub(crate) type SyncDirHook = Box<dyn FnMut(BorrowedFd<'_>, &str) -> io::Result<()>>;
    pub(crate) type BeforeVerifyHook = Box<dyn FnMut()>;

    #[derive(Default)]
    pub(crate) struct PublishTestHooks {
        pub(crate) before_publish: Option<BeforePublishHook>,
        pub(crate) renameat_noreplace: Option<RenameNoreplaceHook>,
        pub(crate) linkat: Option<LinkatHook>,
        pub(crate) sync_dir: Option<SyncDirHook>,
        pub(crate) before_verify_published: Option<BeforeVerifyHook>,
    }

    thread_local! {
        static HOOKS: RefCell<Option<PublishTestHooks>> = const { RefCell::new(None) };
    }

    pub(crate) struct PublishTestGuard {
        prev: Option<PublishTestHooks>,
    }

    impl Drop for PublishTestGuard {
        fn drop(&mut self) {
            HOOKS.with(|slot| {
                *slot.borrow_mut() = self.prev.take();
            });
        }
    }

    pub(crate) fn install(hooks: PublishTestHooks) -> PublishTestGuard {
        let prev = HOOKS.with(|slot| slot.borrow_mut().replace(hooks));
        PublishTestGuard { prev }
    }

    pub(super) fn run_before_publish(
        stage_fd: BorrowedFd<'_>,
        c_tmp: &CStr,
        parent_fd: BorrowedFd<'_>,
        c_leaf: &CStr,
    ) {
        HOOKS.with(|slot| {
            if let Some(hooks) = slot.borrow_mut().as_mut() {
                if let Some(cb) = hooks.before_publish.as_mut() {
                    cb(stage_fd, c_tmp, parent_fd, c_leaf);
                }
            }
        });
    }

    pub(super) fn renameat_noreplace(
        old_dir: BorrowedFd<'_>,
        old_name: &CStr,
        new_dir: BorrowedFd<'_>,
        new_name: &CStr,
    ) -> Option<io::Result<()>> {
        HOOKS.with(|slot| {
            let mut guard = slot.borrow_mut();
            let cb = guard.as_mut()?.renameat_noreplace.as_mut()?;
            Some(cb(old_dir, old_name, new_dir, new_name))
        })
    }

    pub(super) fn linkat(
        old_dir: BorrowedFd<'_>,
        old_name: &CStr,
        new_dir: BorrowedFd<'_>,
        new_name: &CStr,
    ) -> Option<io::Result<()>> {
        HOOKS.with(|slot| {
            let mut guard = slot.borrow_mut();
            let cb = guard.as_mut()?.linkat.as_mut()?;
            Some(cb(old_dir, old_name, new_dir, new_name))
        })
    }

    pub(super) fn sync_dir(dir: BorrowedFd<'_>, label: &str) -> Option<io::Result<()>> {
        HOOKS.with(|slot| {
            let mut guard = slot.borrow_mut();
            let cb = guard.as_mut()?.sync_dir.as_mut()?;
            Some(cb(dir, label))
        })
    }

    pub(super) fn run_before_verify_published() {
        HOOKS.with(|slot| {
            if let Some(hooks) = slot.borrow_mut().as_mut() {
                if let Some(cb) = hooks.before_verify_published.as_mut() {
                    cb();
                }
            }
        });
    }
}

fn run_before_publish_hook(
    stage_fd: &impl AsFd,
    c_tmp: &CStr,
    parent_fd: &impl AsFd,
    c_leaf: &CStr,
) {
    #[cfg(test)]
    publish_test_seam::run_before_publish(stage_fd.as_fd(), c_tmp, parent_fd.as_fd(), c_leaf);
    #[cfg(not(test))]
    let _ = (stage_fd, c_tmp, parent_fd, c_leaf);
}

fn do_sync_dir_fd(file: &File, label: &str) -> Result<(), String> {
    #[cfg(test)]
    if let Some(res) = publish_test_seam::sync_dir(file.as_fd(), label) {
        return res.map_err(|e| format!("sync dir {label}: {e}"));
    }
    file.sync_all()
        .map_err(|e| format!("sync dir {label}: {e}"))
}

pub(crate) fn sync_dir_fd(fd: &impl AsFd, label: &str) -> Result<(), String> {
    let dup = fd
        .as_fd()
        .try_clone_to_owned()
        .map_err(|e| format!("dup dir fd for sync {label}: {e}"))?;
    let file = File::from(dup);
    do_sync_dir_fd(&file, label)
}

fn run_before_verify_published_hook() {
    #[cfg(test)]
    publish_test_seam::run_before_verify_published();
}

fn do_renameat_noreplace(
    old_dir: &impl AsFd,
    old_name: &CStr,
    new_dir: &impl AsFd,
    new_name: &CStr,
) -> io::Result<()> {
    #[cfg(test)]
    if let Some(res) =
        publish_test_seam::renameat_noreplace(old_dir.as_fd(), old_name, new_dir.as_fd(), new_name)
    {
        return res;
    }
    sys::renameat_noreplace(old_dir, old_name, new_dir, new_name)
}

fn do_linkat(
    old_dir: &impl AsFd,
    old_name: &CStr,
    new_dir: &impl AsFd,
    new_name: &CStr,
) -> io::Result<()> {
    #[cfg(test)]
    if let Some(res) =
        publish_test_seam::linkat(old_dir.as_fd(), old_name, new_dir.as_fd(), new_name)
    {
        return res;
    }
    sys::linkat(old_dir, old_name, new_dir, new_name)
}

#[allow(clippy::too_many_arguments)]
fn publish_noreplace_verified_with_guard<V>(
    stage_fd: &impl AsFd,
    c_tmp: &CStr,
    parent_fd: &impl AsFd,
    c_leaf: &CStr,
    staged_file: &File,
    expected_id: FileIdentity,
    label: &str,
    mut verify_before_publish: V,
) -> Result<(), String>
where
    V: FnMut() -> Result<(), String>,
{
    verify_before_publish()?;

    // Keep `staged_file` open across verification and publication so the kernel
    // cannot reclaim or reuse its `(dev, ino)` identity.
    let live_meta = staged_file
        .metadata()
        .map_err(|e| format!("create {label}: stat staged file: {e}"))?;
    if !live_meta.file_type().is_file() || FileIdentity::from_metadata(&live_meta) != expected_id {
        return Err(format!(
            "create {label}: staged descriptor identity mismatch"
        ));
    }
    verify_entry_identity(stage_fd, c_tmp, expected_id, &format!("create {label}"))?;

    match do_renameat_noreplace(stage_fd, c_tmp, parent_fd, c_leaf) {
        Ok(()) => {}
        Err(rename_err) if is_rename_noreplace_unsupported(&rename_err) => {
            verify_before_publish()?;
            verify_entry_identity(stage_fd, c_tmp, expected_id, &format!("create {label}"))?;
            match do_linkat(stage_fd, c_tmp, parent_fd, c_leaf) {
                Ok(()) => {
                    let _ = sys::unlinkat(stage_fd, c_tmp, false);
                }
                Err(link_err) if link_err.kind() == io::ErrorKind::AlreadyExists => {
                    return Err(format!("create {label}: {link_err}"));
                }
                Err(link_err) if is_linkat_unsupported(&link_err) => {
                    return Err(format!(
                        "create {label}: filesystem does not support atomic create-only publication (no-replace rename: {rename_err}; hard link: {link_err})"
                    ));
                }
                Err(link_err) => {
                    return Err(format!("create {label}: {link_err}"));
                }
            }
        }
        Err(rename_err) => {
            return Err(format!("create {label}: {rename_err}"));
        }
    }

    verify_entry_identity(
        parent_fd,
        c_leaf,
        expected_id,
        &format!("verify published {label}"),
    )?;
    Ok(())
}

fn publish_noreplace_verified(
    stage_fd: &impl AsFd,
    c_tmp: &CStr,
    parent_fd: &impl AsFd,
    c_leaf: &CStr,
    staged_file: &File,
    expected_id: FileIdentity,
    label: &str,
) -> Result<(), String> {
    publish_noreplace_verified_with_guard(
        stage_fd,
        c_tmp,
        parent_fd,
        c_leaf,
        staged_file,
        expected_id,
        label,
        || Ok(()),
    )
}

fn publish_staged_file_with_at<F, V>(
    parent_fd: &impl AsFd,
    c_leaf: &CStr,
    replace: bool,
    perm_mode: Option<u32>,
    label: &str,
    write_staged: F,
    mut verify_before_publish: V,
) -> Result<FileIdentity, String>
where
    F: FnOnce(&mut File) -> Result<(), String>,
    V: FnMut() -> Result<(), String>,
{
    let mut stage = StageDirGuard::create(parent_fd, ".task-stage-", label)?;
    let c_tmp = CString::new(".task-staged").expect("static name has no NUL");
    let create_mode = perm_mode.unwrap_or(0o666);
    let mut file = sys::openat_create_excl_nofollow(stage.fd(), &c_tmp, create_mode)
        .map_err(|e| format!("create temp for {label}: {e}"))?;
    stage.track_entry(c_tmp.clone());

    write_staged(&mut file)?;
    if let Some(mode) = perm_mode {
        file.set_permissions(fs::Permissions::from_mode(mode))
            .map_err(|e| format!("chmod temp for {label}: {e}"))?;
    }
    file.sync_all()
        .map_err(|e| format!("sync temp for {label}: {e}"))?;

    let meta = file
        .metadata()
        .map_err(|e| format!("stat temp for {label}: {e}"))?;
    if !meta.file_type().is_file() {
        return Err(format!(
            "stat temp for {label}: staged entry is not a regular file"
        ));
    }
    let expected_id = FileIdentity::from_metadata(&meta);

    run_before_publish_hook(stage.fd(), &c_tmp, parent_fd, c_leaf);

    if replace {
        verify_before_publish()?;
        verify_entry_identity(stage.fd(), &c_tmp, expected_id, &format!("replace {label}"))?;
        sys::renameat(stage.fd(), &c_tmp, parent_fd, c_leaf)
            .map_err(|e| format!("replace {label}: {e}"))?;
        verify_entry_identity(
            parent_fd,
            c_leaf,
            expected_id,
            &format!("verify published {label}"),
        )?;
    } else {
        publish_noreplace_verified_with_guard(
            stage.fd(),
            &c_tmp,
            parent_fd,
            c_leaf,
            &file,
            expected_id,
            label,
            verify_before_publish,
        )?;
    }

    drop(file);
    drop(stage);
    Ok(expected_id)
}

fn publish_staged_file_at(
    parent_fd: &impl AsFd,
    c_leaf: &CStr,
    data: &[u8],
    replace: bool,
    perm_mode: Option<u32>,
    label: &str,
) -> Result<FileIdentity, String> {
    publish_staged_file_with_at(
        parent_fd,
        c_leaf,
        replace,
        perm_mode,
        label,
        |file| {
            file.write_all(data)
                .map_err(|e| format!("write temp for {label}: {e}"))
        },
        || Ok(()),
    )
}

/// Publish a newly created, synced regular file at `c_leaf` inside pinned
/// directory descriptor `parent_fd` from a private (`0o700`) staging directory
/// without replacing an existing target, keeping the synced descriptor open to
/// pin and verify `(dev, ino)` source identity across publication and invoking
/// `verify_before_publish` immediately before each publication attempt.
pub(crate) fn publish_staged_create_only_at<F, V>(
    parent_fd: &impl AsFd,
    c_leaf: &CStr,
    perm_mode: Option<u32>,
    label: &str,
    write_staged: F,
    verify_before_publish: V,
) -> Result<FileIdentity, String>
where
    F: FnOnce(&mut File) -> Result<(), String>,
    V: FnMut() -> Result<(), String>,
{
    publish_staged_file_with_at(
        parent_fd,
        c_leaf,
        false,
        perm_mode,
        label,
        write_staged,
        verify_before_publish,
    )
}

/// A newly created directory descriptor and `(dev, ino)` identity returned by
/// [`create_exclusive_dir_pinned_at`].
///
/// When `ownership_proven` is `true`, the directory was created inside a
/// private (`0o700`) staging directory, pinned by open descriptor before
/// becoming visible, and published atomically via no-replace rename. When
/// `false` (fallback to exclusive `mkdirat` when no-replace rename is
/// unsupported or crosses filesystems), exclusive creation was still enforced,
/// but creation ownership between `mkdirat` and `openat_dir_nofollow` is
/// uncertain.
pub(crate) struct CreatedDirAt {
    pub(crate) dir_fd: OwnedFd,
    pub(crate) stat: EntryStat,
    pub(crate) ownership_proven: bool,
}

/// Failure modes for [`create_exclusive_dir_pinned_at`].
pub(crate) enum CreateExclusiveDirError {
    /// Creation failed before any directory became visible at the target name
    /// (for example on an `AlreadyExists` collision).
    BeforeVisible(String),
    /// A directory became visible at the target name before verification
    /// completed. `owned_stat` is `Some(stat)` only when creation ownership of
    /// `stat` was proven before visibility.
    AfterVisible {
        message: String,
        owned_stat: Option<EntryStat>,
    },
}

/// Exclusively create a new directory at `(target_parent_fd, c_name)` with
/// `mode` and return its pinned directory descriptor and `(dev, ino)` identity.
///
/// Stages the new directory inside a private (`0o700`) staging directory under
/// `stage_parent_fd`, opens and pins its descriptor before publication, and
/// publishes it atomically with `renameat_noreplace` so creation ownership is
/// proven before `(target_parent_fd, c_name)` becomes visible. Falls back to
/// exclusive `mkdirat` only when no-replace rename is unsupported or crosses
/// filesystems (`EXDEV`), marking `ownership_proven = false` so callers retain
/// the directory on error when ownership is uncertain.
pub(crate) fn create_exclusive_dir_pinned_at(
    stage_parent_fd: &impl AsFd,
    target_parent_fd: &impl AsFd,
    c_name: &CStr,
    mode: u32,
    label: &str,
    after_create_before_pin: Option<&dyn Fn() -> Result<(), String>>,
) -> Result<CreatedDirAt, CreateExclusiveDirError> {
    let mut stage = StageDirGuard::create(stage_parent_fd, ".task-dir-stage-", label)
        .map_err(CreateExclusiveDirError::BeforeVisible)?;
    let c_staged = CString::new(".task-staged-dir").expect("static name has no NUL");
    sys::mkdirat(stage.fd(), &c_staged, mode).map_err(|e| {
        CreateExclusiveDirError::BeforeVisible(format!("create staged {label}: {e}"))
    })?;
    stage.track_entry(c_staged.clone());

    let dir_fd = sys::openat_dir_nofollow(stage.fd(), &c_staged)
        .map_err(|e| CreateExclusiveDirError::BeforeVisible(format!("open staged {label}: {e}")))?;
    let stat = match sys::fstatat_stat_nofollow(&dir_fd, c".")
        .map_err(|e| CreateExclusiveDirError::BeforeVisible(format!("stat staged {label}: {e}")))?
    {
        Some(st) if st.kind == EntryKind::Dir => st,
        _ => {
            return Err(CreateExclusiveDirError::BeforeVisible(format!(
                "staged {label} is not a real directory"
            )));
        }
    };
    if sys::fstatat_stat_nofollow(stage.fd(), &c_staged).map_err(|e| {
        CreateExclusiveDirError::BeforeVisible(format!("verify staged {label}: {e}"))
    })? != Some(stat)
    {
        return Err(CreateExclusiveDirError::BeforeVisible(format!(
            "staged {label} identity changed"
        )));
    }

    run_before_publish_hook(stage.fd(), &c_staged, target_parent_fd, c_name);

    let live_stat = match sys::fstatat_stat_nofollow(&dir_fd, c".")
        .map_err(|e| CreateExclusiveDirError::BeforeVisible(format!("stat staged {label}: {e}")))?
    {
        Some(st) if st.kind == EntryKind::Dir => st,
        _ => {
            return Err(CreateExclusiveDirError::BeforeVisible(format!(
                "staged {label} descriptor identity mismatch"
            )));
        }
    };
    if live_stat != stat
        || sys::fstatat_stat_nofollow(stage.fd(), &c_staged).map_err(|e| {
            CreateExclusiveDirError::BeforeVisible(format!("verify staged {label}: {e}"))
        })? != Some(stat)
    {
        return Err(CreateExclusiveDirError::BeforeVisible(format!(
            "staged {label} identity changed"
        )));
    }

    match do_renameat_noreplace(stage.fd(), &c_staged, target_parent_fd, c_name) {
        Ok(()) => {
            drop(stage);
            if let Some(hook) = after_create_before_pin {
                if let Err(message) = hook() {
                    return Err(CreateExclusiveDirError::AfterVisible {
                        message,
                        owned_stat: Some(stat),
                    });
                }
            }
            let post_fd_stat = sys::fstatat_stat_nofollow(&dir_fd, c".").map_err(|e| {
                CreateExclusiveDirError::AfterVisible {
                    message: format!("stat {label}: {e}"),
                    owned_stat: Some(stat),
                }
            })?;
            let post_entry_stat =
                sys::fstatat_stat_nofollow(target_parent_fd, c_name).map_err(|e| {
                    CreateExclusiveDirError::AfterVisible {
                        message: format!("inspect {label}: {e}"),
                        owned_stat: Some(stat),
                    }
                })?;
            if post_fd_stat != Some(stat) || post_entry_stat != Some(stat) {
                return Err(CreateExclusiveDirError::AfterVisible {
                    message: format!("worktree directory identity changed: {label}"),
                    owned_stat: Some(stat),
                });
            }
            Ok(CreatedDirAt {
                dir_fd,
                stat,
                ownership_proven: true,
            })
        }
        Err(rename_err)
            if is_rename_noreplace_unsupported(&rename_err)
                || rename_err.raw_os_error() == Some(libc::EXDEV) =>
        {
            drop(dir_fd);
            drop(stage);
            sys::mkdirat(target_parent_fd, c_name, mode)
                .map_err(|e| CreateExclusiveDirError::BeforeVisible(e.to_string()))?;
            if let Some(hook) = after_create_before_pin {
                if let Err(message) = hook() {
                    return Err(CreateExclusiveDirError::AfterVisible {
                        message,
                        owned_stat: None,
                    });
                }
            }
            let dir_fd = sys::openat_dir_nofollow(target_parent_fd, c_name).map_err(|e| {
                CreateExclusiveDirError::AfterVisible {
                    message: e.to_string(),
                    owned_stat: None,
                }
            })?;
            let stat = match sys::fstatat_stat_nofollow(&dir_fd, c".").map_err(|e| {
                CreateExclusiveDirError::AfterVisible {
                    message: format!("stat {label}: {e}"),
                    owned_stat: None,
                }
            })? {
                Some(st) if st.kind == EntryKind::Dir => st,
                _ => {
                    return Err(CreateExclusiveDirError::AfterVisible {
                        message: format!("{label} is not a real directory"),
                        owned_stat: None,
                    });
                }
            };
            let entry_stat = sys::fstatat_stat_nofollow(target_parent_fd, c_name).map_err(|e| {
                CreateExclusiveDirError::AfterVisible {
                    message: format!("inspect {label}: {e}"),
                    owned_stat: None,
                }
            })?;
            if entry_stat != Some(stat) {
                return Err(CreateExclusiveDirError::AfterVisible {
                    message: format!("worktree directory identity changed: {label}"),
                    owned_stat: None,
                });
            }
            let entries = sys::read_dir_entry_names(&dir_fd).map_err(|e| {
                CreateExclusiveDirError::AfterVisible {
                    message: format!("inspect {label}: {e}"),
                    owned_stat: None,
                }
            })?;
            if !entries.is_empty() {
                return Err(CreateExclusiveDirError::AfterVisible {
                    message: format!("worktree directory identity changed: {label} is not empty"),
                    owned_stat: None,
                });
            }
            Ok(CreatedDirAt {
                dir_fd,
                stat,
                ownership_proven: false,
            })
        }
        Err(rename_err) => {
            drop(dir_fd);
            drop(stage);
            Err(CreateExclusiveDirError::BeforeVisible(
                rename_err.to_string(),
            ))
        }
    }
}

struct ProbeTargetGuard<'a> {
    parent_fd: &'a OwnedFd,
    target_name: Option<CString>,
    expected_id: FileIdentity,
}

impl<'a> ProbeTargetGuard<'a> {
    fn new(parent_fd: &'a OwnedFd, expected_id: FileIdentity) -> Self {
        Self {
            parent_fd,
            target_name: None,
            expected_id,
        }
    }

    fn arm(&mut self, name: CString) {
        self.target_name = Some(name);
    }

    fn cleanup(&mut self, label: &str) -> Result<(), String> {
        let Some(name) = self.target_name.take() else {
            return Ok(());
        };
        if let Ok(Some(st)) = sys::fstatat_stat_nofollow(self.parent_fd, &name) {
            if st.kind == EntryKind::File
                && (FileIdentity {
                    dev: st.dev,
                    ino: st.ino,
                }) == self.expected_id
            {
                match sys::unlinkat(self.parent_fd, &name, false) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => {
                        return Err(format!("cleanup durable probe for {label}: {e}"));
                    }
                }
            }
        }
        Ok(())
    }
}

impl Drop for ProbeTargetGuard<'_> {
    fn drop(&mut self) {
        let _ = self.cleanup("probe");
    }
}

fn allocate_probe_target_name(parent_fd: &OwnedFd, label: &str) -> Result<CString, String> {
    let pid = std::process::id();
    for _ in 0..64 {
        let suffix = random_temp_suffix()
            .map_err(|e| format!("probe durable create-only for {label}: {e}"))?;
        let candidate = format!(".task-probe-{pid}-{suffix}");
        let c_name = to_c_path(candidate.as_bytes())?;
        match sys::fstatat_nofollow(parent_fd, &c_name) {
            Ok(None) => return Ok(c_name),
            Ok(Some(_)) => continue,
            Err(e) => return Err(format!("probe durable create-only for {label}: {e}")),
        }
    }
    Err(format!(
        "probe durable create-only for {label}: failed to allocate unique probe target name"
    ))
}

fn probe_durable_create_only_at(parent_fd: &OwnedFd, label: &str) -> Result<(), String> {
    let mut stage = StageDirGuard::create(parent_fd, ".task-probe-stage-", label)?;
    let c_src = CString::new(".task-probe-src").expect("static name has no NUL");
    let file = sys::openat_create_excl_nofollow(stage.fd(), &c_src, 0o600)
        .map_err(|e| format!("probe durable create-only for {label}: {e}"))?;
    stage.track_entry(c_src.clone());

    let meta = file
        .metadata()
        .map_err(|e| format!("probe durable create-only for {label}: stat: {e}"))?;
    if !meta.file_type().is_file() {
        return Err(format!(
            "probe durable create-only for {label}: staged entry is not a regular file"
        ));
    }
    let expected_id = FileIdentity::from_metadata(&meta);

    let c_dst = allocate_probe_target_name(parent_fd, label)?;
    let mut probe_target = ProbeTargetGuard::new(parent_fd, expected_id);
    probe_target.arm(c_dst.clone());

    publish_noreplace_verified(
        stage.fd(),
        &c_src,
        parent_fd,
        &c_dst,
        &file,
        expected_id,
        label,
    )?;

    probe_target.cleanup(label)?;
    drop(probe_target);
    drop(file);
    drop(stage);
    Ok(())
}

struct PinnedDir {
    file: File,
    label: String,
    depth: usize,
}

struct PublishedBinding {
    rela_path: Vec<u8>,
    parents: Vec<Vec<u8>>,
    leaf: CString,
    parent_id: FileIdentity,
    ancestor_ids: Vec<FileIdentity>,
    file_id: FileIdentity,
    touched_dir_ids: Vec<FileIdentity>,
}

/// Batched durable worktree mutator that retains open descriptors for every
/// directory touched by file publication or removal, deduplicates directory
/// flushes by pinned `(dev, ino)` identity, and verifies live destination
/// bindings before dependent deletes run.
pub struct WorktreeDurableBatch {
    root: PathBuf,
    pinned_dirs: HashMap<FileIdentity, PinnedDir>,
    pending_sync: Vec<FileIdentity>,
    pending_set: HashSet<FileIdentity>,
    synced_dirs: HashSet<FileIdentity>,
    published: Vec<PublishedBinding>,
}

impl WorktreeDurableBatch {
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            pinned_dirs: HashMap::new(),
            pending_sync: Vec::new(),
            pending_set: HashSet::new(),
            synced_dirs: HashSet::new(),
            published: Vec::new(),
        }
    }

    fn pin_dir_fd(
        &mut self,
        dir_fd: OwnedFd,
        label: String,
        depth: usize,
    ) -> Result<FileIdentity, String> {
        let file = File::from(dir_fd);
        let meta = file
            .metadata()
            .map_err(|e| format!("stat dir {label}: {e}"))?;
        if !meta.file_type().is_dir() {
            return Err(format!("expected directory for {label}"));
        }
        let id = FileIdentity::from_metadata(&meta);
        self.pinned_dirs
            .entry(id)
            .and_modify(|pinned| pinned.depth = pinned.depth.max(depth))
            .or_insert(PinnedDir { file, label, depth });
        Ok(id)
    }

    fn record_dir_fd(
        &mut self,
        dir_fd: OwnedFd,
        label: String,
        depth: usize,
    ) -> Result<FileIdentity, String> {
        let id = self.pin_dir_fd(dir_fd, label, depth)?;
        self.synced_dirs.remove(&id);
        if self.pending_set.insert(id) {
            self.pending_sync.push(id);
        }
        Ok(id)
    }

    /// Publish a durable regular file at `rela_path` under the worktree root,
    /// retaining open descriptors for the publication parent directory and all
    /// traversed ancestor directories so subsequent directory syncs flush the
    /// exact directories that received the mutation without reopening pathnames.
    pub fn write_file(
        &mut self,
        rela_path: &[u8],
        data: &[u8],
        replace: bool,
        perm_mode: Option<u32>,
    ) -> Result<(), String> {
        let parts = validate_worktree_rel_path(rela_path)?;
        let (&leaf, parents) = parts.split_last().unwrap();
        let (ancestors, parent_fd, leaf_parent_label) =
            open_or_create_parent_chain(&self.root, parents, rela_path)?;
        let c_leaf = to_c_path(leaf)?;
        let label = format!("'{}'", String::from_utf8_lossy(rela_path));
        let file_id =
            publish_staged_file_at(&parent_fd, &c_leaf, data, replace, perm_mode, &label)?;

        let parent_id = self.record_dir_fd(parent_fd, leaf_parent_label, parents.len())?;
        let mut touched_dir_ids = vec![parent_id];
        let mut ancestor_ids_rev = Vec::with_capacity(ancestors.len() + 1);
        ancestor_ids_rev.push(parent_id);
        for ancestor in ancestors.into_iter().rev() {
            let id = if ancestor.created_child {
                let id = self.record_dir_fd(ancestor.fd, ancestor.label, ancestor.depth)?;
                touched_dir_ids.push(id);
                id
            } else {
                self.pin_dir_fd(ancestor.fd, ancestor.label, ancestor.depth)?
            };
            ancestor_ids_rev.push(id);
        }
        ancestor_ids_rev.reverse();
        let ancestor_ids = ancestor_ids_rev;

        if let Some(existing) = self
            .published
            .iter_mut()
            .find(|b| b.rela_path.as_slice() == rela_path)
        {
            existing.leaf = c_leaf;
            existing.parent_id = parent_id;
            existing.ancestor_ids = ancestor_ids;
            existing.file_id = file_id;
            for dir_id in touched_dir_ids {
                if !existing.touched_dir_ids.contains(&dir_id) {
                    existing.touched_dir_ids.push(dir_id);
                }
            }
        } else {
            self.published.push(PublishedBinding {
                rela_path: rela_path.to_vec(),
                parents: parents.iter().map(|p| p.to_vec()).collect(),
                leaf: c_leaf,
                parent_id,
                ancestor_ids,
                file_id,
                touched_dir_ids,
            });
        }
        Ok(())
    }

    /// Remove a worktree entry at `rela_path` without traversing symlinked
    /// parents or `.git`, recording the pinned parent directory FD for sync
    /// when an entry was actually removed.
    pub fn remove_entry(&mut self, rela_path: &[u8]) -> Result<bool, String> {
        let Some((parent_fd, label, depth)) =
            remove_worktree_entry_with_parent(&self.root, rela_path)?
        else {
            return Ok(false);
        };
        self.record_dir_fd(parent_fd, label, depth)?;
        Ok(true)
    }

    /// Flush every pending touched directory via its retained open descriptor
    /// in deepest-first (bottom-up) depth order, removing each directory from
    /// the pending queue only after its sync succeeds so partial failures
    /// remain resumable.
    pub fn sync_directories(&mut self) -> Result<(), String> {
        self.pending_sync.sort_by(|a, b| {
            let depth_a = self.pinned_dirs.get(a).map_or(0, |p| p.depth);
            let depth_b = self.pinned_dirs.get(b).map_or(0, |p| p.depth);
            depth_b.cmp(&depth_a)
        });
        while let Some(&id) = self.pending_sync.first() {
            let pinned = self
                .pinned_dirs
                .get(&id)
                .ok_or_else(|| "missing pinned directory descriptor for sync".to_string())?;
            do_sync_dir_fd(&pinned.file, &pinned.label)?;
            self.pending_sync.remove(0);
            self.pending_set.remove(&id);
            self.synced_dirs.insert(id);
        }
        Ok(())
    }

    /// Verify that all published destinations have had their touched
    /// directories synced via pinned descriptors and still resolve without
    /// symlinks from the worktree root through the exact pinned ancestor chain
    /// to the synced parent directory and published file `(dev, ino)` identity.
    pub fn verify_published_destinations_synced(&self) -> Result<(), String> {
        if !self.pending_sync.is_empty() {
            return Err(
                "refusing to delete sources before syncing published destination directories"
                    .to_string(),
            );
        }
        if self.published.is_empty() {
            return Ok(());
        }

        let root_file = File::from(open_worktree_root_dir_nofollow(&self.root)?);
        let root_meta = root_file
            .metadata()
            .map_err(|e| format!("stat worktree root {}: {e}", self.root.display()))?;
        if !root_meta.file_type().is_dir() {
            return Err(format!(
                "worktree root {} is not a directory",
                self.root.display()
            ));
        }
        let live_root_id = FileIdentity::from_metadata(&root_meta);

        let mut verified_live_parents: HashMap<Vec<Vec<u8>>, (File, Vec<FileIdentity>)> =
            HashMap::new();

        for binding in &self.published {
            let label = String::from_utf8_lossy(&binding.rela_path);

            for dir_id in &binding.touched_dir_ids {
                if !self.synced_dirs.contains(dir_id) {
                    return Err(format!(
                        "verify published destination '{label}': destination directory was not synced"
                    ));
                }
            }

            let pinned_parent = self.pinned_dirs.get(&binding.parent_id).ok_or_else(|| {
                format!(
                    "verify published destination '{label}': missing pinned publication directory"
                )
            })?;
            verify_entry_identity(
                &pinned_parent.file,
                &binding.leaf,
                binding.file_id,
                &format!("verify published destination '{label}'"),
            )?;

            if binding.parents.is_empty() {
                if binding.ancestor_ids.as_slice() != [live_root_id]
                    || live_root_id != binding.parent_id
                {
                    return Err(format!(
                        "verify published destination '{label}': destination directory identity changed before delete"
                    ));
                }
                verify_entry_identity(
                    &root_file,
                    &binding.leaf,
                    binding.file_id,
                    &format!("verify live published destination '{label}'"),
                )?;
            } else {
                if !verified_live_parents.contains_key(&binding.parents) {
                    let mut cur: Option<File> = None;
                    let mut live_ancestors = Vec::with_capacity(binding.parents.len() + 1);
                    live_ancestors.push(live_root_id);
                    for comp in &binding.parents {
                        let c_comp = to_c_path(comp)?;
                        let next_fd = match &cur {
                            None => sys::openat_dir_nofollow(&root_file, &c_comp),
                            Some(prev) => sys::openat_dir_nofollow(prev, &c_comp),
                        }
                        .map_err(|e| {
                            format!(
                                "verify published destination '{label}': open destination parent: {e}"
                            )
                        })?;
                        let next_file = File::from(next_fd);
                        let next_meta = next_file.metadata().map_err(|e| {
                            format!(
                                "verify published destination '{label}': stat destination parent: {e}"
                            )
                        })?;
                        if !next_meta.file_type().is_dir() {
                            return Err(format!(
                                "verify published destination '{label}': destination parent is not a directory"
                            ));
                        }
                        live_ancestors.push(FileIdentity::from_metadata(&next_meta));
                        cur = Some(next_file);
                    }
                    let live_parent = cur.expect("non-empty parents produces live_parent");
                    verified_live_parents
                        .insert(binding.parents.clone(), (live_parent, live_ancestors));
                }
                let (live_parent, live_ancestors) = &verified_live_parents[&binding.parents];
                if *live_ancestors != binding.ancestor_ids
                    || live_ancestors.last().copied() != Some(binding.parent_id)
                {
                    return Err(format!(
                        "verify published destination '{label}': destination directory identity changed before delete"
                    ));
                }
                verify_entry_identity(
                    live_parent,
                    &binding.leaf,
                    binding.file_id,
                    &format!("verify live published destination '{label}'"),
                )?;
            }
        }
        Ok(())
    }

    /// Flush all pinned publication directories and verify every intended
    /// destination binding before dependent source deletions run.
    pub fn sync_and_verify_before_deletes(&mut self) -> Result<(), String> {
        self.sync_directories()?;
        run_before_verify_published_hook();
        self.verify_published_destinations_synced()?;
        Ok(())
    }
}

fn create_temp_file_at(
    parent_fd: &OwnedFd,
    prefix: &str,
    data: &[u8],
    perm_mode: Option<u32>,
    label: &str,
) -> Result<CString, String> {
    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let create_mode = perm_mode.unwrap_or(0o666);

    let mut opened = None;
    for _ in 0..64 {
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = format!("{prefix}{pid}-{nanos}-{seq}");
        let c_tmp = to_c_path(candidate.as_bytes())?;
        match sys::openat_create_excl_nofollow(parent_fd, &c_tmp, create_mode) {
            Ok(file) => {
                opened = Some((c_tmp, file));
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("create temp for {label}: {e}")),
        }
    }
    let (c_tmp, mut file) = opened
        .ok_or_else(|| format!("create temp for {label}: failed to allocate unique filename"))?;

    let write_res = (|| -> Result<(), String> {
        file.write_all(data)
            .map_err(|e| format!("write temp for {label}: {e}"))?;
        if let Some(mode) = perm_mode {
            file.set_permissions(fs::Permissions::from_mode(mode))
                .map_err(|e| format!("chmod temp for {label}: {e}"))?;
        }
        file.sync_all()
            .map_err(|e| format!("sync temp for {label}: {e}"))?;
        Ok(())
    })();
    drop(file);
    if let Err(e) = write_res {
        let _ = sys::unlinkat(parent_fd, &c_tmp, false);
        return Err(e);
    }
    Ok(c_tmp)
}

/// Atomically write or replace a regular file under `root` at slash-separated
/// `rela_path` without ever traversing symlinked parent directories or `.git`
/// components (ADR-0008).
///
/// Walks and creates missing parent directories via `openat(O_DIRECTORY |
/// O_NOFOLLOW)`, creates and `sync_all()`s a temporary file via
/// `openat_create_excl_nofollow` inside the verified `parent_fd`, calls
/// `renameat` within `parent_fd`, and fsyncs `parent_fd` (and any newly created
/// ancestor directory FDs bottom-up) per ADR-0010.
pub fn atomic_replace_worktree_file(
    root: &Path,
    rela_path: &[u8],
    data: &[u8],
    perm_mode: Option<u32>,
) -> Result<(), String> {
    let parts = validate_worktree_rel_path(rela_path)?;
    let (&leaf, parents) = parts.split_last().unwrap();
    let mut created_parent_fds = Vec::new();
    let parent_fd = open_or_create_parent_dir_with_tracker(
        root,
        parents,
        true,
        rela_path,
        CreatedParentTracker::Fds(&mut created_parent_fds),
    )?
    .ok_or_else(|| "missing parent directory".to_string())?;
    let c_leaf = to_c_path(leaf)?;
    let label = format!("'{}'", String::from_utf8_lossy(rela_path));
    publish_staged_file_at(&parent_fd, &c_leaf, data, true, perm_mode, &label)?;

    File::from(parent_fd)
        .sync_all()
        .map_err(|e| format!("sync parent dir for {label}: {e}"))?;
    for ancestor_fd in created_parent_fds.into_iter().rev() {
        File::from(ancestor_fd)
            .sync_all()
            .map_err(|e| format!("sync parent dir for {label}: {e}"))?;
    }
    Ok(())
}

/// Perform a case-/Unicode-aliasing in-directory rename of `source` to
/// `destination` under `root`, anchored strictly to a verified (non-symlink)
/// `parent_fd` so parent-directory symlinks cannot redirect temp files, hard
/// links, unlinks, or directory reads outside the worktree (ADR-0008).
///
/// Writes and fsyncs the replacement contents to a temp file in `parent_fd`,
/// creates a backup hard link of `source` in `parent_fd`, verifies `source`'s
/// `(dev, ino)` identity and regular-file type via `fstatat(AT_SYMLINK_NOFOLLOW)`,
/// vacates `source`, hard-links the temp file to `destination`, verifies the
/// literal destination entry name via `parent_fd`, removes backup/temp links,
/// and fsyncs `parent_fd` (ADR-0010).
pub fn install_worktree_alias_rename(
    root: &Path,
    source: &[u8],
    destination: &[u8],
    content: &[u8],
    perm_mode: Option<u32>,
    expected_src_id: FileIdentity,
) -> Result<(), String> {
    static BACKUP_COUNTER: AtomicU64 = AtomicU64::new(0);

    let src_parts = validate_worktree_rel_path(source)?;
    let dst_parts = validate_worktree_rel_path(destination)?;
    let (&src_leaf, src_parents) = src_parts.split_last().unwrap();
    let (&dst_leaf, dst_parents) = dst_parts.split_last().unwrap();
    if src_parents != dst_parents {
        return Err(format!(
            "alias rename paths must share parent directory: '{}' -> '{}'",
            String::from_utf8_lossy(source),
            String::from_utf8_lossy(destination)
        ));
    }

    let parent_fd =
        open_or_create_parent_dir(root, dst_parents, false, destination)?.ok_or_else(|| {
            format!(
                "inspect rename source {}: parent directory not found",
                String::from_utf8_lossy(source)
            )
        })?;
    let c_src = to_c_path(src_leaf)?;
    let c_dst = to_c_path(dst_leaf)?;
    let src_label = String::from_utf8_lossy(source);
    let dst_label = String::from_utf8_lossy(destination);

    // 1. Write new contents to a unique temporary file in parent_fd and fsync.
    let c_tmp = create_temp_file_at(
        &parent_fd,
        ".task-rename-",
        content,
        perm_mode,
        &format!("rename '{dst_label}'"),
    )?;

    let check_src = |parent_fd: &OwnedFd| -> Result<(), String> {
        let Some(cur_src) = sys::fstatat_stat_nofollow(parent_fd, &c_src)
            .map_err(|e| format!("inspect rename source {src_label}: {e}"))?
        else {
            return Err(format!("inspect rename source {src_label}: not found"));
        };
        if cur_src.kind != EntryKind::File
            || (FileIdentity {
                dev: cur_src.dev,
                ino: cur_src.ino,
            }) != expected_src_id
        {
            return Err(format!("task rename source changed: {src_label}"));
        }
        Ok(())
    };

    // 2. Verify source identity and regular-file type before linking backup.
    if let Err(e) = check_src(&parent_fd) {
        let _ = sys::unlinkat(&parent_fd, &c_tmp, false);
        return Err(e);
    }

    // 3. Link a durable backup of source inside parent_fd before vacating the
    //    aliased slot.
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut c_backup = None;
    for _ in 0..64 {
        let seq = BACKUP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = format!(".task-backup-{pid}-{nanos}-{seq}");
        let c_cand = to_c_path(candidate.as_bytes())?;
        match sys::linkat(&parent_fd, &c_src, &parent_fd, &c_cand) {
            Ok(()) => {
                c_backup = Some(c_cand);
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                let _ = sys::unlinkat(&parent_fd, &c_tmp, false);
                return Err(format!("create rename backup link: {e}"));
            }
        }
    }
    let c_backup = match c_backup {
        Some(name) => name,
        None => {
            let _ = sys::unlinkat(&parent_fd, &c_tmp, false);
            return Err("could not reserve backup name for task rename".to_string());
        }
    };

    // 4. Re-verify source inode, vacate source, and install destination with
    //    exact casing inside parent_fd.
    if let Err(e) = check_src(&parent_fd) {
        let _ = sys::unlinkat(&parent_fd, &c_tmp, false);
        let _ = sys::unlinkat(&parent_fd, &c_backup, false);
        return Err(e);
    }
    if let Err(e) = sys::unlinkat(&parent_fd, &c_src, false) {
        let _ = sys::unlinkat(&parent_fd, &c_tmp, false);
        let _ = sys::unlinkat(&parent_fd, &c_backup, false);
        return Err(format!("remove rename source {src_label}: {e}"));
    }
    if let Err(e) = sys::linkat(&parent_fd, &c_tmp, &parent_fd, &c_dst) {
        let _ = sys::linkat(&parent_fd, &c_backup, &parent_fd, &c_src);
        let _ = sys::unlinkat(&parent_fd, &c_tmp, false);
        let _ = sys::unlinkat(&parent_fd, &c_backup, false);
        return Err(format!("install rename destination {dst_label}: {e}"));
    }
    let _ = sys::unlinkat(&parent_fd, &c_tmp, false);

    // 5. Verify literal destination casing on disk via parent_fd and fsync.
    let exists = sys::read_dir_entry_names(&parent_fd)
        .map(|names| names.iter().any(|n| n.as_bytes() == dst_leaf))
        .map_err(|e| format!("read rename parent directory: {e}"));
    match exists {
        Ok(true) => {
            let _ = sys::unlinkat(&parent_fd, &c_backup, false);
            File::from(parent_fd)
                .sync_all()
                .map_err(|e| format!("sync rename parent directory: {e}"))?;
            Ok(())
        }
        Ok(false) => {
            let _ = sys::unlinkat(&parent_fd, &c_dst, false);
            let _ = sys::linkat(&parent_fd, &c_backup, &parent_fd, &c_src);
            let _ = sys::unlinkat(&parent_fd, &c_backup, false);
            let _ = File::from(parent_fd).sync_all();
            Err(format!(
                "filesystem did not preserve renamed filename case: {dst_label}"
            ))
        }
        Err(e) => {
            let _ = sys::unlinkat(&parent_fd, &c_backup, false);
            Err(e)
        }
    }
}

/// Create a symlink under an already-opened worktree root directory descriptor
/// `root_fd` at slash-separated `rela_path` without ever traversing symlinked
/// parent directories or `.git` components.
pub fn write_worktree_symlink_at(
    root_fd: &impl AsFd,
    rela_path: &[u8],
    target: &[u8],
    replace: bool,
) -> Result<(), String> {
    let parts = validate_worktree_rel_path(rela_path)?;
    let (&leaf, parents) = parts.split_last().unwrap();
    let parent_fd = open_or_create_parent_dir_from_fd(root_fd, parents, true, rela_path)?
        .ok_or_else(|| "missing parent directory".to_string())?;
    let c_leaf = to_c_path(leaf)?;
    let c_target = to_c_path(target).map_err(|e| {
        format!(
            "invalid symlink target '{}': {e}",
            String::from_utf8_lossy(rela_path)
        )
    })?;
    if replace {
        remove_entry_at(&parent_fd, &c_leaf)
            .map_err(|e| format!("replace '{}': {e}", String::from_utf8_lossy(rela_path)))?;
    }
    sys::symlinkat(&c_target, &parent_fd, &c_leaf).map_err(|e| {
        format!(
            "create symlink '{}': {e}",
            String::from_utf8_lossy(rela_path)
        )
    })?;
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
    let root_fd = open_worktree_root_dir(root)?;
    write_worktree_symlink_at(&root_fd, rela_path, target, replace)
}

/// Ensure a real (non-symlink) directory exists at `rela_path` under an
/// already-opened worktree root directory descriptor `root_fd` (used to
/// materialize `Mode::COMMIT` submodule entries as empty directories) without
/// ever traversing symlinked parent directories or `.git` components.
pub fn ensure_worktree_empty_dir_at(
    root_fd: &impl AsFd,
    rela_path: &[u8],
    replace_non_dir: bool,
) -> Result<(), String> {
    let parts = validate_worktree_rel_path(rela_path)?;
    let (&leaf, parents) = parts.split_last().unwrap();
    let parent_fd = open_or_create_parent_dir_from_fd(root_fd, parents, true, rela_path)?
        .ok_or_else(|| "missing parent directory".to_string())?;
    let c_leaf = to_c_path(leaf)?;
    if let Some(kind) = sys::fstatat_nofollow(&parent_fd, &c_leaf).map_err(|e| {
        format!(
            "inspect submodule dir '{}': {e}",
            String::from_utf8_lossy(rela_path)
        )
    })? {
        if kind == EntryKind::Dir {
            return Ok(());
        }
        if !replace_non_dir {
            return Err(format!(
                "create submodule dir '{}': non-directory already exists",
                String::from_utf8_lossy(rela_path)
            ));
        }
        sys::unlinkat(&parent_fd, &c_leaf, false).map_err(|e| {
            format!(
                "replace '{}' with submodule dir: {e}",
                String::from_utf8_lossy(rela_path)
            )
        })?;
    }
    sys::mkdirat(&parent_fd, &c_leaf, 0o777).map_err(|e| {
        format!(
            "create submodule dir '{}': {e}",
            String::from_utf8_lossy(rela_path)
        )
    })?;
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
    let root_fd = open_worktree_root_dir(root)?;
    ensure_worktree_empty_dir_at(&root_fd, rela_path, replace_non_dir)
}

fn remove_worktree_entry_with_parent(
    root: &Path,
    rela_path: &[u8],
) -> Result<Option<(OwnedFd, String, usize)>, String> {
    let parts = validate_worktree_rel_path(rela_path)?;
    let (&leaf, parents) = parts.split_last().unwrap();
    let Some(parent_fd) = open_or_create_parent_dir(root, parents, false, rela_path)? else {
        return Ok(None);
    };
    let c_leaf = to_c_path(leaf)?;
    let removed = remove_entry_at(&parent_fd, &c_leaf)
        .map_err(|e| format!("remove '{}': {e}", String::from_utf8_lossy(rela_path)))?;
    if !removed {
        return Ok(None);
    }
    let label = if parents.is_empty() {
        ".".to_string()
    } else {
        parents
            .iter()
            .map(|p| String::from_utf8_lossy(p))
            .collect::<Vec<_>>()
            .join("/")
    };
    Ok(Some((parent_fd, label, parents.len())))
}

/// Remove a file, symlink, or empty directory at `rela_path` under `root`
/// without ever traversing symlinked parent directories or `.git` components.
pub fn remove_worktree_entry(root: &Path, rela_path: &[u8]) -> Result<bool, String> {
    Ok(remove_worktree_entry_with_parent(root, rela_path)?.is_some())
}

/// Remove an empty directory at `rela_path` under `root` without ever
/// traversing symlinked parent directories or `.git` components, and without
/// unlinking files or symlinks (`unlinkat(..., AT_REMOVEDIR)`).
pub fn remove_worktree_empty_dir(root: &Path, rela_path: &[u8]) -> Result<bool, String> {
    let parts = validate_worktree_rel_path(rela_path)?;
    let (&leaf, parents) = parts.split_last().unwrap();
    let Some(parent_fd) = open_or_create_parent_dir(root, parents, false, rela_path)? else {
        return Ok(false);
    };
    let c_leaf = to_c_path(leaf)?;
    match sys::unlinkat(&parent_fd, &c_leaf, true) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(format!(
            "remove empty dir '{}': {err}",
            String::from_utf8_lossy(rela_path)
        )),
    }
}

/// Remove an empty directory tree at `rela_path` under `root` without ever
/// traversing symlinks, touching `.git` components, or unlinking files or
/// symlinks (uses only `openat(O_DIRECTORY | O_NOFOLLOW)` and
/// `unlinkat(..., AT_REMOVEDIR)`).
///
/// Returns `Ok(true)` if `rela_path` was removed, `Ok(false)` if it did not
/// exist, and `Err(...)` if `rela_path` or any descendant is a non-directory,
/// symlink, `.git`, or non-empty directory.
pub fn remove_worktree_empty_dir_tree(root: &Path, rela_path: &[u8]) -> Result<bool, String> {
    let parts = validate_worktree_rel_path(rela_path)?;
    let (&leaf, parents) = parts.split_last().unwrap();
    let Some(parent_fd) = open_or_create_parent_dir(root, parents, false, rela_path)? else {
        return Ok(false);
    };
    let c_leaf = to_c_path(leaf)?;
    let root_dir_fd = match sys::openat_dir_nofollow(&parent_fd, &c_leaf) {
        Ok(fd) => fd,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(format!(
                "remove empty dir tree '{}': {err}",
                String::from_utf8_lossy(rela_path)
            ));
        }
    };
    let root_names = sys::read_dir_entry_names(&root_dir_fd).map_err(|e| {
        format!(
            "read empty dir tree '{}': {e}",
            String::from_utf8_lossy(rela_path)
        )
    })?;

    struct Frame {
        dir_fd: OwnedFd,
        name_in_parent: CString,
        rel_path: Vec<u8>,
        pending: std::vec::IntoIter<CString>,
    }

    let mut stack = vec![Frame {
        dir_fd: root_dir_fd,
        name_in_parent: c_leaf,
        rel_path: rela_path.to_vec(),
        pending: root_names.into_iter(),
    }];

    while let Some(top) = stack.last_mut() {
        let Some(c_name) = top.pending.next() else {
            let finished = stack.pop().unwrap();
            drop(finished.dir_fd);
            let parent = stack.last().map(|f| &f.dir_fd).unwrap_or(&parent_fd);
            match sys::unlinkat(parent, &finished.name_in_parent, true) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(format!(
                        "remove empty dir '{}': {err}",
                        String::from_utf8_lossy(&finished.rel_path)
                    ));
                }
            }
            continue;
        };

        let mut child_rel = Vec::with_capacity(top.rel_path.len() + 1 + c_name.as_bytes().len());
        child_rel.extend_from_slice(&top.rel_path);
        child_rel.push(b'/');
        child_rel.extend_from_slice(c_name.as_bytes());

        if c_name.as_bytes().eq_ignore_ascii_case(b".git") {
            return Err(format!(
                "refusing unsafe worktree path '{}'",
                String::from_utf8_lossy(&child_rel)
            ));
        }

        let Some(kind) = sys::fstatat_nofollow(&top.dir_fd, &c_name)
            .map_err(|e| format!("inspect '{}': {e}", String::from_utf8_lossy(&child_rel)))?
        else {
            continue;
        };
        if kind != EntryKind::Dir {
            return Err(format!(
                "refusing to remove non-directory entry '{}'",
                String::from_utf8_lossy(&child_rel)
            ));
        }

        let child_fd = match sys::openat_dir_nofollow(&top.dir_fd, &c_name) {
            Ok(fd) => fd,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(format!(
                    "open subdirectory '{}': {err}",
                    String::from_utf8_lossy(&child_rel)
                ));
            }
        };
        let child_names = sys::read_dir_entry_names(&child_fd).map_err(|e| {
            format!(
                "read subdirectory '{}': {e}",
                String::from_utf8_lossy(&child_rel)
            )
        })?;
        stack.push(Frame {
            dir_fd: child_fd,
            name_in_parent: c_name,
            rel_path: child_rel,
            pending: child_names.into_iter(),
        });
    }

    Ok(true)
}

/// Coarse file type returned by `inspect_worktree_entry`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorktreeEntryKind {
    Dir,
    File,
    Symlink,
    Other,
}

impl From<EntryKind> for WorktreeEntryKind {
    fn from(kind: EntryKind) -> Self {
        match kind {
            EntryKind::Dir => Self::Dir,
            EntryKind::File => Self::File,
            EntryKind::Symlink => Self::Symlink,
            EntryKind::Other => Self::Other,
        }
    }
}

/// `lstat`-equivalent metadata for a leaf inspected under a verified parent
/// directory FD anchored at a worktree root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorktreeEntryStat {
    pub kind: WorktreeEntryKind,
    pub dev: u64,
    pub ino: u64,
}

impl From<EntryStat> for WorktreeEntryStat {
    fn from(stat: EntryStat) -> Self {
        Self {
            kind: stat.kind.into(),
            dev: stat.dev,
            ino: stat.ino,
        }
    }
}

/// Outcome of checking whether a worktree directory contains only entries
/// scheduled for deletion (and empty subdirectories).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirCleanliness {
    /// Every non-directory descendant (found recursively without following
    /// symlinks) has its repository-relative path in `scheduled_deletes`, and
    /// no `.git` component was encountered.
    Clean,
    /// An entry was found that is not scheduled for deletion, is a `.git`
    /// component, or swapped away from a directory concurrently.
    Dirty(Vec<u8>),
}

/// An existing worktree leaf anchored to its verified (non-symlink) parent
/// directory FD. Follow-up operations (`open_regular_file`, `read_link`,
/// `is_empty_dir`, `check_dir_only_scheduled_deletes`) run `*at` syscalls
/// directly against `parent_fd`, avoiding path-based parent-symlink TOCTOU
/// windows.
pub struct WorktreeLeaf {
    parent_fd: OwnedFd,
    leaf: CString,
    stat: WorktreeEntryStat,
}

impl WorktreeLeaf {
    pub fn stat(&self) -> WorktreeEntryStat {
        self.stat
    }

    /// Open this leaf as a regular file relative to its verified parent FD
    /// using `O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`, verified with
    /// `fstat`.
    pub fn open_regular_file(&self) -> Result<(File, Metadata), SafeFsError> {
        let file = sys::openat_readonly_nofollow(&self.parent_fd, &self.leaf).map_err(|err| {
            let raw = err.raw_os_error().unwrap_or(0);
            if err.kind() == io::ErrorKind::NotFound {
                return SafeFsError::NotFound;
            }
            if raw == libc::ELOOP
                || raw == libc::EISDIR
                || raw == libc::ENXIO
                || raw == libc::EOPNOTSUPP
            {
                return SafeFsError::NotRegularFile;
            }
            SafeFsError::Io(err)
        })?;
        let meta = file.metadata().map_err(SafeFsError::Io)?;
        if !meta.file_type().is_file() {
            return Err(SafeFsError::NotRegularFile);
        }
        Ok((file, meta))
    }

    /// Read this leaf's symlink target bytes relative to its verified parent FD.
    pub fn read_link(&self) -> io::Result<Vec<u8>> {
        sys::readlinkat(&self.parent_fd, &self.leaf)
    }

    /// Open this leaf as a directory without following symlinks and check
    /// whether it contains any entries other than `.` and `..`.
    pub fn is_empty_dir(&self) -> io::Result<bool> {
        let dir_fd = sys::openat_dir_nofollow(&self.parent_fd, &self.leaf)?;
        sys::dir_fd_is_empty(dir_fd)
    }

    /// Recursively verify without following symlinks that every non-directory
    /// entry inside this directory leaf belongs to `scheduled_deletes` and that
    /// no `.git` component exists inside the subtree.
    pub fn check_dir_only_scheduled_deletes(
        &self,
        rela_path: &[u8],
        scheduled_deletes: &std::collections::HashSet<&[u8]>,
    ) -> io::Result<DirCleanliness> {
        let root_dir_fd = match sys::openat_dir_nofollow(&self.parent_fd, &self.leaf) {
            Ok(fd) => fd,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(DirCleanliness::Clean);
            }
            Err(err) if matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) => {
                return Ok(DirCleanliness::Dirty(rela_path.to_vec()));
            }
            Err(err) => return Err(err),
        };
        let root_names = sys::read_dir_entry_names(&root_dir_fd)?;

        struct Frame {
            dir_fd: OwnedFd,
            rel_path: Vec<u8>,
            pending: std::vec::IntoIter<CString>,
        }

        let mut stack = vec![Frame {
            dir_fd: root_dir_fd,
            rel_path: rela_path.to_vec(),
            pending: root_names.into_iter(),
        }];

        while let Some(top) = stack.last_mut() {
            let Some(c_name) = top.pending.next() else {
                stack.pop();
                continue;
            };

            let name_bytes = c_name.as_bytes();
            let mut child_rel = Vec::with_capacity(top.rel_path.len() + 1 + name_bytes.len());
            child_rel.extend_from_slice(&top.rel_path);
            child_rel.push(b'/');
            child_rel.extend_from_slice(name_bytes);

            if name_bytes.eq_ignore_ascii_case(b".git") {
                return Ok(DirCleanliness::Dirty(child_rel));
            }

            let Some(kind) = sys::fstatat_nofollow(&top.dir_fd, &c_name)? else {
                continue;
            };
            match kind {
                EntryKind::Dir => {
                    let child_fd = match sys::openat_dir_nofollow(&top.dir_fd, &c_name) {
                        Ok(fd) => fd,
                        Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                        Err(err)
                            if matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) =>
                        {
                            return Ok(DirCleanliness::Dirty(child_rel));
                        }
                        Err(err) => return Err(err),
                    };
                    let child_names = sys::read_dir_entry_names(&child_fd)?;
                    stack.push(Frame {
                        dir_fd: child_fd,
                        rel_path: child_rel,
                        pending: child_names.into_iter(),
                    });
                }
                EntryKind::File | EntryKind::Symlink | EntryKind::Other => {
                    if !scheduled_deletes.contains(child_rel.as_slice()) {
                        return Ok(DirCleanliness::Dirty(child_rel));
                    }
                }
            }
        }

        Ok(DirCleanliness::Clean)
    }
}

/// Inspect `rela_path` under `root` by walking every parent component with
/// `O_DIRECTORY | O_NOFOLLOW` and `fstatat(..., AT_SYMLINK_NOFOLLOW)` on the
/// leaf.
///
/// Returns `Ok(None)` when a parent component or the leaf does not exist, or
/// when a non-directory/symlink parent prefix is listed in `scheduled_deletes`
/// (in which case the symlink is never traversed). Refuses any other symlinked
/// or non-directory parent component.
pub fn inspect_worktree_entry(
    root: &Path,
    rela_path: &[u8],
    scheduled_deletes: &std::collections::HashSet<&[u8]>,
) -> Result<Option<WorktreeLeaf>, String> {
    let parts = validate_worktree_rel_path(rela_path)?;
    let (&leaf, parents) = parts.split_last().unwrap();
    let mut dir = open_worktree_root_dir(root)?;
    let mut prefix = Vec::new();
    for &comp in parents {
        if !prefix.is_empty() {
            prefix.push(b'/');
        }
        prefix.extend_from_slice(comp);
        let c_comp = to_c_path(comp)?;
        match sys::openat_dir_nofollow(&dir, &c_comp) {
            Ok(next) => {
                dir = next;
            }
            Err(err) => {
                let raw = err.raw_os_error().unwrap_or(0);
                if err.kind() == io::ErrorKind::NotFound {
                    return Ok(None);
                }
                if raw == libc::ELOOP || raw == libc::ENOTDIR {
                    if scheduled_deletes.contains(prefix.as_slice()) {
                        return Ok(None);
                    }
                    return Err(format!(
                        "refusing symlinked or non-directory parent '{}' for '{}': {err}",
                        String::from_utf8_lossy(&prefix),
                        String::from_utf8_lossy(rela_path)
                    ));
                }
                return Err(format!(
                    "open parent directory for '{}': {err}",
                    String::from_utf8_lossy(rela_path)
                ));
            }
        }
    }
    let c_leaf = to_c_path(leaf)?;
    let Some(stat) = sys::fstatat_stat_nofollow(&dir, &c_leaf)
        .map_err(|e| format!("inspect '{}': {e}", String::from_utf8_lossy(rela_path)))?
    else {
        return Ok(None);
    };
    Ok(Some(WorktreeLeaf {
        parent_fd: dir,
        leaf: c_leaf,
        stat: stat.into(),
    }))
}

const WORKTREE_RULE_FILES: [&CStr; 2] = [c".gitignore", c".gitattributes"];

fn preflight_worktree_rule_file(
    dir_fd: &impl AsFd,
    name: &CStr,
    display_dir: &Path,
) -> Result<(), String> {
    let label = name.to_string_lossy();
    let display_path = display_dir.join(label.as_ref());
    match sys::fstatat_nofollow(dir_fd, name) {
        Ok(None) | Ok(Some(EntryKind::Symlink | EntryKind::Dir)) => return Ok(()),
        Ok(Some(EntryKind::Other)) => {
            return Err(format!(
                "cannot read non-regular Git {label} file: {}",
                display_path.display()
            ));
        }
        Ok(Some(EntryKind::File)) => {}
        Err(err) => {
            return Err(format!(
                "cannot inspect Git {label} file {}: {err}",
                display_path.display()
            ));
        }
    }

    // Re-verify via single non-blocking no-follow open + fstat so a concurrent
    // swap to a symlink, FIFO, socket, or device cannot block or bypass.
    let file = match sys::openat_readonly_nofollow(dir_fd, name) {
        Ok(file) => file,
        Err(err) => {
            let raw = err.raw_os_error().unwrap_or(0);
            if err.kind() == io::ErrorKind::NotFound || raw == libc::ELOOP || raw == libc::EISDIR {
                return Ok(());
            }
            if raw == libc::ENXIO || raw == libc::EOPNOTSUPP {
                return Err(format!(
                    "cannot read non-regular Git {label} file: {}",
                    display_path.display()
                ));
            }
            return Err(format!(
                "cannot read Git {label} file {}: {err}",
                display_path.display()
            ));
        }
    };

    let meta = file.metadata().map_err(|err| {
        format!(
            "cannot inspect Git {label} file {}: {err}",
            display_path.display()
        )
    })?;
    if meta.file_type().is_dir() {
        return Ok(());
    }
    if !meta.file_type().is_file() {
        return Err(format!(
            "cannot read non-regular Git {label} file: {}",
            display_path.display()
        ));
    }
    if meta.len() > MAX_CONFIG_BYTES {
        return Err(format!(
            "cannot read oversized Git {label} file: {} (exceeds {} bytes)",
            display_path.display(),
            MAX_CONFIG_BYTES
        ));
    }
    Ok(())
}

/// Preflight `.gitignore` and `.gitattributes` inside an already-opened
/// worktree directory descriptor `dir_fd` using `fstatat(AT_SYMLINK_NOFOLLOW)`
/// and `openat(O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)` + `fstat`.
///
/// Missing files, symlinks, and directories are ignored (matching Git).
/// FIFOs, sockets, devices, unreadable regular files, and files exceeding
/// `MAX_CONFIG_BYTES` fail closed.
pub(crate) fn preflight_worktree_dir_rules(
    dir_fd: &impl AsFd,
    display_dir: &Path,
) -> Result<(), String> {
    for name in WORKTREE_RULE_FILES {
        preflight_worktree_rule_file(dir_fd, name, display_dir)?;
    }
    Ok(())
}

/// Preflight `.gitignore` and `.gitattributes` in `root` and in every existing
/// ancestor directory of each repository-relative path in `rela_paths`.
///
/// Traverses ancestor directories with `openat(O_DIRECTORY | O_NOFOLLOW | O_NONBLOCK)`
/// anchored at `root`. Missing or non-directory intermediate components stop the
/// walk for that path, while symlinked ancestor directories fail closed so
/// `gix-worktree` cannot follow them into an unpreflighted directory.
pub(crate) fn preflight_worktree_path_ancestors<'a>(
    root: &Path,
    rela_paths: impl IntoIterator<Item = &'a [u8]>,
) -> Result<(), String> {
    let root_fd = open_worktree_root_dir(root)?;
    preflight_worktree_path_ancestors_from_fd(&root_fd, root, rela_paths)
}

/// Preflight `.gitignore` and `.gitattributes` in an already-opened worktree
/// root descriptor `root_fd` and in every existing ancestor directory of each
/// repository-relative path in `rela_paths`.
pub(crate) fn preflight_worktree_path_ancestors_from_fd<'a>(
    root_fd: &impl AsFd,
    display_root: &Path,
    rela_paths: impl IntoIterator<Item = &'a [u8]>,
) -> Result<(), String> {
    preflight_worktree_dir_rules(root_fd, display_root)?;

    let mut active_ancestors: Vec<(Vec<u8>, OwnedFd)> = Vec::new();
    let mut checked_dirs: HashSet<Vec<u8>> = HashSet::new();
    let mut missing_or_nondir: HashSet<Vec<u8>> = HashSet::new();

    'next_path: for rela_path in rela_paths {
        let Some(last_slash) = rela_path.iter().rposition(|&b| b == b'/') else {
            continue;
        };
        let parent_bytes = &rela_path[..last_slash];
        if checked_dirs.contains(parent_bytes) || missing_or_nondir.contains(parent_bytes) {
            continue;
        }

        let parts: Vec<&[u8]> = parent_bytes.split(|&b| b == b'/').collect();
        for &comp in &parts {
            if comp.is_empty() || comp == b"." || comp == b".." || comp.contains(&0) {
                return Err(format!(
                    "refusing unsafe worktree path '{}'",
                    String::from_utf8_lossy(rela_path)
                ));
            }
        }

        let shared = active_ancestors
            .iter()
            .zip(parts.iter())
            .take_while(|((open_comp, _), part)| open_comp.as_slice() == **part)
            .count();
        active_ancestors.truncate(shared);

        let mut cur_rel = Vec::with_capacity(parent_bytes.len());
        let mut cur_full = display_root.to_path_buf();
        for &comp in &parts[..shared] {
            if !cur_rel.is_empty() {
                cur_rel.push(b'/');
            }
            cur_rel.extend_from_slice(comp);
            cur_full.push(OsStr::from_bytes(comp));
        }

        for &comp in &parts[shared..] {
            if !cur_rel.is_empty() {
                cur_rel.push(b'/');
            }
            cur_rel.extend_from_slice(comp);
            cur_full.push(OsStr::from_bytes(comp));

            if missing_or_nondir.contains(&cur_rel) {
                continue 'next_path;
            }

            let c_comp = to_c_path(comp)?;
            let parent_ref = active_ancestors
                .last()
                .map_or(root_fd.as_fd(), |(_, fd)| fd.as_fd());
            match sys::openat_dir_nofollow(&parent_ref, &c_comp) {
                Ok(next_fd) => {
                    if checked_dirs.insert(cur_rel.clone()) {
                        preflight_worktree_dir_rules(&next_fd, &cur_full)?;
                    }
                    active_ancestors.push((comp.to_vec(), next_fd));
                }
                Err(err) => {
                    let raw = err.raw_os_error().unwrap_or(0);
                    if err.kind() == io::ErrorKind::NotFound {
                        missing_or_nondir.insert(cur_rel);
                        continue 'next_path;
                    }
                    if raw == libc::ELOOP {
                        return Err(format!(
                            "refusing symlinked directory while preflighting Git rules: {}",
                            cur_full.display()
                        ));
                    }
                    if raw == libc::ENOTDIR {
                        // On macOS (XNU), `openat(..., O_DIRECTORY | O_NOFOLLOW)`
                        // returns `ENOTDIR` for symlinks instead of `ELOOP`.
                        // Disambiguate with `fstatat(AT_SYMLINK_NOFOLLOW)` so a
                        // symlinked ancestor always fails closed before `gix` can
                        // follow it, while a non-directory entry (regular file)
                        // stops the ancestor walk cleanly.
                        match sys::fstatat_nofollow(&parent_ref, &c_comp) {
                            Ok(Some(EntryKind::Symlink)) => {
                                return Err(format!(
                                    "refusing symlinked directory while preflighting Git rules: {}",
                                    cur_full.display()
                                ));
                            }
                            Ok(Some(EntryKind::Dir)) => {
                                return Err(format!(
                                    "inspect worktree directories: {}: directory changed concurrently",
                                    cur_full.display()
                                ));
                            }
                            Ok(None) | Ok(Some(EntryKind::File | EntryKind::Other)) => {
                                missing_or_nondir.insert(cur_rel);
                                continue 'next_path;
                            }
                            Err(stat_err) => {
                                return Err(format!(
                                    "inspect worktree directories: {}: {stat_err}",
                                    cur_full.display()
                                ));
                            }
                        }
                    }
                    return Err(format!(
                        "inspect worktree directories: {}: {err}",
                        cur_full.display()
                    ));
                }
            }
        }
    }

    Ok(())
}

/// A real directory opened strictly without following any symlinked parent or
/// leaf component, together with its parent directory descriptor, leaf entry
/// name, and verified `(dev, ino)` identities.
pub(crate) struct OpenedDirAt {
    pub(crate) parent_fd: OwnedFd,
    pub(crate) name: CString,
    pub(crate) dir_fd: OwnedFd,
    pub(crate) stat: EntryStat,
    pub(crate) parent_stat: EntryStat,
}

/// A kernel identity-bound directory path tied to an open directory descriptor
/// for the lifetime of the borrow:
/// - Linux: `/proc/self/fd/<fd>`
/// - macOS: `/.vol/<dev>/<ino>`
///
/// Verified via `fstat` on both the source descriptor and an open descriptor on
/// the resolved path so path-based consumers (such as `gix` status walks) stay
/// bound to the pinned directory across concurrent pathname swaps. Fails closed
/// on platforms or filesystems where an identity-bound path cannot be
/// established.
pub(crate) struct PinnedDirPath<'a> {
    path: PathBuf,
    _pin: BorrowedFd<'a>,
}

impl<'a> PinnedDirPath<'a> {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn resolve(dir_fd: &'a impl AsFd, expected_stat: EntryStat) -> io::Result<Self> {
        let candidate = pinned_dir_candidate(dir_fd, expected_stat)?;
        Self::resolve_with_candidate(dir_fd, expected_stat, candidate)
    }

    pub(crate) fn resolve_with_candidate(
        dir_fd: &'a impl AsFd,
        expected_stat: EntryStat,
        candidate: PathBuf,
    ) -> io::Result<Self> {
        if expected_stat.kind != EntryKind::Dir {
            return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
        }
        match sys::fstatat_stat_nofollow(dir_fd, c".")? {
            Some(cur) if cur == expected_stat => {}
            _ => {
                return Err(io::Error::other(
                    "pinned directory descriptor identity changed",
                ));
            }
        }

        #[cfg(target_os = "macos")]
        let flags = libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK;
        #[cfg(not(target_os = "macos"))]
        let flags = libc::O_DIRECTORY | libc::O_NONBLOCK;

        let probe = OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(&candidate)?;
        let probe_fd = OwnedFd::from(probe);
        match sys::fstatat_stat_nofollow(&probe_fd, c".")? {
            Some(cur) if cur == expected_stat => {}
            _ => {
                return Err(io::Error::other("pinned directory path identity mismatch"));
            }
        }

        Ok(Self {
            path: candidate,
            _pin: dir_fd.as_fd(),
        })
    }
}

fn pinned_dir_candidate(dir_fd: &impl AsFd, expected_stat: EntryStat) -> io::Result<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let _ = expected_stat;
        let candidate = PathBuf::from(format!("/proc/self/fd/{}", dir_fd.as_fd().as_raw_fd()));
        let meta = fs::symlink_metadata(&candidate)?;
        if !meta.file_type().is_symlink() {
            return Err(io::Error::other(
                "pinned directory fd path is not a procfs descriptor link",
            ));
        }
        Ok(candidate)
    }
    #[cfg(target_os = "macos")]
    {
        let _ = dir_fd;
        #[allow(clippy::unnecessary_cast)]
        let dev = expected_stat.dev as libc::dev_t;
        Ok(PathBuf::from(format!("/.vol/{dev}/{}", expected_stat.ino)))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (dir_fd, expected_stat);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "pinned directory paths are unsupported on this platform",
        ))
    }
}

/// Walk canonical absolute `path` component-by-component from `/` using
/// `openat(..., O_DIRECTORY | O_NOFOLLOW)` so no symlinked parent or leaf
/// component is ever followed. Returns the parent directory FD, leaf name,
/// opened leaf directory FD, and verified `EntryStat` for both parent and leaf.
pub(crate) fn open_dir_nofollow_from_root(path: &Path) -> io::Result<OpenedDirAt> {
    let raw = path.as_os_str().as_bytes();
    if raw.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "directory path contains NUL byte",
        ));
    }
    if !raw.starts_with(b"/") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "directory path must be absolute",
        ));
    }
    let mut segments: Vec<CString> = Vec::new();
    for seg in raw.split(|&b| b == b'/') {
        if seg.is_empty() {
            continue;
        }
        if seg == b"." || seg == b".." {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "directory path must be canonical",
            ));
        }
        let c_seg = CString::new(seg).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "directory path contains NUL byte",
            )
        })?;
        segments.push(c_seg);
    }
    let Some((leaf, parents)) = segments.split_last() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing root directory without parent",
        ));
    };

    let root_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NONBLOCK)
        .open("/")?;
    let mut cur_fd = OwnedFd::from(root_file);
    for seg in parents {
        cur_fd = sys::openat_dir_search_nofollow(&cur_fd, seg)?;
    }
    let parent_fd = cur_fd;
    let dir_fd = sys::openat_dir_nofollow(&parent_fd, leaf)?;

    let parent_stat = match sys::fstatat_stat_nofollow(&parent_fd, c".")? {
        Some(stat) if stat.kind == EntryKind::Dir => stat,
        _ => return Err(io::Error::from_raw_os_error(libc::ENOTDIR)),
    };
    let dir_stat = match sys::fstatat_stat_nofollow(&dir_fd, c".")? {
        Some(stat) if stat.kind == EntryKind::Dir => stat,
        _ => return Err(io::Error::from_raw_os_error(libc::ENOTDIR)),
    };
    if sys::fstatat_stat_nofollow(&parent_fd, leaf)? != Some(dir_stat) {
        return Err(io::Error::other("directory identity changed"));
    }

    Ok(OpenedDirAt {
        parent_fd,
        name: leaf.clone(),
        dir_fd,
        stat: dir_stat,
        parent_stat,
    })
}

/// Recursively remove directory `root_fd` (named `root_name` under
/// `parent_fd`) strictly through directory file descriptors without following
/// symlinks. Refuses removal if `parent_fd/root_name` does not match
/// `root_stat` before emptying or before unlinking the root directory.
pub(crate) fn remove_dir_all_at(
    parent_fd: &impl AsFd,
    root_name: &CStr,
    root_fd: OwnedFd,
    root_stat: EntryStat,
    identity_changed_msg: &'static str,
) -> io::Result<()> {
    match sys::fstatat_stat_nofollow(parent_fd, root_name)? {
        Some(cur) if cur == root_stat => {}
        _ => return Err(io::Error::other(identity_changed_msg)),
    }

    struct Frame {
        dir_fd: OwnedFd,
        name_in_parent: CString,
        pending: std::vec::IntoIter<CString>,
    }

    let root_names = sys::read_dir_entry_names(&root_fd)?;
    let mut stack = vec![Frame {
        dir_fd: root_fd,
        name_in_parent: root_name.to_owned(),
        pending: root_names.into_iter(),
    }];

    while let Some(top) = stack.last_mut() {
        let Some(c_name) = top.pending.next() else {
            let finished = stack.pop().unwrap();
            drop(finished.dir_fd);
            if stack.is_empty() {
                match sys::fstatat_stat_nofollow(parent_fd, &finished.name_in_parent)? {
                    None => return Ok(()),
                    Some(cur) if cur == root_stat => {}
                    Some(_) => {
                        return Err(io::Error::other(identity_changed_msg));
                    }
                }
            }
            let parent = stack
                .last()
                .map(|f| f.dir_fd.as_fd())
                .unwrap_or_else(|| parent_fd.as_fd());
            match sys::unlinkat(&parent, &finished.name_in_parent, true) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
            continue;
        };

        let Some(kind) = sys::fstatat_nofollow(&top.dir_fd, &c_name)? else {
            continue;
        };
        if kind == EntryKind::Dir {
            let child_fd = match sys::openat_dir_nofollow(&top.dir_fd, &c_name) {
                Ok(fd) => fd,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };
            let child_names = sys::read_dir_entry_names(&child_fd)?;
            stack.push(Frame {
                dir_fd: child_fd,
                name_in_parent: c_name,
                pending: child_names.into_iter(),
            });
        } else {
            match sys::unlinkat(&top.dir_fd, &c_name, false) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
    }

    Ok(())
}

/// Verified canonical path and `(dev, ino)` identities for an existing real
/// directory and its parent directory, used to gate FD-anchored removal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VerifiedDirIdentity {
    pub(crate) canonical_path: PathBuf,
    pub(crate) stat: EntryStat,
    pub(crate) parent_stat: EntryStat,
}

/// Verify that `path` is a real (non-symlink) directory and capture its
/// canonical path together with no-follow verified parent and leaf identities.
pub(crate) fn capture_verified_dir_identity(path: &Path) -> io::Result<VerifiedDirIdentity> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_dir() {
        return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
    }
    let canonical_path = fs::canonicalize(path)?;
    let opened = open_dir_nofollow_from_root(&canonical_path)?;
    if opened.stat.dev != meta.dev() || opened.stat.ino != meta.ino() {
        return Err(io::Error::other("directory identity changed"));
    }
    Ok(VerifiedDirIdentity {
        canonical_path,
        stat: opened.stat,
        parent_stat: opened.parent_stat,
    })
}

/// Remove a previously verified directory at `expected.canonical_path` only if
/// no-follow traversal from `/` still resolves to the exact recorded parent and
/// leaf `(dev, ino)` identities.
pub(crate) fn remove_verified_dir_at_path(
    expected: &VerifiedDirIdentity,
    identity_changed_msg: &'static str,
) -> io::Result<()> {
    let opened = open_dir_nofollow_from_root(&expected.canonical_path)?;
    if opened.stat != expected.stat || opened.parent_stat != expected.parent_stat {
        return Err(io::Error::other(identity_changed_msg));
    }
    remove_dir_all_at(
        &opened.parent_fd,
        &opened.name,
        opened.dir_fd,
        opened.stat,
        identity_changed_msg,
    )
}

/// Remove a previously verified empty directory at `expected.canonical_path`
/// only if no-follow traversal from `/` still resolves to the exact recorded
/// parent and leaf `(dev, ino)` identities.
pub(crate) fn remove_verified_empty_dir_at_path(
    expected: &VerifiedDirIdentity,
    identity_changed_msg: &'static str,
) -> io::Result<()> {
    let opened = open_dir_nofollow_from_root(&expected.canonical_path)?;
    if opened.stat != expected.stat || opened.parent_stat != expected.parent_stat {
        return Err(io::Error::other(identity_changed_msg));
    }
    drop(opened.dir_fd);
    match sys::fstatat_stat_nofollow(&opened.parent_fd, &opened.name)? {
        Some(cur) if cur == expected.stat => {}
        _ => return Err(io::Error::other(identity_changed_msg)),
    }
    sys::unlinkat(&opened.parent_fd, &opened.name, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_common::{make_fifo, spawn_fifo_writer};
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
        make_fifo(&fifo);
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

        // TooLarge carries the byte limit in its diagnostic message.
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
        make_fifo(&fifo);
        let writer = spawn_fifo_writer(&fifo, b"from named pipe\n");
        let data = read_bounded_stream(&fifo, 64).unwrap();
        writer.finish().unwrap();
        assert_eq!(data, b"from named pipe\n");

        // 4. FIFO exceeding cap returns TooLarge(cap).
        let fifo2 = tmp.path().join("big.fifo");
        make_fifo(&fifo2);
        let writer2 = spawn_fifo_writer(&fifo2, b"0123456789");
        let err = read_bounded_stream(&fifo2, 5).unwrap_err();
        writer2.finish().unwrap();
        assert!(matches!(err, SafeFsError::TooLarge(5)));
        assert_eq!(err.to_string(), "file exceeds maximum size of 5 bytes");

        // 5. Missing path returns NotFound.
        assert!(matches!(
            read_bounded_stream(&tmp.path().join("missing"), 64),
            Err(SafeFsError::NotFound)
        ));
    }

    #[test]
    fn dir_fd_anchored_read_and_append_reject_symlinks_fifos_dirs_and_oversized() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir_fd = open_worktree_root_dir(tmp.path()).unwrap();

        // 1. Missing entry returns NotFound on read and is created by append.
        assert!(matches!(
            read_bounded_regular_file_at(&dir_fd, c"exclude", 64),
            Err(SafeFsError::NotFound)
        ));
        let mut f = open_regular_append_at(&dir_fd, c"exclude", 0o600).unwrap();
        f.write_all(b"first\n").unwrap();
        drop(f);
        let exclude_path = tmp.path().join("exclude");
        fs::set_permissions(&exclude_path, fs::Permissions::from_mode(0o600)).unwrap();
        let before = fs::symlink_metadata(&exclude_path).unwrap();
        let (bytes, _) = read_bounded_regular_file_at(&dir_fd, c"exclude", 64).unwrap();
        assert_eq!(bytes, b"first\n");

        // 2. Append preserves existing mode and inode.
        let mut f = open_regular_append_at(&dir_fd, c"exclude", 0o644).unwrap();
        f.write_all(b"/tasks/\n").unwrap();
        f.sync_all().unwrap();
        drop(f);
        let after = fs::symlink_metadata(&exclude_path).unwrap();
        assert_eq!(after.ino(), before.ino());
        assert_eq!(after.mode() & 0o777, 0o600);
        assert_eq!(fs::read(&exclude_path).unwrap(), b"first\n/tasks/\n");

        // 3. Size cap enforced.
        assert!(matches!(
            read_bounded_regular_file_at(&dir_fd, c"exclude", 5),
            Err(SafeFsError::TooLarge(5))
        ));

        // 4. Live and dangling symlinks refused without modifying or creating targets.
        let outside = tmp.path().join("outside");
        fs::write(&outside, b"keep\n").unwrap();
        symlink(&outside, tmp.path().join("link")).unwrap();
        assert!(matches!(
            read_bounded_regular_file_at(&dir_fd, c"link", 64),
            Err(SafeFsError::NotRegularFile)
        ));
        assert!(matches!(
            open_regular_append_at(&dir_fd, c"link", 0o644),
            Err(SafeFsError::NotRegularFile)
        ));
        assert_eq!(fs::read(&outside).unwrap(), b"keep\n");

        let absent = tmp.path().join("absent");
        symlink(&absent, tmp.path().join("dangling")).unwrap();
        assert!(matches!(
            read_bounded_regular_file_at(&dir_fd, c"dangling", 64),
            Err(SafeFsError::NotRegularFile)
        ));
        assert!(matches!(
            open_regular_append_at(&dir_fd, c"dangling", 0o644),
            Err(SafeFsError::NotRegularFile)
        ));
        assert!(fs::symlink_metadata(&absent).is_err());

        // 5. FIFO (without and with reader) and directory refused without blocking.
        let fifo = tmp.path().join("trap.fifo");
        make_fifo(&fifo);
        assert!(matches!(
            read_bounded_regular_file_at(&dir_fd, c"trap.fifo", 64),
            Err(SafeFsError::NotRegularFile)
        ));
        assert!(matches!(
            open_regular_append_at(&dir_fd, c"trap.fifo", 0o644),
            Err(SafeFsError::NotRegularFile)
        ));
        let _reader = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo)
            .unwrap();
        assert!(matches!(
            open_regular_append_at(&dir_fd, c"trap.fifo", 0o644),
            Err(SafeFsError::NotRegularFile)
        ));

        fs::create_dir(tmp.path().join("subdir")).unwrap();
        assert!(matches!(
            read_bounded_regular_file_at(&dir_fd, c"subdir", 64),
            Err(SafeFsError::NotRegularFile)
        ));
        assert!(matches!(
            open_regular_append_at(&dir_fd, c"subdir", 0o644),
            Err(SafeFsError::NotRegularFile)
        ));
    }

    #[test]
    fn open_helpers_reject_interior_nul_paths() {
        let tmp = tempfile::TempDir::new().unwrap();
        let real_file = tmp.path().join("real.txt");
        fs::write(&real_file, b"keep").unwrap();

        let nul_file = PathBuf::from(format!("{}\0ignored", real_file.display()));
        assert!(matches!(
            open_regular_file(&nul_file, true),
            Err(SafeFsError::NotRegularFile)
        ));
        assert!(matches!(
            open_regular_file(&nul_file, false),
            Err(SafeFsError::NotRegularFile)
        ));
        assert!(matches!(
            open_regular_truncate(&nul_file, 0o600),
            Err(SafeFsError::NotRegularFile)
        ));
        assert_eq!(fs::read(&real_file).unwrap(), b"keep");

        let nul_dir = PathBuf::from(format!("{}\0ignored", tmp.path().display()));
        assert!(open_worktree_root_dir(&nul_dir).is_err());
    }

    #[test]
    fn write_worktree_symlink_creates_replaces_and_validates_targets() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        fs::create_dir(&root).unwrap();

        // 1. Creates nested parents and symlink cleanly.
        write_worktree_symlink(&root, b"a/b/link", b"../target.txt", false).unwrap();
        let link_path = root.join("a/b/link");
        assert!(
            fs::symlink_metadata(&link_path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_link(&link_path).unwrap(),
            Path::new("../target.txt")
        );

        // 2. replace=false fails when entry already exists.
        let exists_err = write_worktree_symlink(&root, b"a/b/link", b"other", false).unwrap_err();
        assert!(
            exists_err.contains("create symlink 'a/b/link'"),
            "{exists_err}"
        );

        // 3. replace=true replaces an existing symlink or regular file.
        write_worktree_symlink(&root, b"a/b/link", b"../updated.txt", true).unwrap();
        assert_eq!(
            fs::read_link(&link_path).unwrap(),
            Path::new("../updated.txt")
        );

        write_worktree_file(&root, b"a/b/reg", b"data", false, None).unwrap();
        write_worktree_symlink(&root, b"a/b/reg", b"link", true).unwrap();
        assert!(
            fs::symlink_metadata(root.join("a/b/reg"))
                .unwrap()
                .file_type()
                .is_symlink()
        );

        // 4. Rejects NUL byte in symlink target.
        let nul_err = write_worktree_symlink(&root, b"a/b/bad", b"foo\0bar", false).unwrap_err();
        assert!(
            nul_err.contains("invalid symlink target 'a/b/bad'"),
            "{nul_err}"
        );

        // 5. replace=true fails when target path is a non-empty directory.
        write_worktree_file(&root, b"nonempty/child.txt", b"x", false, None).unwrap();
        let dir_err = write_worktree_symlink(&root, b"nonempty", b"target", true).unwrap_err();
        assert!(dir_err.contains("replace 'nonempty'"), "{dir_err}");
    }

    #[test]
    fn worktree_dir_file_remove_and_parent_check_edge_cases() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        fs::create_dir(&root).unwrap();

        // ensure_worktree_empty_dir: create, idempotent on existing dir, reject or replace non-dir.
        ensure_worktree_empty_dir(&root, b"sub/mod", false).unwrap();
        assert!(
            fs::symlink_metadata(root.join("sub/mod"))
                .unwrap()
                .file_type()
                .is_dir()
        );
        ensure_worktree_empty_dir(&root, b"sub/mod", false).unwrap();

        write_worktree_file(&root, b"sub/file", b"hi", false, None).unwrap();
        let non_dir_err = ensure_worktree_empty_dir(&root, b"sub/file", false).unwrap_err();
        assert!(
            non_dir_err.contains("non-directory already exists"),
            "{non_dir_err}"
        );
        ensure_worktree_empty_dir(&root, b"sub/file", true).unwrap();
        assert!(
            fs::symlink_metadata(root.join("sub/file"))
                .unwrap()
                .file_type()
                .is_dir()
        );

        // write_worktree_file: replace=false on existing file & replace=true on non-empty dir.
        write_worktree_file(&root, b"sub/a.txt", b"1", false, None).unwrap();
        let dup_err = write_worktree_file(&root, b"sub/a.txt", b"2", false, None).unwrap_err();
        assert!(dup_err.contains("create 'sub/a.txt'"), "{dup_err}");
        let rep_dir_err = write_worktree_file(&root, b"sub", b"2", true, None).unwrap_err();
        assert!(rep_dir_err.contains("replace 'sub'"), "{rep_dir_err}");

        // remove_worktree_entry: missing parent returns Ok(false); non-empty dir returns Err.
        assert!(!remove_worktree_entry(&root, b"no/such/dir/file").unwrap());
        let rem_err = remove_worktree_entry(&root, b"sub").unwrap_err();
        assert!(rem_err.contains("remove 'sub'"), "{rem_err}");

        // check_no_symlinked_parents: multi-level real dirs, scheduled_deletes for symlink & non-dir.
        let mut scheduled = std::collections::HashSet::new();
        check_no_symlinked_parents(&root, b"sub/mod/leaf.txt", &scheduled).unwrap();

        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, root.join("sub/link")).unwrap();
        let sym_err =
            check_no_symlinked_parents(&root, b"sub/link/leaf.txt", &scheduled).unwrap_err();
        assert!(
            sym_err.contains("refusing symlinked parent directory 'sub/link'"),
            "{sym_err}"
        );
        scheduled.insert(b"sub/link".as_slice());
        check_no_symlinked_parents(&root, b"sub/link/leaf.txt", &scheduled).unwrap();

        let reg_err =
            check_no_symlinked_parents(&root, b"sub/a.txt/leaf.txt", &scheduled).unwrap_err();
        assert!(
            reg_err.contains("refusing non-directory parent 'sub/a.txt'"),
            "{reg_err}"
        );
        scheduled.insert(b"sub/a.txt".as_slice());
        check_no_symlinked_parents(&root, b"sub/a.txt/leaf.txt", &scheduled).unwrap();
    }

    #[test]
    fn defensive_io_device_ownership_and_permission_branches() {
        let tmp = tempfile::TempDir::new().unwrap();

        // /dev/null opens with O_NOFOLLOW|O_NONBLOCK then fails fstat regular-file check.
        assert!(matches!(
            open_regular_truncate(Path::new("/dev/null"), 0o600),
            Err(SafeFsError::NotRegularFile)
        ));

        // Missing parent directory maps to SafeFsError::Io / io::ErrorKind::NotFound.
        let missing_child = tmp.path().join("missing-parent").join("file.txt");
        assert!(matches!(
            open_regular_truncate(&missing_child, 0o600),
            Err(SafeFsError::Io(_))
        ));
        let dir_fd = open_worktree_root_dir(tmp.path()).unwrap();
        assert!(matches!(
            open_regular_append_at(&dir_fd, c"missing-parent/file.txt", 0o600),
            Err(SafeFsError::Io(ref err)) if err.kind() == io::ErrorKind::NotFound
        ));
        assert_eq!(
            create_private_temp_dir(&tmp.path().join("missing-parent"), "p-")
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );

        // path_owned_by_current_user: own file is true; root-owned '/' is false for non-root.
        let own_file = tmp.path().join("mine.txt");
        fs::write(&own_file, b"hi").unwrap();
        assert!(path_owned_by_current_user(&own_file).unwrap());

        if !crate::test_common::skip_if_root(
            "permission checks in defensive_io_device_ownership_and_permission_branches",
        ) {
            let mut perms = crate::test_common::PermissionsGuard::new();
            assert!(!path_owned_by_current_user(Path::new("/")).unwrap());

            // Unreadable file -> read_bounded_stream returns SafeFsError::Io.
            let secret = tmp.path().join("unreadable.txt");
            fs::write(&secret, b"nope").unwrap();
            perms.set_mode(&secret, 0o000, 0o600);
            let stream_err = read_bounded_stream(&secret, 64);
            perms.restore_now(&secret);
            assert!(matches!(stream_err, Err(SafeFsError::Io(_))));

            // Read-only parent dir -> mkdirat fails; non-searchable parent -> openat fails.
            let ro_root = tmp.path().join("ro-wt");
            fs::create_dir(&ro_root).unwrap();
            let ro_sub = ro_root.join("ro");
            fs::create_dir(&ro_sub).unwrap();
            perms.set_mode(&ro_sub, 0o500, 0o700);
            let mk_err =
                write_worktree_file(&ro_root, b"ro/newdir/f.txt", b"x", false, None).unwrap_err();
            assert!(mk_err.contains("create parent directory"), "{mk_err}");

            let nox_sub = ro_root.join("nox");
            fs::create_dir(&nox_sub).unwrap();
            perms.set_mode(&nox_sub, 0o000, 0o700);
            let open_err =
                write_worktree_file(&ro_root, b"nox/f.txt", b"x", false, None).unwrap_err();
            assert!(open_err.contains("open parent directory"), "{open_err}");
        }
    }

    #[test]
    fn inspect_worktree_entry_anchors_reads_to_parent_fd_and_refuses_symlinked_parents() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        let outside = tmp.path().join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("secret.txt"), b"outside-secret\n").unwrap();

        let empty_deletes = std::collections::HashSet::new();

        // Missing path and missing parent return Ok(None).
        assert!(
            inspect_worktree_entry(&root, b"no/such/file.txt", &empty_deletes)
                .unwrap()
                .is_none()
        );

        // Regular file: fstatat + parent-FD open_regular_file reads exact contents.
        write_worktree_file(&root, b"dir/file.txt", b"hello\n", false, Some(0o644)).unwrap();
        let leaf = inspect_worktree_entry(&root, b"dir/file.txt", &empty_deletes)
            .unwrap()
            .expect("regular file leaf");
        assert_eq!(leaf.stat().kind, WorktreeEntryKind::File);
        let (mut f, meta) = leaf.open_regular_file().unwrap();
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).unwrap();
        assert_eq!(buf, b"hello\n");
        assert_eq!(meta.ino(), leaf.stat().ino);
        assert_eq!(meta.dev(), leaf.stat().dev);

        // Symlink leaf: read_link returns exact target bytes, open_regular_file refuses it.
        write_worktree_symlink(&root, b"dir/link", b"file.txt", false).unwrap();
        let sym_leaf = inspect_worktree_entry(&root, b"dir/link", &empty_deletes)
            .unwrap()
            .expect("symlink leaf");
        assert_eq!(sym_leaf.stat().kind, WorktreeEntryKind::Symlink);
        assert_eq!(sym_leaf.read_link().unwrap(), b"file.txt");
        assert!(matches!(
            sym_leaf.open_regular_file(),
            Err(SafeFsError::NotRegularFile)
        ));

        // Empty vs non-empty directory.
        ensure_worktree_empty_dir(&root, b"dir/empty_sub", false).unwrap();
        let empty_dir_leaf = inspect_worktree_entry(&root, b"dir/empty_sub", &empty_deletes)
            .unwrap()
            .expect("empty dir leaf");
        assert_eq!(empty_dir_leaf.stat().kind, WorktreeEntryKind::Dir);
        assert!(empty_dir_leaf.is_empty_dir().unwrap());

        let nonempty_dir_leaf = inspect_worktree_entry(&root, b"dir", &empty_deletes)
            .unwrap()
            .expect("non-empty dir leaf");
        assert_eq!(nonempty_dir_leaf.stat().kind, WorktreeEntryKind::Dir);
        assert!(!nonempty_dir_leaf.is_empty_dir().unwrap());

        // FIFO leaf: open_regular_file rejects without blocking.
        make_fifo(&root.join("dir/trap.fifo"));
        let fifo_leaf = inspect_worktree_entry(&root, b"dir/trap.fifo", &empty_deletes)
            .unwrap()
            .expect("fifo leaf");
        assert_eq!(fifo_leaf.stat().kind, WorktreeEntryKind::Other);
        assert!(matches!(
            fifo_leaf.open_regular_file(),
            Err(SafeFsError::NotRegularFile)
        ));

        // Symlinked parent is refused when not in scheduled_deletes, and returns
        // Ok(None) without traversing when listed in scheduled_deletes.
        symlink(&outside, root.join("escape")).unwrap();
        let err = inspect_worktree_entry(&root, b"escape/secret.txt", &empty_deletes)
            .err()
            .expect("expected symlinked parent refusal");
        assert!(
            err.contains("refusing symlinked or non-directory parent 'escape'"),
            "{err}"
        );
        let mut scheduled = std::collections::HashSet::new();
        scheduled.insert(b"escape".as_slice());
        assert!(
            inspect_worktree_entry(&root, b"escape/secret.txt", &scheduled)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn remove_worktree_empty_dir_prunes_empty_dirs_and_refuses_symlinks_and_files() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        let outside = tmp.path().join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir_all(outside.join("empty")).unwrap();

        // 1. Removes empty nested directory and returns false when already absent.
        fs::create_dir_all(root.join("a/b")).unwrap();
        assert!(remove_worktree_empty_dir(&root, b"a/b").unwrap());
        assert!(!root.join("a/b").exists());
        assert!(!remove_worktree_empty_dir(&root, b"a/b").unwrap());
        assert!(remove_worktree_empty_dir(&root, b"a").unwrap());
        assert!(!root.join("a").exists());

        // 2. Refuses non-empty directory.
        write_worktree_file(&root, b"keep/file.txt", b"x", false, None).unwrap();
        assert!(remove_worktree_empty_dir(&root, b"keep").is_err());
        assert!(root.join("keep/file.txt").exists());

        // 3. Refuses regular file leaf without unlinking it.
        assert!(remove_worktree_empty_dir(&root, b"keep/file.txt").is_err());
        assert!(root.join("keep/file.txt").exists());

        // 4. Refuses symlinked ancestor without touching outside directory.
        symlink(&outside, root.join("link")).unwrap();
        let anc_err = remove_worktree_empty_dir(&root, b"link/empty").unwrap_err();
        assert!(
            anc_err.contains("symlinked or non-directory parent"),
            "{anc_err}"
        );
        assert!(outside.join("empty").is_dir());

        // 5. Refuses symlink leaf (even pointing to an empty directory) without
        //    unlinking the symlink or removing the target directory.
        symlink(outside.join("empty"), root.join("keep/symdir")).unwrap();
        assert!(remove_worktree_empty_dir(&root, b"keep/symdir").is_err());
        assert!(
            fs::symlink_metadata(root.join("keep/symdir"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(outside.join("empty").is_dir());
    }

    #[test]
    fn check_dir_only_scheduled_deletes_verifies_subtrees_without_following_symlinks() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        let outside = tmp.path().join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("outside.txt"), b"keep\n").unwrap();

        write_worktree_file(&root, b"dir/a.txt", b"a", false, None).unwrap();
        write_worktree_file(&root, b"dir/sub/b.txt", b"b", false, None).unwrap();
        fs::create_dir(root.join("dir/empty_sub")).unwrap();
        symlink(&outside, root.join("dir/link")).unwrap();

        let mut scheduled = std::collections::HashSet::new();
        scheduled.insert(b"dir/a.txt".as_slice());
        scheduled.insert(b"dir/sub/b.txt".as_slice());
        scheduled.insert(b"dir/link".as_slice());

        // 1. All non-directory entries (including tracked symlink to non-empty outside
        //    dir) are scheduled for deletion, plus empty subdir -> Clean.
        let leaf = inspect_worktree_entry(&root, b"dir", &scheduled)
            .unwrap()
            .expect("dir leaf");
        assert_eq!(
            leaf.check_dir_only_scheduled_deletes(b"dir", &scheduled)
                .unwrap(),
            DirCleanliness::Clean
        );

        // 2. Untracked symlink to outside directory -> Dirty without traversing outside.
        scheduled.remove(b"dir/link".as_slice());
        assert_eq!(
            leaf.check_dir_only_scheduled_deletes(b"dir", &scheduled)
                .unwrap(),
            DirCleanliness::Dirty(b"dir/link".to_vec())
        );
        scheduled.insert(b"dir/link".as_slice());

        // 3. Untracked file in nested subdirectory -> Dirty.
        write_worktree_file(&root, b"dir/sub/extra.txt", b"x", false, None).unwrap();
        assert_eq!(
            leaf.check_dir_only_scheduled_deletes(b"dir", &scheduled)
                .unwrap(),
            DirCleanliness::Dirty(b"dir/sub/extra.txt".to_vec())
        );
        fs::remove_file(root.join("dir/sub/extra.txt")).unwrap();

        // 4. Nested `.git` directory (even empty) -> Dirty.
        fs::create_dir(root.join("dir/.git")).unwrap();
        assert_eq!(
            leaf.check_dir_only_scheduled_deletes(b"dir", &scheduled)
                .unwrap(),
            DirCleanliness::Dirty(b"dir/.git".to_vec())
        );
        fs::remove_dir(root.join("dir/.git")).unwrap();

        // 5. Untracked FIFO -> Dirty without blocking.
        make_fifo(&root.join("dir/trap.fifo"));
        assert_eq!(
            leaf.check_dir_only_scheduled_deletes(b"dir", &scheduled)
                .unwrap(),
            DirCleanliness::Dirty(b"dir/trap.fifo".to_vec())
        );
    }

    #[test]
    fn remove_worktree_empty_dir_tree_removes_nested_empty_dirs_and_refuses_non_dirs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        let outside = tmp.path().join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir_all(outside.join("empty")).unwrap();

        // 1. Missing path returns Ok(false).
        assert!(!remove_worktree_empty_dir_tree(&root, b"missing").unwrap());

        // 2. Removes nested empty directory tree cleanly.
        fs::create_dir_all(root.join("tree/a/b")).unwrap();
        fs::create_dir_all(root.join("tree/c")).unwrap();
        assert!(remove_worktree_empty_dir_tree(&root, b"tree").unwrap());
        assert!(!root.join("tree").exists());

        // 3. Refuses directory containing a file without unlinking the file.
        write_worktree_file(&root, b"hasfile/sub/keep.txt", b"keep", false, None).unwrap();
        assert!(remove_worktree_empty_dir_tree(&root, b"hasfile").is_err());
        assert!(root.join("hasfile/sub/keep.txt").is_file());

        // 4. Refuses directory containing a symlink to outside empty dir without
        //    unlinking symlink or outside dir.
        fs::create_dir(root.join("hassym")).unwrap();
        symlink(outside.join("empty"), root.join("hassym/link")).unwrap();
        assert!(remove_worktree_empty_dir_tree(&root, b"hassym").is_err());
        assert!(
            fs::symlink_metadata(root.join("hassym/link"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(outside.join("empty").is_dir());

        // 5. Refuses directory containing `.git`.
        fs::create_dir_all(root.join("hasgit/.git")).unwrap();
        assert!(remove_worktree_empty_dir_tree(&root, b"hasgit").is_err());
        assert!(root.join("hasgit/.git").is_dir());

        // 6. Refuses regular file or symlink leaf without unlinking.
        write_worktree_file(&root, b"plain.txt", b"x", false, None).unwrap();
        assert!(remove_worktree_empty_dir_tree(&root, b"plain.txt").is_err());
        assert!(root.join("plain.txt").is_file());
        symlink(&outside, root.join("symleaf")).unwrap();
        assert!(remove_worktree_empty_dir_tree(&root, b"symleaf").is_err());
        assert!(
            fs::symlink_metadata(root.join("symleaf"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(outside.join("empty").is_dir());
    }

    #[test]
    fn private_temp_helpers_enforce_modes_and_o_excl() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir1 = create_private_temp_dir(tmp.path(), "priv-").unwrap();
        let dir2 = create_private_temp_dir(tmp.path(), "priv-").unwrap();
        assert_ne!(dir1, dir2);
        assert_eq!(
            fs::symlink_metadata(&dir1).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let f = dir1.join("secret.md");
        write_private_new_file(&f, b"hello").unwrap();
        assert_eq!(
            fs::symlink_metadata(&f).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // O_EXCL refuses overwriting an existing file.
        let err = write_private_new_file(&f, b"overwrite").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&f).unwrap(), b"hello");
    }

    #[test]
    fn write_worktree_file_durable_reports_touched_dirs_and_enforces_mode_and_safety() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        fs::create_dir(&root).unwrap();

        // Top-level file touches only root.
        let dirs =
            write_worktree_file_durable(&root, b"top.md", b"hello\n", false, Some(0o755)).unwrap();
        assert_eq!(dirs, vec![root.clone()]);
        assert_eq!(fs::read(root.join("top.md")).unwrap(), b"hello\n");
        assert_eq!(
            fs::symlink_metadata(root.join("top.md"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );

        // Nested file under new directories returns leaf parent then created parents bottom-up.
        let dirs = write_worktree_file_durable(&root, b"archive/0/T-1.md", b"body\n", false, None)
            .unwrap();
        assert_eq!(
            dirs,
            vec![root.join("archive/0"), root.join("archive"), root.clone()]
        );
        assert_eq!(fs::read(root.join("archive/0/T-1.md")).unwrap(), b"body\n");

        // Subsequent file in already-existing directory touches only that directory.
        let dirs = write_worktree_file_durable(&root, b"archive/0/T-2.md", b"body2\n", false, None)
            .unwrap();
        assert_eq!(dirs, vec![root.join("archive/0")]);

        // replace=false refuses overwriting an existing file.
        let err = write_worktree_file_durable(&root, b"archive/0/T-2.md", b"dup", false, None)
            .unwrap_err();
        assert!(err.contains("create 'archive/0/T-2.md'"), "{err}");

        // Symlinked parent directory is still refused.
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, root.join("escape")).unwrap();
        let err =
            write_worktree_file_durable(&root, b"escape/pwn.md", b"x", false, None).unwrap_err();
        assert!(err.contains("refusing symlinked"), "{err}");
    }

    #[test]
    fn write_worktree_file_durable_installs_atomically_with_mode_and_cleans_temp_files() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        fs::create_dir(&root).unwrap();

        let dirs = write_worktree_file_durable(
            &root,
            b"dir/script.sh",
            b"#!/bin/sh\n",
            false,
            Some(0o755),
        )
        .unwrap();
        assert_eq!(dirs, vec![root.join("dir"), root.clone()]);

        let script_meta = fs::symlink_metadata(root.join("dir/script.sh")).unwrap();
        assert!(script_meta.file_type().is_file());
        assert_eq!(script_meta.permissions().mode() & 0o777, 0o755);
        assert_eq!(script_meta.nlink(), 1);
        assert_eq!(
            fs::read(root.join("dir/script.sh")).unwrap(),
            b"#!/bin/sh\n"
        );

        let dirs =
            write_worktree_file_durable(&root, b"dir/private.txt", b"secret\n", false, Some(0o600))
                .unwrap();
        assert_eq!(dirs, vec![root.join("dir")]);

        let priv_meta = fs::symlink_metadata(root.join("dir/private.txt")).unwrap();
        assert!(priv_meta.file_type().is_file());
        assert_eq!(priv_meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(priv_meta.nlink(), 1);
        assert_eq!(fs::read(root.join("dir/private.txt")).unwrap(), b"secret\n");

        let mut entries: Vec<_> = fs::read_dir(root.join("dir"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        assert_eq!(entries, vec!["private.txt", "script.sh"]);
    }

    #[test]
    fn write_worktree_file_durable_refuses_existing_targets_without_leaving_temp_files() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        let outside = tmp.path().join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();

        let outside_victim = outside.join("victim.md");
        fs::write(&outside_victim, b"outside-original\n").unwrap();
        fs::set_permissions(&outside_victim, fs::Permissions::from_mode(0o600)).unwrap();

        // 1. Existing regular file: refused with AlreadyExists, content/inode untouched.
        write_worktree_file_durable(&root, b"existing.md", b"v1\n", false, Some(0o644)).unwrap();
        let orig_meta = fs::symlink_metadata(root.join("existing.md")).unwrap();
        let file_err =
            write_worktree_file_durable(&root, b"existing.md", b"v2\n", false, Some(0o755))
                .unwrap_err();
        let eexist_msg = io::Error::from_raw_os_error(libc::EEXIST).to_string();
        assert!(file_err.contains("create 'existing.md'"), "{file_err}");
        assert!(file_err.contains(&eexist_msg), "{file_err}");
        assert_eq!(fs::read(root.join("existing.md")).unwrap(), b"v1\n");
        let after_meta = fs::symlink_metadata(root.join("existing.md")).unwrap();
        assert_eq!(after_meta.ino(), orig_meta.ino());
        assert_eq!(after_meta.permissions().mode() & 0o777, 0o644);

        // 2. Existing symlink to an outside file: refused without following or modifying target.
        let live_link = root.join("live-link.md");
        symlink(&outside_victim, &live_link).unwrap();
        let link_err =
            write_worktree_file_durable(&root, b"live-link.md", b"pwned\n", false, Some(0o755))
                .unwrap_err();
        assert!(link_err.contains("create 'live-link.md'"), "{link_err}");
        assert!(link_err.contains(&eexist_msg), "{link_err}");
        assert!(
            fs::symlink_metadata(&live_link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(&outside_victim).unwrap(), b"outside-original\n");
        assert_eq!(
            fs::symlink_metadata(&outside_victim)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        // 3. Existing dangling symlink: refused without creating the dangling target.
        let dangling_target = outside.join("should-not-exist.md");
        let dangling_link = root.join("dangling-link.md");
        symlink(&dangling_target, &dangling_link).unwrap();
        let dangling_err =
            write_worktree_file_durable(&root, b"dangling-link.md", b"pwned\n", false, None)
                .unwrap_err();
        assert!(
            dangling_err.contains("create 'dangling-link.md'"),
            "{dangling_err}"
        );
        assert!(dangling_err.contains(&eexist_msg), "{dangling_err}");
        assert!(
            fs::symlink_metadata(&dangling_link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(!dangling_target.exists());

        // 4. Existing directory at leaf: refused without leaving temp files behind.
        fs::create_dir(root.join("subdir")).unwrap();
        let dir_err =
            write_worktree_file_durable(&root, b"subdir", b"x\n", false, None).unwrap_err();
        assert!(dir_err.contains("create 'subdir'"), "{dir_err}");
        assert!(dir_err.contains(&eexist_msg), "{dir_err}");
        assert!(fs::symlink_metadata(root.join("subdir")).unwrap().is_dir());

        // Verify no leftover temp files in root or outside.
        let mut root_entries: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        root_entries.sort();
        assert_eq!(
            root_entries,
            vec!["dangling-link.md", "existing.md", "live-link.md", "subdir"]
        );
        let outside_entries: Vec<_> = fs::read_dir(&outside)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(outside_entries, vec!["victim.md"]);
    }

    #[test]
    fn write_worktree_file_durable_replace_true_replaces_atomically_and_cleans_temp_files() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        let outside = tmp.path().join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();

        let outside_victim = outside.join("victim.md");
        fs::write(&outside_victim, b"keep-outside\n").unwrap();

        // Replace existing file atomically with new inode and mode.
        write_worktree_file_durable(&root, b"item.md", b"v1\n", false, Some(0o644)).unwrap();
        let v1_ino = fs::symlink_metadata(root.join("item.md")).unwrap().ino();
        let dirs =
            write_worktree_file_durable(&root, b"item.md", b"v2\n", true, Some(0o755)).unwrap();
        assert_eq!(dirs, vec![root.clone()]);
        let v2_meta = fs::symlink_metadata(root.join("item.md")).unwrap();
        assert_ne!(v2_meta.ino(), v1_ino);
        assert_eq!(v2_meta.permissions().mode() & 0o777, 0o755);
        assert_eq!(fs::read(root.join("item.md")).unwrap(), b"v2\n");

        // Replace symlink leaf without touching outside target.
        let leaf_link = root.join("leaf-link.md");
        symlink(&outside_victim, &leaf_link).unwrap();
        write_worktree_file_durable(&root, b"leaf-link.md", b"replaced\n", true, Some(0o600))
            .unwrap();
        let link_meta = fs::symlink_metadata(&leaf_link).unwrap();
        assert!(link_meta.file_type().is_file() && !link_meta.file_type().is_symlink());
        assert_eq!(link_meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read(&leaf_link).unwrap(), b"replaced\n");
        assert_eq!(fs::read(&outside_victim).unwrap(), b"keep-outside\n");

        // Failing replace over directory cleans up its temp file.
        fs::create_dir(root.join("existing-dir")).unwrap();
        let err =
            write_worktree_file_durable(&root, b"existing-dir", b"nope\n", true, None).unwrap_err();
        assert!(err.contains("replace 'existing-dir'"), "{err}");

        let mut entries: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        assert_eq!(entries, vec!["existing-dir", "item.md", "leaf-link.md"]);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn write_worktree_file_durable_uses_protected_staging_and_prefers_noreplace_rename_without_hard_links()
     {
        use std::cell::Cell;
        use std::rc::Rc;

        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        let outside = tmp.path().join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();
        let victim = outside.join("victim.md");
        fs::write(&victim, b"outside\n").unwrap();

        let rename_calls = Rc::new(Cell::new(0usize));
        let link_calls = Rc::new(Cell::new(0usize));
        let observed_stage_mode = Rc::new(Cell::new(0u32));

        let rename_calls_hook = Rc::clone(&rename_calls);
        let link_calls_hook = Rc::clone(&link_calls);
        let stage_mode_hook = Rc::clone(&observed_stage_mode);

        let _guard = publish_test_seam::install(publish_test_seam::PublishTestHooks {
            before_publish: Some(Box::new(move |stage_fd, _c_tmp, _parent_fd, _c_leaf| {
                let stage_file = File::from(stage_fd.try_clone_to_owned().unwrap());
                stage_mode_hook.set(stage_file.metadata().unwrap().permissions().mode() & 0o777);
            })),
            renameat_noreplace: Some(Box::new(move |old_dir, old_name, new_dir, new_name| {
                rename_calls_hook.set(rename_calls_hook.get() + 1);
                sys::renameat_noreplace(&old_dir, old_name, &new_dir, new_name)
            })),
            linkat: Some(Box::new(move |_old_dir, _old_name, _new_dir, _new_name| {
                link_calls_hook.set(link_calls_hook.get() + 1);
                Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP))
            })),
            ..Default::default()
        });

        let dirs = write_worktree_file_durable(
            &root,
            b"sub/script.sh",
            b"#!/bin/sh\n",
            false,
            Some(0o755),
        )
        .unwrap();
        assert_eq!(dirs, vec![root.join("sub"), root.clone()]);
        assert_eq!(observed_stage_mode.get(), 0o700);
        assert_eq!(rename_calls.get(), 1);
        assert_eq!(link_calls.get(), 0);
        let meta = fs::symlink_metadata(root.join("sub/script.sh")).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o755);
        assert_eq!(meta.nlink(), 1);
        assert_eq!(
            fs::read(root.join("sub/script.sh")).unwrap(),
            b"#!/bin/sh\n"
        );

        // Target collisions refuse without invoking linkat or leaving staging dirs.
        let eexist_msg = io::Error::from_raw_os_error(libc::EEXIST).to_string();
        let file_err = write_worktree_file_durable(&root, b"sub/script.sh", b"dup\n", false, None)
            .unwrap_err();
        assert!(file_err.contains(&eexist_msg), "{file_err}");

        symlink(&victim, root.join("sub/live-link")).unwrap();
        let link_err = write_worktree_file_durable(&root, b"sub/live-link", b"dup\n", false, None)
            .unwrap_err();
        assert!(link_err.contains(&eexist_msg), "{link_err}");
        assert_eq!(fs::read(&victim).unwrap(), b"outside\n");

        symlink(outside.join("missing"), root.join("sub/dangling-link")).unwrap();
        let dangling_err =
            write_worktree_file_durable(&root, b"sub/dangling-link", b"dup\n", false, None)
                .unwrap_err();
        assert!(dangling_err.contains(&eexist_msg), "{dangling_err}");
        assert!(!outside.join("missing").exists());

        fs::create_dir(root.join("sub/dir-target")).unwrap();
        let dir_err = write_worktree_file_durable(&root, b"sub/dir-target", b"dup\n", false, None)
            .unwrap_err();
        assert!(dir_err.contains(&eexist_msg), "{dir_err}");

        assert_eq!(link_calls.get(), 0);
        let mut entries: Vec<_> = fs::read_dir(root.join("sub"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        assert_eq!(
            entries,
            vec!["dangling-link", "dir-target", "live-link", "script.sh"]
        );
    }

    #[test]
    fn write_worktree_file_durable_falls_back_to_linkat_when_noreplace_rename_unsupported() {
        use std::cell::Cell;
        use std::rc::Rc;

        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        fs::create_dir(&root).unwrap();

        let link_calls = Rc::new(Cell::new(0usize));
        let link_calls_hook = Rc::clone(&link_calls);
        let _guard = publish_test_seam::install(publish_test_seam::PublishTestHooks {
            renameat_noreplace: Some(Box::new(|_, _, _, _| {
                Err(io::Error::from_raw_os_error(libc::ENOTSUP))
            })),
            linkat: Some(Box::new(move |old_dir, old_name, new_dir, new_name| {
                link_calls_hook.set(link_calls_hook.get() + 1);
                sys::linkat(&old_dir, old_name, &new_dir, new_name)
            })),
            ..Default::default()
        });

        let dirs =
            write_worktree_file_durable(&root, b"a/b/task.md", b"hello\n", false, Some(0o600))
                .unwrap();
        assert_eq!(dirs, vec![root.join("a/b"), root.join("a"), root.clone()]);
        assert_eq!(link_calls.get(), 1);
        let meta = fs::symlink_metadata(root.join("a/b/task.md")).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(meta.nlink(), 1);
        assert_eq!(fs::read(root.join("a/b/task.md")).unwrap(), b"hello\n");

        // Existing target collision under linkat fallback still returns AlreadyExists cleanly.
        let err = write_worktree_file_durable(&root, b"a/b/task.md", b"second\n", false, None)
            .unwrap_err();
        let eexist_msg = io::Error::from_raw_os_error(libc::EEXIST).to_string();
        assert!(err.contains(&eexist_msg), "{err}");
        assert_eq!(fs::read(root.join("a/b/task.md")).unwrap(), b"hello\n");

        let entries: Vec<_> = fs::read_dir(root.join("a/b"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["task.md"]);
    }

    #[test]
    fn write_worktree_file_durable_and_preflight_fail_closed_when_publication_unsupported() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        fs::create_dir(&root).unwrap();

        let _guard = publish_test_seam::install(publish_test_seam::PublishTestHooks {
            renameat_noreplace: Some(Box::new(|_, _, _, _| {
                Err(io::Error::from_raw_os_error(libc::EINVAL))
            })),
            linkat: Some(Box::new(|_, _, _, _| {
                Err(io::Error::from_raw_os_error(libc::EPERM))
            })),
            ..Default::default()
        });

        // Preflight fails closed without creating missing nested directories or leaving probes.
        let preflight_err =
            preflight_worktree_durable_create_only(&root, &[b"archive/0/T-1.md"]).unwrap_err();
        assert!(
            preflight_err.contains("does not support atomic create-only publication"),
            "{preflight_err}"
        );
        assert!(!root.join("archive").exists());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);

        // Direct durable write fails closed with no partial-copy fallback and no leftovers.
        let write_err =
            write_worktree_file_durable(&root, b"T-1.md", b"body\n", false, Some(0o644))
                .unwrap_err();
        assert!(
            write_err.contains("does not support atomic create-only publication"),
            "{write_err}"
        );
        assert!(!root.join("T-1.md").exists());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    }

    #[test]
    fn write_worktree_file_durable_rejects_staged_source_identity_tampering_before_publish() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        let outside = tmp.path().join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();
        let outside_file = outside.join("attacker.md");
        fs::write(&outside_file, b"outside-secret\n").unwrap();

        // 1. Replace staged file with a different regular file (new inode) before publish.
        {
            let _guard = publish_test_seam::install(publish_test_seam::PublishTestHooks {
                before_publish: Some(Box::new(|stage_fd, c_tmp, _parent_fd, _c_leaf| {
                    sys::unlinkat(&stage_fd, c_tmp, false).unwrap();
                    let mut swapped =
                        sys::openat_create_excl_nofollow(&stage_fd, c_tmp, 0o600).unwrap();
                    swapped.write_all(b"tampered\n").unwrap();
                })),
                ..Default::default()
            });
            let err = write_worktree_file_durable(&root, b"swap-file.md", b"legit\n", false, None)
                .unwrap_err();
            assert!(err.contains("source identity mismatch"), "{err}");
            assert!(!root.join("swap-file.md").exists());
        }

        // 2. Replace staged file with a symlink to an outside file before publish.
        {
            let target_c = CString::new(outside_file.as_os_str().as_bytes()).unwrap();
            let _guard = publish_test_seam::install(publish_test_seam::PublishTestHooks {
                before_publish: Some(Box::new(move |stage_fd, c_tmp, _parent_fd, _c_leaf| {
                    sys::unlinkat(&stage_fd, c_tmp, false).unwrap();
                    sys::symlinkat(&target_c, &stage_fd, c_tmp).unwrap();
                })),
                ..Default::default()
            });
            let err = write_worktree_file_durable(&root, b"swap-link.md", b"legit\n", false, None)
                .unwrap_err();
            assert!(err.contains("source identity mismatch"), "{err}");
            assert!(!root.join("swap-link.md").exists());
            assert_eq!(fs::read(&outside_file).unwrap(), b"outside-secret\n");
        }

        // 3. Remove staged file before publish (also checked on replace == true).
        fs::write(root.join("existing.md"), b"original\n").unwrap();
        {
            let _guard = publish_test_seam::install(publish_test_seam::PublishTestHooks {
                before_publish: Some(Box::new(|stage_fd, c_tmp, _parent_fd, _c_leaf| {
                    sys::unlinkat(&stage_fd, c_tmp, false).unwrap();
                })),
                ..Default::default()
            });
            let err = write_worktree_file_durable(&root, b"existing.md", b"legit\n", true, None)
                .unwrap_err();
            assert!(
                err.contains("entry disappeared before verification"),
                "{err}"
            );
            assert_eq!(fs::read(root.join("existing.md")).unwrap(), b"original\n");
        }

        let entries: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["existing.md"]);
    }

    #[test]
    fn write_worktree_file_durable_rejects_published_target_identity_mismatch() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        fs::create_dir(&root).unwrap();

        // Simulate a TOCTOU swap right at publication so the destination receives a
        // different regular-file inode while the synced descriptor stays open.
        let _guard = publish_test_seam::install(publish_test_seam::PublishTestHooks {
            renameat_noreplace: Some(Box::new(|stage_fd, c_tmp, parent_fd, c_leaf| {
                sys::unlinkat(&stage_fd, c_tmp, false)?;
                let mut imposter = sys::openat_create_excl_nofollow(&parent_fd, c_leaf, 0o600)?;
                imposter.write_all(b"imposter\n")?;
                Ok(())
            })),
            ..Default::default()
        });

        let err =
            write_worktree_file_durable(&root, b"race.md", b"legit\n", false, None).unwrap_err();
        assert!(
            err.contains("verify published 'race.md'") && err.contains("source identity mismatch"),
            "{err}"
        );

        // Staging directory was cleaned up cleanly.
        let entries: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["race.md"]);
    }

    #[test]
    fn preflight_worktree_durable_create_only_probes_each_distinct_real_destination_parent() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        let denied_dir = root.join("archive/0");
        let allowed_dir = root.join("archive/1000");
        fs::create_dir_all(&denied_dir).unwrap();
        fs::create_dir_all(&allowed_dir).unwrap();

        let root_id = FileIdentity::from_metadata(&fs::symlink_metadata(&root).unwrap());
        let denied_id = FileIdentity::from_metadata(&fs::symlink_metadata(&denied_dir).unwrap());
        let allowed_id = FileIdentity::from_metadata(&fs::symlink_metadata(&allowed_dir).unwrap());
        assert_eq!(root_id.dev, denied_id.dev);
        assert_ne!(root_id.ino, denied_id.ino);

        let probed_targets: Rc<RefCell<Vec<FileIdentity>>> = Rc::new(RefCell::new(Vec::new()));
        let probed_targets_rename = Rc::clone(&probed_targets);

        // Simulate a destination-specific refusal ONLY when `new_dir` is `archive/0`
        // itself; `root`, `archive/1000`, and any freshly created private subdir
        // still permit durable create-only publication.
        let _guard = publish_test_seam::install(publish_test_seam::PublishTestHooks {
            renameat_noreplace: Some(Box::new(move |old_dir, old_name, new_dir, new_name| {
                let target_id = FileIdentity::from_metadata(
                    &File::from(new_dir.try_clone_to_owned().unwrap())
                        .metadata()
                        .unwrap(),
                );
                probed_targets_rename.borrow_mut().push(target_id);
                if target_id == denied_id {
                    return Err(io::Error::from_raw_os_error(libc::ENOTSUP));
                }
                sys::renameat_noreplace(&old_dir, old_name, &new_dir, new_name)
            })),
            linkat: Some(Box::new(move |old_dir, old_name, new_dir, new_name| {
                let target_id = FileIdentity::from_metadata(
                    &File::from(new_dir.try_clone_to_owned().unwrap())
                        .metadata()
                        .unwrap(),
                );
                if target_id == denied_id {
                    return Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP));
                }
                sys::linkat(&old_dir, old_name, &new_dir, new_name)
            })),
            ..Default::default()
        });

        // 1. Sibling destinations on the same `st_dev` succeed, and multiple paths in
        //    the same directory are deduplicated to a single probe per `(dev, ino)`.
        preflight_worktree_durable_create_only(
            &root,
            &[
                b"T-1.md",
                b"archive/1000/T-1000.md",
                b"archive/1000/T-1001.md",
            ],
        )
        .unwrap();
        assert_eq!(*probed_targets.borrow(), vec![root_id, allowed_id]);

        // 2. Probing `archive/0` directly catches the destination-specific refusal
        //    (would have been missed if probing inside a private child directory).
        probed_targets.borrow_mut().clear();
        let single_err =
            preflight_worktree_durable_create_only(&root, &[b"archive/0/T-2.md"]).unwrap_err();
        assert!(
            single_err.contains("does not support atomic create-only publication"),
            "{single_err}"
        );
        assert_eq!(*probed_targets.borrow(), vec![denied_id]);

        // 3. Mixed batch sharing `st_dev` (`root` then `archive/0`) still probes
        //    `archive/0` rather than inferring permission from `st_dev` alone.
        probed_targets.borrow_mut().clear();
        let mixed_err =
            preflight_worktree_durable_create_only(&root, &[b"T-1.md", b"archive/0/T-2.md"])
                .unwrap_err();
        assert!(
            mixed_err.contains("does not support atomic create-only publication"),
            "{mixed_err}"
        );
        assert_eq!(*probed_targets.borrow(), vec![root_id, denied_id]);

        // Zero probe artifacts left behind in any directory.
        let root_entries: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(root_entries, vec!["archive"]);
        assert_eq!(fs::read_dir(&denied_dir).unwrap().count(), 0);
        assert_eq!(fs::read_dir(&allowed_dir).unwrap().count(), 0);
    }

    #[test]
    fn preflight_worktree_durable_create_only_rejects_readonly_destination_parent_on_same_device() {
        if crate::test_common::skip_if_root(
            "read-only destination parent check in preflight_worktree_durable_create_only_rejects_readonly_destination_parent_on_same_device",
        ) {
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        let ro_dest = root.join("archive/0");
        fs::create_dir_all(&ro_dest).unwrap();

        let mut perms = crate::test_common::PermissionsGuard::new();
        perms.set_mode(&ro_dest, 0o555, 0o755);

        // Root itself succeeds (not a global failure).
        preflight_worktree_durable_create_only(&root, &[b"T-1.md"]).unwrap();

        // Mixed batch with root + read-only archive/0 on the same st_dev fails on archive/0.
        let err = preflight_worktree_durable_create_only(&root, &[b"T-1.md", b"archive/0/T-2.md"])
            .unwrap_err();
        assert!(err.contains("'archive/0/T-2.md'"), "{err}");

        perms.restore_now(&ro_dest);
        assert_eq!(fs::read_dir(&ro_dest).unwrap().count(), 0);
    }

    #[test]
    fn worktree_durable_batch_batches_pinned_dir_syncs_and_syncs_removed_parent() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("src.md"), b"source\n").unwrap();

        let synced_ids: Rc<RefCell<Vec<FileIdentity>>> = Rc::new(RefCell::new(Vec::new()));
        let synced_hook = Rc::clone(&synced_ids);
        let _guard = publish_test_seam::install(publish_test_seam::PublishTestHooks {
            sync_dir: Some(Box::new(move |fd, _label| {
                let cloned = File::from(fd.try_clone_to_owned().unwrap());
                let id = FileIdentity::from_metadata(&cloned.metadata().unwrap());
                synced_hook.borrow_mut().push(id);
                cloned.sync_all()
            })),
            ..Default::default()
        });

        let mut batch = WorktreeDurableBatch::new(&root);
        batch
            .write_file(b"archive/0/T-1.md", b"one\n", false, Some(0o644))
            .unwrap();
        batch
            .write_file(b"archive/0/T-2.md", b"two\n", false, Some(0o644))
            .unwrap();
        batch
            .write_file(b"archive/0/T-3.md", b"three\n", false, Some(0o644))
            .unwrap();

        let root_id = FileIdentity::from_metadata(&fs::symlink_metadata(&root).unwrap());
        let archive_id =
            FileIdentity::from_metadata(&fs::symlink_metadata(root.join("archive")).unwrap());
        let bucket_id =
            FileIdentity::from_metadata(&fs::symlink_metadata(root.join("archive/0")).unwrap());

        batch.sync_and_verify_before_deletes().unwrap();
        // Bottom-up order, deduplicated to one sync per unique touched directory.
        assert_eq!(*synced_ids.borrow(), vec![bucket_id, archive_id, root_id]);

        synced_ids.borrow_mut().clear();
        assert!(batch.remove_entry(b"src.md").unwrap());
        assert!(!batch.remove_entry(b"missing.md").unwrap());
        batch.sync_directories().unwrap();
        assert_eq!(*synced_ids.borrow(), vec![root_id]);
        assert!(!root.join("src.md").exists());
    }

    #[test]
    fn worktree_durable_batch_refuses_verification_when_durability_sync_missing_or_failed() {
        use std::cell::Cell;
        use std::rc::Rc;

        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        fs::create_dir(&root).unwrap();

        let mut batch = WorktreeDurableBatch::new(&root);
        batch
            .write_file(b"archive/0/T-1.md", b"body\n", false, None)
            .unwrap();

        // Verification before syncing directories must fail closed.
        let unsynced_err = batch.verify_published_destinations_synced().unwrap_err();
        assert!(
            unsynced_err.contains("before syncing published destination directories"),
            "{unsynced_err}"
        );

        // Injected sync failure leaves the batch unsynced and refuses verification.
        let fail_sync = Rc::new(Cell::new(true));
        let fail_sync_hook = Rc::clone(&fail_sync);
        let _guard = publish_test_seam::install(publish_test_seam::PublishTestHooks {
            sync_dir: Some(Box::new(move |fd, label| {
                if fail_sync_hook.get() && label == "archive/0" {
                    return Err(io::Error::from_raw_os_error(libc::EIO));
                }
                File::from(fd.try_clone_to_owned().unwrap()).sync_all()
            })),
            ..Default::default()
        });

        let io_err = batch.sync_and_verify_before_deletes().unwrap_err();
        assert!(io_err.contains("sync dir archive/0"), "{io_err}");
        let still_unsynced = batch.verify_published_destinations_synced().unwrap_err();
        assert!(
            still_unsynced.contains("before syncing published destination directories"),
            "{still_unsynced}"
        );

        // Once the fault clears, resumable sync completes and verification succeeds.
        fail_sync.set(false);
        batch.sync_and_verify_before_deletes().unwrap();
    }

    #[test]
    fn worktree_durable_batch_syncs_pinned_dir_and_rejects_swapped_destination_directory() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        fs::create_dir_all(root.join("archive/0")).unwrap();
        let orig_bucket_id =
            FileIdentity::from_metadata(&fs::symlink_metadata(root.join("archive/0")).unwrap());

        let mut batch = WorktreeDurableBatch::new(&root);
        batch
            .write_file(b"archive/0/T-1.md", b"real\n", false, Some(0o644))
            .unwrap();

        // Swap `archive/0` to a brand-new real directory containing an imposter file
        // BEFORE pre-delete sync runs.
        fs::rename(root.join("archive/0"), root.join("archive/0-moved")).unwrap();
        fs::create_dir(root.join("archive/0")).unwrap();
        fs::write(root.join("archive/0/T-1.md"), b"imposter\n").unwrap();
        let swapped_bucket_id =
            FileIdentity::from_metadata(&fs::symlink_metadata(root.join("archive/0")).unwrap());
        assert_ne!(orig_bucket_id, swapped_bucket_id);

        let synced_ids: Rc<RefCell<Vec<FileIdentity>>> = Rc::new(RefCell::new(Vec::new()));
        let synced_hook = Rc::clone(&synced_ids);
        let _guard = publish_test_seam::install(publish_test_seam::PublishTestHooks {
            sync_dir: Some(Box::new(move |fd, _label| {
                let cloned = File::from(fd.try_clone_to_owned().unwrap());
                synced_hook
                    .borrow_mut()
                    .push(FileIdentity::from_metadata(&cloned.metadata().unwrap()));
                cloned.sync_all()
            })),
            ..Default::default()
        });

        let err = batch.sync_and_verify_before_deletes().unwrap_err();
        assert!(
            err.contains("destination directory identity changed before delete"),
            "{err}"
        );
        // Sync flushed the pinned original publication directory, NOT the replacement.
        assert_eq!(*synced_ids.borrow(), vec![orig_bucket_id]);
    }

    #[test]
    fn worktree_durable_batch_rejects_intermediate_dir_swap_and_published_leaf_replacement() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        fs::create_dir_all(root.join("archive/0")).unwrap();

        // 1. Swapping intermediate `archive/` while moving the same `0/` inode inside
        //    changes the ancestor chain and must fail verification.
        let mut batch1 = WorktreeDurableBatch::new(&root);
        batch1
            .write_file(b"archive/0/T-1.md", b"real\n", false, Some(0o644))
            .unwrap();
        fs::rename(root.join("archive"), root.join("archive-old")).unwrap();
        fs::create_dir(root.join("archive")).unwrap();
        fs::rename(root.join("archive-old/0"), root.join("archive/0")).unwrap();
        let err = batch1.sync_and_verify_before_deletes().unwrap_err();
        assert!(
            err.contains("destination directory identity changed before delete"),
            "{err}"
        );

        // 2. Replacing the published leaf file with a new inode inside the same
        //    directory fails destination identity verification.
        let mut batch2 = WorktreeDurableBatch::new(&root);
        batch2
            .write_file(b"archive/0/T-2.md", b"real2\n", false, Some(0o644))
            .unwrap();
        fs::remove_file(root.join("archive/0/T-2.md")).unwrap();
        fs::write(root.join("archive/0/T-2.md"), b"swapped\n").unwrap();
        let leaf_err = batch2.sync_and_verify_before_deletes().unwrap_err();
        assert!(leaf_err.contains("source identity mismatch"), "{leaf_err}");
    }

    #[test]
    fn worktree_durable_batch_flushes_multi_bucket_directories_deepest_first() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        fs::create_dir(&root).unwrap();

        let synced: Rc<RefCell<Vec<(FileIdentity, String)>>> = Rc::new(RefCell::new(Vec::new()));
        let synced_hook = Rc::clone(&synced);
        let _guard = publish_test_seam::install(publish_test_seam::PublishTestHooks {
            sync_dir: Some(Box::new(move |fd, label| {
                let cloned = File::from(fd.try_clone_to_owned().unwrap());
                let id = FileIdentity::from_metadata(&cloned.metadata().unwrap());
                synced_hook.borrow_mut().push((id, label.to_string()));
                cloned.sync_all()
            })),
            ..Default::default()
        });

        let mut batch = WorktreeDurableBatch::new(&root);
        batch
            .write_file(b"archive/0/T-1.md", b"one\n", false, Some(0o644))
            .unwrap();
        batch
            .write_file(b"archive/1000/T-1000.md", b"thousand\n", false, Some(0o644))
            .unwrap();
        batch
            .write_file(b"archive/0/T-2.md", b"two\n", false, Some(0o644))
            .unwrap();

        let root_id = FileIdentity::from_metadata(&fs::symlink_metadata(&root).unwrap());
        let archive_id =
            FileIdentity::from_metadata(&fs::symlink_metadata(root.join("archive")).unwrap());
        let bucket_0_id =
            FileIdentity::from_metadata(&fs::symlink_metadata(root.join("archive/0")).unwrap());
        let bucket_1000_id =
            FileIdentity::from_metadata(&fs::symlink_metadata(root.join("archive/1000")).unwrap());

        batch.sync_and_verify_before_deletes().unwrap();
        assert_eq!(
            *synced.borrow(),
            vec![
                (bucket_0_id, "archive/0".to_string()),
                (bucket_1000_id, "archive/1000".to_string()),
                (archive_id, "archive".to_string()),
                (root_id, ".".to_string()),
            ]
        );
    }

    #[test]
    fn worktree_durable_batch_flushes_mixed_depth_writes_and_removes_deepest_first() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        fs::create_dir(&root).unwrap();

        let synced: Rc<RefCell<Vec<(FileIdentity, String)>>> = Rc::new(RefCell::new(Vec::new()));
        let synced_hook = Rc::clone(&synced);
        let _guard = publish_test_seam::install(publish_test_seam::PublishTestHooks {
            sync_dir: Some(Box::new(move |fd, label| {
                let cloned = File::from(fd.try_clone_to_owned().unwrap());
                let id = FileIdentity::from_metadata(&cloned.metadata().unwrap());
                synced_hook.borrow_mut().push((id, label.to_string()));
                cloned.sync_all()
            })),
            ..Default::default()
        });

        let mut batch = WorktreeDurableBatch::new(&root);
        // Enqueue root (depth 0) before nested subdirectories (depths 1, 2, 3).
        batch
            .write_file(b"T-1.md", b"root\n", false, Some(0o644))
            .unwrap();
        batch
            .write_file(b"archive/0/T-2.md", b"nested\n", false, Some(0o644))
            .unwrap();
        batch
            .write_file(b"archive/0/deep/T-3.md", b"deep\n", false, Some(0o644))
            .unwrap();

        let root_id = FileIdentity::from_metadata(&fs::symlink_metadata(&root).unwrap());
        let archive_id =
            FileIdentity::from_metadata(&fs::symlink_metadata(root.join("archive")).unwrap());
        let bucket_0_id =
            FileIdentity::from_metadata(&fs::symlink_metadata(root.join("archive/0")).unwrap());
        let deep_id = FileIdentity::from_metadata(
            &fs::symlink_metadata(root.join("archive/0/deep")).unwrap(),
        );

        batch.sync_and_verify_before_deletes().unwrap();
        assert_eq!(
            *synced.borrow(),
            vec![
                (deep_id, "archive/0/deep".to_string()),
                (bucket_0_id, "archive/0".to_string()),
                (archive_id, "archive".to_string()),
                (root_id, ".".to_string()),
            ]
        );

        // Mixed-depth removals also flush deepest-first.
        synced.borrow_mut().clear();
        assert!(batch.remove_entry(b"T-1.md").unwrap());
        assert!(batch.remove_entry(b"archive/0/T-2.md").unwrap());
        batch.sync_directories().unwrap();
        assert_eq!(
            *synced.borrow(),
            vec![
                (bucket_0_id, "archive/0".to_string()),
                (root_id, ".".to_string()),
            ]
        );
    }

    #[test]
    fn worktree_durable_batch_resumes_deepest_first_after_partial_sync_failure() {
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        fs::create_dir(&root).unwrap();

        let attempted: Rc<RefCell<Vec<(FileIdentity, String)>>> = Rc::new(RefCell::new(Vec::new()));
        let attempted_hook = Rc::clone(&attempted);
        let fail_bucket_1000 = Rc::new(Cell::new(true));
        let fail_hook = Rc::clone(&fail_bucket_1000);
        let _guard = publish_test_seam::install(publish_test_seam::PublishTestHooks {
            sync_dir: Some(Box::new(move |fd, label| {
                let cloned = File::from(fd.try_clone_to_owned().unwrap());
                let id = FileIdentity::from_metadata(&cloned.metadata().unwrap());
                attempted_hook.borrow_mut().push((id, label.to_string()));
                if fail_hook.get() && label == "archive/1000" {
                    return Err(io::Error::from_raw_os_error(libc::EIO));
                }
                cloned.sync_all()
            })),
            ..Default::default()
        });

        let mut batch = WorktreeDurableBatch::new(&root);
        batch
            .write_file(b"T-1.md", b"root\n", false, Some(0o644))
            .unwrap();
        batch
            .write_file(b"archive/0/T-2.md", b"zero\n", false, Some(0o644))
            .unwrap();
        batch
            .write_file(b"archive/1000/T-1000.md", b"thousand\n", false, Some(0o644))
            .unwrap();

        let root_id = FileIdentity::from_metadata(&fs::symlink_metadata(&root).unwrap());
        let archive_id =
            FileIdentity::from_metadata(&fs::symlink_metadata(root.join("archive")).unwrap());
        let bucket_0_id =
            FileIdentity::from_metadata(&fs::symlink_metadata(root.join("archive/0")).unwrap());
        let bucket_1000_id =
            FileIdentity::from_metadata(&fs::symlink_metadata(root.join("archive/1000")).unwrap());

        let io_err = batch.sync_and_verify_before_deletes().unwrap_err();
        assert!(io_err.contains("sync dir archive/1000"), "{io_err}");
        // `archive/0` succeeded, `archive/1000` failed, and neither parent (`archive` or `.`) ran yet.
        assert_eq!(
            *attempted.borrow(),
            vec![
                (bucket_0_id, "archive/0".to_string()),
                (bucket_1000_id, "archive/1000".to_string()),
            ]
        );
        let still_unsynced = batch.verify_published_destinations_synced().unwrap_err();
        assert!(
            still_unsynced.contains("before syncing published destination directories"),
            "{still_unsynced}"
        );

        // Once the fault clears, retry resumes at `archive/1000` without re-syncing `archive/0`,
        // then flushes `archive` and `.` bottom-up.
        attempted.borrow_mut().clear();
        fail_bucket_1000.set(false);
        batch.sync_and_verify_before_deletes().unwrap();
        assert_eq!(
            *attempted.borrow(),
            vec![
                (bucket_1000_id, "archive/1000".to_string()),
                (archive_id, "archive".to_string()),
                (root_id, ".".to_string()),
            ]
        );
    }

    #[test]
    fn write_worktree_file_returns_post_chmod_fstat_metadata() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        fs::create_dir(&root).unwrap();

        let meta = write_worktree_file(
            &root,
            b"bin/run.sh",
            b"#!/bin/sh\necho hi\n",
            false,
            Some(0o755),
        )
        .unwrap();
        let disk = fs::symlink_metadata(root.join("bin/run.sh")).unwrap();

        assert_eq!(meta.len(), disk.len());
        assert_eq!(meta.dev(), disk.dev());
        assert_eq!(meta.ino(), disk.ino());
        assert_eq!(meta.uid(), disk.uid());
        assert_eq!(meta.gid(), disk.gid());
        assert_eq!(meta.mtime(), disk.mtime());
        assert_eq!(meta.mtime_nsec(), disk.mtime_nsec());
        assert_eq!(meta.ctime(), disk.ctime());
        assert_eq!(meta.ctime_nsec(), disk.ctime_nsec());
        assert_eq!(meta.permissions().mode() & 0o777, 0o755);
    }

    #[test]
    fn atomic_replace_worktree_file_creates_replaces_and_refuses_symlinked_parents() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        let outside = tmp.path().join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("victim.md"), b"original-outside\n").unwrap();
        fs::set_permissions(outside.join("victim.md"), fs::Permissions::from_mode(0o600)).unwrap();

        // 1. Creates missing nested parents and installs executable file atomically.
        atomic_replace_worktree_file(&root, b"nested/sub/T-1.md", b"v1\n", Some(0o755)).unwrap();
        assert_eq!(fs::read(root.join("nested/sub/T-1.md")).unwrap(), b"v1\n");
        assert_eq!(
            fs::symlink_metadata(root.join("nested/sub/T-1.md"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );

        // 2. Replaces existing file atomically with default mode.
        atomic_replace_worktree_file(&root, b"nested/sub/T-1.md", b"v2\n", None).unwrap();
        assert_eq!(fs::read(root.join("nested/sub/T-1.md")).unwrap(), b"v2\n");

        // 3. Replaces a symlink leaf without modifying or chmod'ing its outside target.
        let link_leaf = root.join("nested/sub/leaf-link.md");
        symlink(outside.join("victim.md"), &link_leaf).unwrap();
        atomic_replace_worktree_file(
            &root,
            b"nested/sub/leaf-link.md",
            b"replaced-leaf\n",
            Some(0o755),
        )
        .unwrap();
        let leaf_meta = fs::symlink_metadata(&link_leaf).unwrap();
        assert!(leaf_meta.file_type().is_file() && !leaf_meta.file_type().is_symlink());
        assert_eq!(leaf_meta.permissions().mode() & 0o777, 0o755);
        assert_eq!(fs::read(&link_leaf).unwrap(), b"replaced-leaf\n");
        assert_eq!(
            fs::read(outside.join("victim.md")).unwrap(),
            b"original-outside\n"
        );
        assert_eq!(
            fs::symlink_metadata(outside.join("victim.md"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        // 4. Refuses symlinked top-level and nested parent directories without touching outside.
        symlink(&outside, root.join("escape")).unwrap();
        let err = atomic_replace_worktree_file(&root, b"escape/victim.md", b"pwned\n", Some(0o755))
            .unwrap_err();
        assert!(
            err.contains("refusing symlinked or non-directory parent"),
            "{err}"
        );

        symlink(&outside, root.join("nested/escape")).unwrap();
        let nested_err = atomic_replace_worktree_file(
            &root,
            b"nested/escape/victim.md",
            b"pwned\n",
            Some(0o755),
        )
        .unwrap_err();
        assert!(
            nested_err.contains("refusing symlinked or non-directory parent"),
            "{nested_err}"
        );
        assert_eq!(
            fs::read(outside.join("victim.md")).unwrap(),
            b"original-outside\n"
        );
        assert_eq!(
            fs::symlink_metadata(outside.join("victim.md"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let outside_entries: Vec<_> = fs::read_dir(&outside)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(outside_entries.len(), 1);

        // 5. Refuses non-directory parent and unsafe .git paths.
        let non_dir_err =
            atomic_replace_worktree_file(&root, b"nested/sub/T-1.md/child", b"x", None)
                .unwrap_err();
        assert!(
            non_dir_err.contains("refusing symlinked or non-directory parent"),
            "{non_dir_err}"
        );
        let git_err =
            atomic_replace_worktree_file(&root, b".git/hooks/post-checkout", b"x", Some(0o755))
                .unwrap_err();
        assert!(git_err.contains("unsafe worktree path"), "{git_err}");
    }

    #[test]
    fn install_worktree_alias_rename_anchors_to_parent_fd_and_refuses_symlinked_parents() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(root.join("archive/0")).unwrap();
        fs::create_dir(&outside).unwrap();

        // 1. Nested real-directory alias rename preserves content, mode, and cleans temp/backup.
        let src = root.join("archive/0/T-1 Alpha.md");
        fs::write(&src, b"old\n").unwrap();
        let src_id = FileIdentity::from_metadata(&fs::symlink_metadata(&src).unwrap());
        install_worktree_alias_rename(
            &root,
            b"archive/0/T-1 Alpha.md",
            b"archive/0/T-1 ALPHA.md",
            b"new\n",
            Some(0o755),
            src_id,
        )
        .unwrap();
        let dst = root.join("archive/0/T-1 ALPHA.md");
        assert_eq!(fs::read(&dst).unwrap(), b"new\n");
        assert_eq!(
            fs::symlink_metadata(&dst).unwrap().permissions().mode() & 0o777,
            0o755
        );
        let remaining: Vec<_> = fs::read_dir(root.join("archive/0"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(remaining, vec!["T-1 ALPHA.md".to_string()]);

        // 2. Rejects source identity mismatch and leaves no temp/backup files behind.
        let dst_id = FileIdentity::from_metadata(&fs::symlink_metadata(&dst).unwrap());
        let wrong_id = FileIdentity {
            dev: dst_id.dev,
            ino: dst_id.ino.wrapping_add(1),
        };
        let mismatch_err = install_worktree_alias_rename(
            &root,
            b"archive/0/T-1 ALPHA.md",
            b"archive/0/T-1 alpha.md",
            b"should-not-write\n",
            None,
            wrong_id,
        )
        .unwrap_err();
        assert!(
            mismatch_err.contains("task rename source changed"),
            "{mismatch_err}"
        );
        assert_eq!(fs::read(&dst).unwrap(), b"new\n");
        let remaining_after_mismatch: Vec<_> = fs::read_dir(root.join("archive/0"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(remaining_after_mismatch, vec!["T-1 ALPHA.md".to_string()]);

        // 3. Rejects symlinked parent directory even when outside file matches expected_src_id.
        let outside_file = outside.join("T-2 Beta.md");
        fs::write(&outside_file, b"keep-outside\n").unwrap();
        let outside_id = FileIdentity::from_metadata(&fs::symlink_metadata(&outside_file).unwrap());
        symlink(&outside, root.join("archive/1000")).unwrap();
        let sym_err = install_worktree_alias_rename(
            &root,
            b"archive/1000/T-2 Beta.md",
            b"archive/1000/T-2 BETA.md",
            b"pwned\n",
            Some(0o755),
            outside_id,
        )
        .unwrap_err();
        assert!(
            sym_err.contains("refusing symlinked or non-directory parent"),
            "{sym_err}"
        );
        assert_eq!(fs::read(&outside_file).unwrap(), b"keep-outside\n");
        let outside_entries: Vec<_> = fs::read_dir(&outside)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(outside_entries, vec!["T-2 Beta.md".to_string()]);

        // 4. Rejects mismatched parent directories.
        let parent_err = install_worktree_alias_rename(
            &root,
            b"archive/0/T-1 ALPHA.md",
            b"T-1 alpha.md",
            b"x\n",
            None,
            src_id,
        )
        .unwrap_err();
        assert!(
            parent_err.contains("must share parent directory"),
            "{parent_err}"
        );
    }

    #[test]
    fn preflight_worktree_dir_rules_checks_types_and_size_bounds() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("wt");
        fs::create_dir(&dir).unwrap();
        let dir_fd = open_worktree_root_dir(&dir).unwrap();

        // Missing `.gitignore` and `.gitattributes` are allowed.
        preflight_worktree_dir_rules(&dir_fd, &dir).unwrap();

        // Regular files up to and including `MAX_CONFIG_BYTES` are allowed.
        for name in [".gitignore", ".gitattributes"] {
            let p = dir.join(name);
            let f = File::create(&p).unwrap();
            f.set_len(MAX_CONFIG_BYTES).unwrap();
            preflight_worktree_dir_rules(&dir_fd, &dir).unwrap();

            // Exceeding `MAX_CONFIG_BYTES` fails closed.
            f.set_len(MAX_CONFIG_BYTES + 1).unwrap();
            let err = preflight_worktree_dir_rules(&dir_fd, &dir).unwrap_err();
            assert!(
                err.contains("oversized") && err.contains(name),
                "expected oversized error for {name}, got: {err}"
            );
            fs::remove_file(&p).unwrap();

            // FIFOs fail closed without blocking even with no writer.
            make_fifo(&p);
            let err = preflight_worktree_dir_rules(&dir_fd, &dir).unwrap_err();
            assert!(
                err.contains("non-regular") && err.contains(name),
                "expected non-regular error for FIFO {name}, got: {err}"
            );
            fs::remove_file(&p).unwrap();

            // Symlinks (even pointing to a FIFO or oversized file) are ignored matching Git.
            let outside_fifo = tmp.path().join("outside.fifo");
            if !outside_fifo.exists() {
                make_fifo(&outside_fifo);
            }
            symlink(&outside_fifo, &p).unwrap();
            preflight_worktree_dir_rules(&dir_fd, &dir).unwrap();
            fs::remove_file(&p).unwrap();

            // Directories named `.gitignore` or `.gitattributes` are ignored matching Git.
            fs::create_dir(&p).unwrap();
            preflight_worktree_dir_rules(&dir_fd, &dir).unwrap();
            fs::remove_dir(&p).unwrap();
        }
    }

    #[test]
    fn preflight_worktree_path_ancestors_walks_and_rejects_bad_rules_and_symlinks() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::create_dir_all(root.join("other")).unwrap();

        // Clean ancestors + missing/non-dir intermediate paths succeed.
        fs::write(root.join("not-a-dir"), b"file\n").unwrap();
        preflight_worktree_path_ancestors(
            &root,
            [
                &b"root.txt"[..],
                b"a/b/file1.txt",
                b"a/b/file2.txt",
                b"missing/deep/file.txt",
                b"not-a-dir/child.txt",
            ],
        )
        .unwrap();

        // FIFO `.gitattributes` in an untouched directory does not affect other paths,
        // but fails closed when that directory is an ancestor of a requested path.
        let other_attrs = root.join("other/.gitattributes");
        make_fifo(&other_attrs);
        preflight_worktree_path_ancestors(&root, [&b"a/b/file1.txt"[..]]).unwrap();
        let err = preflight_worktree_path_ancestors(&root, [&b"other/file.txt"[..]]).unwrap_err();
        assert!(
            err.contains("non-regular") && err.contains(".gitattributes"),
            "{err}"
        );
        fs::remove_file(&other_attrs).unwrap();

        // Oversized `.gitignore` in nested ancestor fails closed.
        let nested_ignore = root.join("a/.gitignore");
        File::create(&nested_ignore)
            .unwrap()
            .set_len(MAX_CONFIG_BYTES + 1)
            .unwrap();
        let err = preflight_worktree_path_ancestors(&root, [&b"a/b/file1.txt"[..]]).unwrap_err();
        assert!(
            err.contains("oversized") && err.contains(".gitignore"),
            "{err}"
        );
        fs::remove_file(&nested_ignore).unwrap();

        // Symlinked ancestor directory fails closed so gix cannot follow it.
        let outside = tmp.path().join("outside-dir");
        fs::create_dir(&outside).unwrap();
        make_fifo(&outside.join(".gitattributes"));
        symlink(&outside, root.join("sym-dir")).unwrap();
        let err = preflight_worktree_path_ancestors(&root, [&b"sym-dir/file.txt"[..]]).unwrap_err();
        assert!(err.contains("symlinked directory"), "{err}");
    }

    #[test]
    fn open_dir_nofollow_from_root_rejects_symlinked_parents_and_non_canonical_paths() {
        let tmp = tempfile::TempDir::new().unwrap();
        let canon_tmp = fs::canonicalize(tmp.path()).unwrap();
        let real_parent = canon_tmp.join("real-parent");
        let target_dir = real_parent.join("target");
        fs::create_dir_all(&target_dir).unwrap();

        let opened = open_dir_nofollow_from_root(&target_dir).unwrap();
        assert_eq!(opened.name.as_bytes(), b"target");
        let target_meta = fs::symlink_metadata(&target_dir).unwrap();
        let parent_meta = fs::symlink_metadata(&real_parent).unwrap();
        assert_eq!(opened.stat.kind, EntryKind::Dir);
        assert_eq!(opened.stat.dev, target_meta.dev());
        assert_eq!(opened.stat.ino, target_meta.ino());
        assert_eq!(opened.parent_stat.dev, parent_meta.dev());
        assert_eq!(opened.parent_stat.ino, parent_meta.ino());
        drop(opened);

        // Symlinked parent must be rejected without following.
        let sym_parent = canon_tmp.join("sym-parent");
        symlink(&real_parent, &sym_parent).unwrap();
        assert!(open_dir_nofollow_from_root(&sym_parent.join("target")).is_err());

        // Symlinked leaf, regular file, and FIFO must be rejected.
        let sym_leaf = real_parent.join("sym-leaf");
        symlink(&target_dir, &sym_leaf).unwrap();
        assert!(open_dir_nofollow_from_root(&sym_leaf).is_err());
        let plain_file = real_parent.join("plain.txt");
        fs::write(&plain_file, b"x").unwrap();
        assert!(open_dir_nofollow_from_root(&plain_file).is_err());
        let fifo = real_parent.join("pipe.fifo");
        make_fifo(&fifo);
        assert!(open_dir_nofollow_from_root(&fifo).is_err());

        // Non-canonical, relative, root-only, and NUL paths must be rejected.
        assert!(open_dir_nofollow_from_root(Path::new("/")).is_err());
        assert!(open_dir_nofollow_from_root(Path::new("relative/dir")).is_err());
        assert!(open_dir_nofollow_from_root(&real_parent.join("./target")).is_err());
        assert!(open_dir_nofollow_from_root(&real_parent.join("../real-parent/target")).is_err());
        let nul_path = PathBuf::from(format!("{}\0bad", target_dir.display()));
        assert!(open_dir_nofollow_from_root(&nul_path).is_err());

        // Execute-only (0111) real ancestor directory can still be traversed.
        if !crate::test_common::skip_if_root(
            "execute-only ancestor check in open_dir_nofollow_from_root_rejects_symlinked_parents_and_non_canonical_paths",
        ) {
            let mut perms = crate::test_common::PermissionsGuard::new();
            perms.set_mode(&real_parent, 0o111, 0o755);
            let opened_via_exec = open_dir_nofollow_from_root(&target_dir)
                .expect("execute-only real ancestor must remain traversable");
            assert_eq!(opened_via_exec.stat.ino, target_meta.ino());
            drop(opened_via_exec);
            perms.restore_now(&real_parent);
        }
    }

    #[test]
    fn remove_dir_all_at_refuses_pre_emptying_identity_mismatch_and_preserves_contents() {
        let tmp = tempfile::TempDir::new().unwrap();
        let canon_tmp = fs::canonicalize(tmp.path()).unwrap();

        // 1. Replacement directory at parent_fd/name before emptying begins must
        //    fail closed and preserve both moved original contents and replacement.
        let orig = canon_tmp.join("orig");
        fs::create_dir(&orig).unwrap();
        fs::write(orig.join("orig-file.txt"), b"original\n").unwrap();
        let opened = open_dir_nofollow_from_root(&orig).unwrap();

        let moved = canon_tmp.join("moved-orig");
        fs::rename(&orig, &moved).unwrap();
        fs::create_dir(&orig).unwrap();
        fs::write(orig.join("replacement.txt"), b"keep-replacement\n").unwrap();

        let err = remove_dir_all_at(
            &opened.parent_fd,
            &opened.name,
            opened.dir_fd,
            opened.stat,
            "worktree directory identity changed",
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("identity changed"),
            "expected identity changed error, got: {err}"
        );
        assert_eq!(
            fs::read_to_string(moved.join("orig-file.txt")).unwrap(),
            "original\n"
        );
        assert_eq!(
            fs::read_to_string(orig.join("replacement.txt")).unwrap(),
            "keep-replacement\n"
        );

        // 2. Entry moved away (leaving NotFound at parent_fd/name) before
        //    emptying begins must also fail closed and preserve moved contents.
        let orig2 = canon_tmp.join("orig2");
        fs::create_dir(&orig2).unwrap();
        fs::write(orig2.join("keep.txt"), b"still-here\n").unwrap();
        let opened2 = open_dir_nofollow_from_root(&orig2).unwrap();
        let moved2 = canon_tmp.join("moved-orig2");
        fs::rename(&orig2, &moved2).unwrap();

        let err2 = remove_dir_all_at(
            &opened2.parent_fd,
            &opened2.name,
            opened2.dir_fd,
            opened2.stat,
            "worktree directory identity changed",
        )
        .unwrap_err();
        assert!(
            err2.to_string().contains("identity changed"),
            "expected identity changed error on missing entry, got: {err2}"
        );
        assert_eq!(
            fs::read_to_string(moved2.join("keep.txt")).unwrap(),
            "still-here\n"
        );
    }

    #[test]
    fn worktree_at_helpers_stay_pinned_to_root_fd_across_path_swap() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        let outside = tmp.path().join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();

        let root_fd = open_worktree_root_dir(&root).unwrap();
        let moved_root = tmp.path().join("moved-wt");
        fs::rename(&root, &moved_root).unwrap();
        symlink(&outside, &root).unwrap();

        let meta = write_worktree_file_at(&root_fd, b"dir/hello.txt", b"hi\n", false, Some(0o755))
            .unwrap();
        assert_eq!(meta.len(), 3);
        write_worktree_symlink_at(&root_fd, b"dir/link.txt", b"hello.txt", false).unwrap();
        ensure_worktree_empty_dir_at(&root_fd, b"libs/submod", false).unwrap();

        assert!(
            fs::read_dir(&outside).unwrap().next().is_none(),
            "outside target must remain untouched when root pathname is swapped"
        );
        assert_eq!(fs::read(moved_root.join("dir/hello.txt")).unwrap(), b"hi\n");
        assert_eq!(
            fs::read_link(moved_root.join("dir/link.txt")).unwrap(),
            Path::new("hello.txt")
        );
        assert!(moved_root.join("libs/submod").is_dir());
    }

    #[test]
    fn remove_verified_dir_at_path_removes_matching_and_preserves_replaced() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir1 = tmp.path().join("temp1");
        fs::create_dir(&dir1).unwrap();
        fs::write(dir1.join("a.txt"), b"ok\n").unwrap();
        let id1 = capture_verified_dir_identity(&dir1).unwrap();
        remove_verified_dir_at_path(&id1, "temp dir identity changed").unwrap();
        assert!(!dir1.exists());

        // Replaced directory at the same path must be preserved.
        let dir2 = tmp.path().join("temp2");
        fs::create_dir(&dir2).unwrap();
        fs::write(dir2.join("orig.txt"), b"orig\n").unwrap();
        let id2 = capture_verified_dir_identity(&dir2).unwrap();

        let moved = tmp.path().join("moved-temp2");
        fs::rename(&dir2, &moved).unwrap();
        fs::create_dir(&dir2).unwrap();
        fs::write(dir2.join("new.txt"), b"keep-new\n").unwrap();

        let err = remove_verified_dir_at_path(&id2, "temp dir identity changed").unwrap_err();
        assert!(err.to_string().contains("identity changed"), "{err}");
        assert_eq!(fs::read(dir2.join("new.txt")).unwrap(), b"keep-new\n");
        assert_eq!(fs::read(moved.join("orig.txt")).unwrap(), b"orig\n");

        // Symlink leaf is rejected by capture_verified_dir_identity.
        let link = tmp.path().join("sym-dir");
        symlink(&dir2, &link).unwrap();
        assert!(capture_verified_dir_identity(&link).is_err());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn pinned_dir_path_stays_bound_across_rename_and_rejects_mismatched_candidates() {
        let tmp = tempfile::TempDir::new().unwrap();
        let canon_tmp = fs::canonicalize(tmp.path()).unwrap();
        let real_dir = canon_tmp.join("real");
        let decoy_dir = canon_tmp.join("decoy");
        fs::create_dir(&real_dir).unwrap();
        fs::create_dir(&decoy_dir).unwrap();
        fs::write(real_dir.join("real.txt"), b"from-real\n").unwrap();
        fs::write(decoy_dir.join("decoy.txt"), b"from-decoy\n").unwrap();

        let opened = open_dir_nofollow_from_root(&real_dir).unwrap();
        let pinned = PinnedDirPath::resolve(&opened.dir_fd, opened.stat).unwrap();

        // Rename the real directory away and move decoy into its pathname; the
        // pinned path must still read from the original directory.
        let moved = canon_tmp.join("moved-real");
        fs::rename(&real_dir, &moved).unwrap();
        fs::rename(&decoy_dir, &real_dir).unwrap();

        assert_eq!(
            fs::read(pinned.path().join("real.txt")).unwrap(),
            b"from-real\n"
        );
        assert!(!pinned.path().join("decoy.txt").exists());
        assert_eq!(
            fs::read(real_dir.join("decoy.txt")).unwrap(),
            b"from-decoy\n"
        );

        // Candidate pointing to a different directory (mismatched inode) must fail.
        let mismatch =
            PinnedDirPath::resolve_with_candidate(&opened.dir_fd, opened.stat, real_dir.clone())
                .err()
                .expect("mismatched directory candidate must be rejected");
        assert!(
            mismatch.to_string().contains("identity mismatch"),
            "unexpected error: {mismatch}"
        );

        // Nonexistent path and regular file candidates must fail.
        assert!(
            PinnedDirPath::resolve_with_candidate(
                &opened.dir_fd,
                opened.stat,
                canon_tmp.join("does-not-exist"),
            )
            .is_err()
        );
        assert!(
            PinnedDirPath::resolve_with_candidate(
                &opened.dir_fd,
                opened.stat,
                moved.join("real.txt"),
            )
            .is_err()
        );

        // Non-directory or mismatched expected_stat must fail.
        let mut wrong_stat = opened.stat;
        wrong_stat.ino = wrong_stat.ino.wrapping_add(1);
        assert!(PinnedDirPath::resolve(&opened.dir_fd, wrong_stat).is_err());
        let mut file_stat = opened.stat;
        file_stat.kind = EntryKind::File;
        assert!(PinnedDirPath::resolve(&opened.dir_fd, file_stat).is_err());
    }

    #[test]
    fn owned_lock_file_preserves_unowned_lock_on_drop_and_release() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("admin");
        let outside = tmp.path().join("outside.txt");
        fs::create_dir(&dir).unwrap();
        fs::write(&outside, b"keep-outside\n").unwrap();
        let dir_fd = open_worktree_root_dir(&dir).unwrap();

        // 1. Acquire, enforce mutual exclusion, verify, and release cleanly.
        let lock = OwnedLockFile::acquire(&dir_fd, c"index.lock", 0o600, "lock").unwrap();
        lock.verify_owned("verify").unwrap();
        let dup_err = OwnedLockFile::acquire(&dir_fd, c"index.lock", 0o600, "lock")
            .err()
            .expect("second acquire must fail");
        let eexist_msg = io::Error::from_raw_os_error(libc::EEXIST).to_string();
        assert!(dup_err.contains(&eexist_msg), "{dup_err}");
        lock.release("release").unwrap();
        assert!(!dir.join("index.lock").exists());

        // 2. Existing symlink at lock name is refused without touching target.
        symlink(&outside, dir.join("index.lock")).unwrap();
        let sym_err = OwnedLockFile::acquire(&dir_fd, c"index.lock", 0o600, "lock")
            .err()
            .expect("symlink lock must fail");
        assert!(sym_err.contains(&eexist_msg), "{sym_err}");
        assert_eq!(fs::read(&outside).unwrap(), b"keep-outside\n");
        fs::remove_file(dir.join("index.lock")).unwrap();

        // 3. Replacing owned lock with another regular file before Drop leaves the unowned lock intact.
        let lock_drop = OwnedLockFile::acquire(&dir_fd, c"index.lock", 0o600, "lock").unwrap();
        fs::remove_file(dir.join("index.lock")).unwrap();
        fs::write(dir.join("index.lock"), b"unowned-drop\n").unwrap();
        let unowned_drop_id =
            FileIdentity::from_metadata(&fs::symlink_metadata(dir.join("index.lock")).unwrap());
        drop(lock_drop);
        assert_eq!(
            FileIdentity::from_metadata(&fs::symlink_metadata(dir.join("index.lock")).unwrap()),
            unowned_drop_id
        );
        assert_eq!(fs::read(dir.join("index.lock")).unwrap(), b"unowned-drop\n");
        fs::remove_file(dir.join("index.lock")).unwrap();

        // 4. Replacing owned lock with a symlink before release() errors and preserves the symlink.
        let lock_rel = OwnedLockFile::acquire(&dir_fd, c"index.lock", 0o600, "lock").unwrap();
        fs::remove_file(dir.join("index.lock")).unwrap();
        symlink(&outside, dir.join("index.lock")).unwrap();
        let rel_err = lock_rel.release("release").unwrap_err();
        assert!(rel_err.contains("lock identity mismatch"), "{rel_err}");
        assert!(
            fs::symlink_metadata(dir.join("index.lock"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(&outside).unwrap(), b"keep-outside\n");
        fs::remove_file(dir.join("index.lock")).unwrap();

        // 5. Removing owned lock before release() errors cleanly.
        let lock_gone = OwnedLockFile::acquire(&dir_fd, c"index.lock", 0o600, "lock").unwrap();
        fs::remove_file(dir.join("index.lock")).unwrap();
        let gone_err = lock_gone.release("release").unwrap_err();
        assert!(gone_err.contains("lock entry disappeared"), "{gone_err}");
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn create_exclusive_dir_pinned_at_stages_privately_and_proves_ownership_before_visibility() {
        use std::cell::Cell;
        use std::rc::Rc;

        let tmp = tempfile::TempDir::new().unwrap();
        let stage_parent = tmp.path().join("common");
        let target_parent = stage_parent.join("worktrees");
        fs::create_dir_all(&target_parent).unwrap();
        let stage_parent_fd = open_worktree_root_dir(&stage_parent).unwrap();
        let target_parent_fd = open_worktree_root_dir(&target_parent).unwrap();

        let observed_stage_mode = Rc::new(Cell::new(0u32));
        let target_absent_before_publish = Rc::new(Cell::new(false));
        let staged_stat_before_publish = Rc::new(Cell::new(None));

        let stage_mode_hook = Rc::clone(&observed_stage_mode);
        let absent_hook = Rc::clone(&target_absent_before_publish);
        let staged_stat_hook = Rc::clone(&staged_stat_before_publish);

        let _guard = publish_test_seam::install(publish_test_seam::PublishTestHooks {
            before_publish: Some(Box::new(move |stage_fd, c_tmp, parent_fd, c_leaf| {
                let stage_file = File::from(stage_fd.try_clone_to_owned().unwrap());
                stage_mode_hook.set(stage_file.metadata().unwrap().permissions().mode() & 0o777);
                absent_hook.set(sys::fstatat_nofollow(&parent_fd, c_leaf).unwrap().is_none());
                staged_stat_hook.set(sys::fstatat_stat_nofollow(&stage_fd, c_tmp).unwrap());
            })),
            ..Default::default()
        });

        let created = create_exclusive_dir_pinned_at(
            &stage_parent_fd,
            &target_parent_fd,
            c"wt-1",
            0o777,
            "wt-1",
            None,
        )
        .unwrap_or_else(|_| panic!("staged exclusive dir creation should succeed"));

        assert!(created.ownership_proven);
        assert_eq!(observed_stage_mode.get(), 0o700);
        assert!(target_absent_before_publish.get());
        assert_eq!(Some(created.stat), staged_stat_before_publish.get());
        assert_eq!(
            sys::fstatat_stat_nofollow(&target_parent_fd, c"wt-1").unwrap(),
            Some(created.stat)
        );
        // Staging directory under `stage_parent` must be cleaned up.
        let stage_entries: Vec<_> = fs::read_dir(&stage_parent)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(stage_entries, vec!["worktrees"]);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn create_exclusive_dir_pinned_at_refuses_collisions_and_detects_post_publish_swap() {
        let tmp = tempfile::TempDir::new().unwrap();
        let stage_parent = tmp.path().join("common");
        let target_parent = stage_parent.join("worktrees");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&target_parent).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep.txt"), b"keep\n").unwrap();
        let stage_parent_fd = open_worktree_root_dir(&stage_parent).unwrap();
        let target_parent_fd = open_worktree_root_dir(&target_parent).unwrap();

        // 1. Pre-existing directory and symlink collisions fail BeforeVisible without modifying targets.
        let existing_dir = target_parent.join("existing-dir");
        fs::create_dir(&existing_dir).unwrap();
        fs::write(existing_dir.join("sentinel.txt"), b"stay\n").unwrap();
        match create_exclusive_dir_pinned_at(
            &stage_parent_fd,
            &target_parent_fd,
            c"existing-dir",
            0o777,
            "existing-dir",
            None,
        ) {
            Err(CreateExclusiveDirError::BeforeVisible(msg)) => {
                assert!(
                    msg.contains("exists") || msg.contains("File exists"),
                    "{msg}"
                );
            }
            _ => panic!("expected BeforeVisible collision error for existing dir"),
        }
        assert_eq!(
            fs::read(existing_dir.join("sentinel.txt")).unwrap(),
            b"stay\n"
        );

        let existing_link = target_parent.join("existing-link");
        symlink(&outside, &existing_link).unwrap();
        match create_exclusive_dir_pinned_at(
            &stage_parent_fd,
            &target_parent_fd,
            c"existing-link",
            0o777,
            "existing-link",
            None,
        ) {
            Err(CreateExclusiveDirError::BeforeVisible(_)) => {}
            _ => panic!("expected BeforeVisible collision error for symlink"),
        }
        assert!(
            fs::symlink_metadata(&existing_link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(outside.join("keep.txt")).unwrap(), b"keep\n");

        // 2. Post-publish swap (after `renameat_noreplace` succeeds, before live check) fails
        //    AfterVisible with OUR original staged `owned_stat` (not the replacement's inode).
        let target_dir = target_parent.join("swapped");
        let moved_orig = tmp.path().join("moved-orig");
        let swap_hook = || {
            fs::rename(&target_dir, &moved_orig).map_err(|e| e.to_string())?;
            fs::create_dir(&target_dir).map_err(|e| e.to_string())?;
            fs::write(target_dir.join("replacement.txt"), b"new\n").map_err(|e| e.to_string())
        };
        match create_exclusive_dir_pinned_at(
            &stage_parent_fd,
            &target_parent_fd,
            c"swapped",
            0o777,
            "swapped",
            Some(&swap_hook),
        ) {
            Err(CreateExclusiveDirError::AfterVisible {
                message,
                owned_stat,
            }) => {
                assert!(message.contains("identity changed"), "{message}");
                let orig_meta = fs::symlink_metadata(&moved_orig).unwrap();
                let repl_meta = fs::symlink_metadata(&target_dir).unwrap();
                let owned = owned_stat.expect("proven ownership should retain original stat");
                assert_eq!(owned.dev, orig_meta.dev());
                assert_eq!(owned.ino, orig_meta.ino());
                assert_ne!(owned.ino, repl_meta.ino());
            }
            _ => panic!("expected AfterVisible identity mismatch on post-publish swap"),
        }
        assert_eq!(
            fs::read(target_dir.join("replacement.txt")).unwrap(),
            b"new\n"
        );
    }

    #[test]
    fn create_exclusive_dir_pinned_at_fallback_marks_ownership_uncertain_and_rejects_nonempty_swap()
    {
        let tmp = tempfile::TempDir::new().unwrap();
        let stage_parent = tmp.path().join("common");
        let target_parent = stage_parent.join("worktrees");
        fs::create_dir_all(&target_parent).unwrap();
        let stage_parent_fd = open_worktree_root_dir(&stage_parent).unwrap();
        let target_parent_fd = open_worktree_root_dir(&target_parent).unwrap();

        let _guard = publish_test_seam::install(publish_test_seam::PublishTestHooks {
            renameat_noreplace: Some(Box::new(|_, _, _, _| {
                Err(io::Error::from_raw_os_error(libc::ENOTSUP))
            })),
            ..Default::default()
        });

        // 1. Clean fallback succeeds with `ownership_proven == false` and cleans up staging.
        let created = create_exclusive_dir_pinned_at(
            &stage_parent_fd,
            &target_parent_fd,
            c"fb-ok",
            0o777,
            "fb-ok",
            None,
        )
        .unwrap_or_else(|_| panic!("fallback mkdirat should succeed"));
        assert!(!created.ownership_proven);
        assert_eq!(
            sys::fstatat_stat_nofollow(&target_parent_fd, c"fb-ok").unwrap(),
            Some(created.stat)
        );

        // 2. Fallback preserves collision refusal (`BeforeVisible`).
        match create_exclusive_dir_pinned_at(
            &stage_parent_fd,
            &target_parent_fd,
            c"fb-ok",
            0o777,
            "fb-ok",
            None,
        ) {
            Err(CreateExclusiveDirError::BeforeVisible(_)) => {}
            _ => panic!("expected BeforeVisible collision on fallback mkdirat"),
        }

        // 3. Fallback swap between `mkdirat` and `openat_dir_nofollow` with a non-empty directory
        //    fails `AfterVisible` with `owned_stat: None` (uncertain ownership -> retain).
        let swapped = target_parent.join("fb-swap");
        let moved = tmp.path().join("fb-moved");
        let swap_nonempty = || {
            fs::rename(&swapped, &moved).map_err(|e| e.to_string())?;
            fs::create_dir(&swapped).map_err(|e| e.to_string())?;
            fs::write(swapped.join("sentinel.txt"), b"keep\n").map_err(|e| e.to_string())
        };
        match create_exclusive_dir_pinned_at(
            &stage_parent_fd,
            &target_parent_fd,
            c"fb-swap",
            0o777,
            "fb-swap",
            Some(&swap_nonempty),
        ) {
            Err(CreateExclusiveDirError::AfterVisible {
                message,
                owned_stat,
            }) => {
                assert!(message.contains("not empty"), "{message}");
                assert!(owned_stat.is_none());
            }
            _ => panic!("expected AfterVisible with owned_stat=None on fallback swap"),
        }
        assert_eq!(fs::read(swapped.join("sentinel.txt")).unwrap(), b"keep\n");
    }

    #[test]
    fn remove_verified_empty_dir_at_path_enforces_identity_and_emptiness() {
        let tmp = tempfile::TempDir::new().unwrap();

        // 1. Matching empty directory is removed.
        let empty = tmp.path().join("empty");
        fs::create_dir(&empty).unwrap();
        let empty_id = capture_verified_dir_identity(&empty).unwrap();
        remove_verified_empty_dir_at_path(&empty_id, "identity changed").unwrap();
        assert!(!empty.exists());

        // 2. Non-empty directory with matching identity is refused and preserved.
        let nonempty = tmp.path().join("nonempty");
        fs::create_dir(&nonempty).unwrap();
        let nonempty_id = capture_verified_dir_identity(&nonempty).unwrap();
        fs::write(nonempty.join("keep.txt"), b"keep\n").unwrap();
        assert!(remove_verified_empty_dir_at_path(&nonempty_id, "identity changed").is_err());
        assert_eq!(fs::read(nonempty.join("keep.txt")).unwrap(), b"keep\n");

        // 3. Replaced empty directory at the same path is refused and preserved.
        let swapped = tmp.path().join("swapped");
        fs::create_dir(&swapped).unwrap();
        let swapped_id = capture_verified_dir_identity(&swapped).unwrap();
        fs::remove_dir(&swapped).unwrap();
        fs::create_dir(&swapped).unwrap();
        let err = remove_verified_empty_dir_at_path(&swapped_id, "identity changed").unwrap_err();
        assert!(err.to_string().contains("identity changed"), "{err}");
        assert!(swapped.is_dir());
    }
}
