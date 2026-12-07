use std::ffi::{CStr, CString};
use std::fmt::Write as _;
use std::fs::{self, DirBuilder, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::sys::{self, EntryKind};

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
        .map_err(|err| {
            let raw = err.raw_os_error().unwrap_or(0);
            if err.kind() == io::ErrorKind::NotFound {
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
        })?;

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
    if path.as_os_str().as_bytes().contains(&0) {
        return Err(SafeFsError::NotRegularFile);
    }

    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .mode(mode)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|err| {
            let raw = err.raw_os_error().unwrap_or(0);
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
    // Clear O_NONBLOCK now that regular-file verification succeeded.
    sys::set_nonblocking(&file, false).map_err(SafeFsError::Io)?;
    file.set_len(0).map_err(SafeFsError::Io)?;
    Ok(file)
}

/// Open or create `path` for appending with `mode` using
/// `O_CREAT | O_WRONLY | O_APPEND | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`,
/// verify via `fstat` that the opened descriptor refers to a regular file, and
/// clear `O_NONBLOCK` (matching Go `openRegularAppend`). Preserves existing
/// file permissions and inode.
pub fn open_regular_append(path: &Path, mode: u32) -> Result<File, SafeFsError> {
    if path.as_os_str().as_bytes().contains(&0) {
        return Err(SafeFsError::NotRegularFile);
    }

    let file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(mode)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|err| {
            let raw = err.raw_os_error().unwrap_or(0);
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
    // Clear O_NONBLOCK now that regular-file verification succeeded.
    sys::set_nonblocking(&file, false).map_err(SafeFsError::Io)?;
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
    let euid = sys::geteuid();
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
        .custom_flags(libc::O_DIRECTORY)
        .open(root)
        .map_err(|e| format!("open worktree root {}: {e}", root.display()))?;
    Ok(OwnedFd::from(file))
}

fn open_or_create_parent_dir(
    root: &Path,
    parents: &[&[u8]],
    create_missing: bool,
    full_label: &[u8],
) -> Result<Option<OwnedFd>, String> {
    let mut dir = open_worktree_root_dir(root)?;
    for &comp in parents {
        let c_comp = to_c_path(comp)?;
        match sys::openat_dir_nofollow(&dir, &c_comp) {
            Ok(next) => {
                dir = next;
                continue;
            }
            Err(err) => {
                let raw = err.raw_os_error().unwrap_or(0);
                if err.kind() == io::ErrorKind::NotFound {
                    if !create_missing {
                        return Ok(None);
                    }
                    if let Err(mk_err) = sys::mkdirat(&dir, &c_comp, 0o777) {
                        if mk_err.kind() != io::ErrorKind::AlreadyExists {
                            return Err(format!(
                                "create parent directory for '{}': {mk_err}",
                                String::from_utf8_lossy(full_label)
                            ));
                        }
                    }
                    dir = sys::openat_dir_nofollow(&dir, &c_comp).map_err(|retry_err| {
                        format!(
                            "refusing symlinked or non-directory parent for '{}': {retry_err}",
                            String::from_utf8_lossy(full_label)
                        )
                    })?;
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
        }
    }
    Ok(Some(dir))
}

fn remove_entry_at(parent_fd: &OwnedFd, c_leaf: &CStr) -> io::Result<bool> {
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
    let c_leaf = to_c_path(leaf)?;
    if replace {
        remove_entry_at(&parent_fd, &c_leaf)
            .map_err(|e| format!("replace '{}': {e}", String::from_utf8_lossy(rela_path)))?;
    }
    let mut file = sys::openat_create_excl_nofollow(&parent_fd, &c_leaf, 0o666)
        .map_err(|e| format!("create '{}': {e}", String::from_utf8_lossy(rela_path)))?;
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

/// Remove a file, symlink, or empty directory at `rela_path` under `root`
/// without ever traversing symlinked parent directories or `.git` components.
pub fn remove_worktree_entry(root: &Path, rela_path: &[u8]) -> Result<bool, String> {
    let parts = validate_worktree_rel_path(rela_path)?;
    let (&leaf, parents) = parts.split_last().unwrap();
    let Some(parent_fd) = open_or_create_parent_dir(root, parents, false, rela_path)? else {
        return Ok(false);
    };
    let c_leaf = to_c_path(leaf)?;
    remove_entry_at(&parent_fd, &c_leaf)
        .map_err(|e| format!("remove '{}': {e}", String::from_utf8_lossy(rela_path)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_common::make_fifo;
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
        make_fifo(&fifo);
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
        make_fifo(&fifo2);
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
        make_fifo(&fifo);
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
        assert!(matches!(
            open_regular_append(&nul_file, 0o600),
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
        assert!(matches!(
            open_regular_append(&missing_child, 0o600),
            Err(SafeFsError::Io(_))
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

        if !crate::test_common::is_root() {
            assert!(!path_owned_by_current_user(Path::new("/")).unwrap());

            // Unreadable file -> read_bounded_stream returns SafeFsError::Io.
            let secret = tmp.path().join("unreadable.txt");
            fs::write(&secret, b"nope").unwrap();
            fs::set_permissions(&secret, fs::Permissions::from_mode(0o000)).unwrap();
            let stream_err = read_bounded_stream(&secret, 64);
            fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).unwrap();
            assert!(matches!(stream_err, Err(SafeFsError::Io(_))));

            // Read-only parent dir -> mkdirat fails; non-searchable parent -> openat fails.
            let ro_root = tmp.path().join("ro-wt");
            fs::create_dir(&ro_root).unwrap();
            let ro_sub = ro_root.join("ro");
            fs::create_dir(&ro_sub).unwrap();
            fs::set_permissions(&ro_sub, fs::Permissions::from_mode(0o500)).unwrap();
            let mk_err =
                write_worktree_file(&ro_root, b"ro/newdir/f.txt", b"x", false, None).unwrap_err();
            assert!(mk_err.contains("create parent directory"), "{mk_err}");

            let nox_sub = ro_root.join("nox");
            fs::create_dir(&nox_sub).unwrap();
            fs::set_permissions(&nox_sub, fs::Permissions::from_mode(0o000)).unwrap();
            let open_err =
                write_worktree_file(&ro_root, b"nox/f.txt", b"x", false, None).unwrap_err();
            assert!(open_err.contains("open parent directory"), "{open_err}");

            fs::set_permissions(&ro_sub, fs::Permissions::from_mode(0o700)).unwrap();
            fs::set_permissions(&nox_sub, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
}
