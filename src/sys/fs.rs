use std::ffi::{CStr, CString};
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, IntoRawFd, OwnedFd};

/// Coarse file type returned by `fstatat_nofollow` / `fstatat_stat_nofollow`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryKind {
    Dir,
    File,
    Symlink,
    Other,
}

/// Minimal `lstat`-equivalent metadata returned by `fstatat_stat_nofollow`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EntryStat {
    pub(crate) kind: EntryKind,
    pub(crate) dev: u64,
    pub(crate) ino: u64,
}

/// Set or clear `O_NONBLOCK` on an open file descriptor.
pub(crate) fn set_nonblocking(fd: &impl AsFd, nonblocking: bool) -> io::Result<()> {
    let raw = fd.as_fd().as_raw_fd();
    // SAFETY: `raw` is a live borrowed descriptor from `AsFd`, and
    // `F_GETFL`/`F_SETFL` take no pointer arguments.
    unsafe {
        let flags = libc::fcntl(raw, libc::F_GETFL);
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        let new_flags = if nonblocking {
            flags | libc::O_NONBLOCK
        } else {
            flags & !libc::O_NONBLOCK
        };
        if new_flags != flags && libc::fcntl(raw, libc::F_SETFL, new_flags) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Create a pipe with `O_NONBLOCK` enabled on both ends (and `FD_CLOEXEC` via
/// `std::io::pipe`).
pub(crate) fn create_nonblocking_pipe() -> io::Result<(io::PipeReader, io::PipeWriter)> {
    let (reader, writer) = io::pipe()?;
    set_nonblocking(&reader, true)?;
    set_nonblocking(&writer, true)?;
    Ok((reader, writer))
}

/// Return the calling process's effective user ID.
pub(crate) fn geteuid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// Open an existing directory `path` for directory traversal
/// (`openat`/`fstatat`) without requiring read (list) permission.
///
/// Uses `O_PATH` on Linux and `O_SEARCH` on macOS so execute-only (`0111`)
/// directories can still be anchored and traversed.
pub(crate) fn open_dir_search(path: &std::path::Path) -> io::Result<OwnedFd> {
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains interior NUL"))?;

    #[cfg(target_os = "linux")]
    let flags = libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC;
    #[cfg(target_os = "macos")]
    let flags = libc::O_SEARCH | libc::O_DIRECTORY | libc::O_NONBLOCK | libc::O_CLOEXEC;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NONBLOCK | libc::O_CLOEXEC;

    #[expect(
        clippy::disallowed_methods,
        reason = "std::fs::OpenOptions cannot open execute-only directories with O_PATH/O_SEARCH (ADR-0014)"
    )]
    // SAFETY: `c_path` is a valid NUL-terminated `CStr`; `O_CREAT` is not set.
    let fd = unsafe { libc::open(c_path.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd >= 0` was just returned by `open`, transferring sole
    // ownership of the new directory descriptor to `OwnedFd`.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Open an existing subdirectory `name` relative to `dir` with
/// `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`.
pub(crate) fn openat_dir_nofollow(dir: &impl AsFd, name: &CStr) -> io::Result<OwnedFd> {
    // SAFETY: `dir` is a live borrowed directory fd and `name` is a valid
    // NUL-terminated `CStr`.
    let fd = unsafe {
        libc::openat(
            dir.as_fd().as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY
                | libc::O_DIRECTORY
                | libc::O_NOFOLLOW
                | libc::O_NONBLOCK
                | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd >= 0` was just returned by `openat`, transferring sole
    // ownership of the new directory descriptor to `OwnedFd`.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Open an existing subdirectory `name` relative to `dir` for directory
/// traversal (`openat`/`fstatat`/`unlinkat`) without following symlinks.
///
/// Uses `O_PATH` on Linux and `O_SEARCH` on macOS so execute-only (`0111`)
/// ancestor directories can still be traversed without requiring read
/// permission.
pub(crate) fn openat_dir_search_nofollow(dir: &impl AsFd, name: &CStr) -> io::Result<OwnedFd> {
    #[cfg(target_os = "linux")]
    let flags = libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    #[cfg(target_os = "macos")]
    let flags =
        libc::O_SEARCH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let flags =
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;

    // SAFETY: `dir` is a live borrowed directory fd and `name` is a valid
    // NUL-terminated `CStr`.
    let fd = unsafe { libc::openat(dir.as_fd().as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd >= 0` was just returned by `openat`, transferring sole
    // ownership of the new directory descriptor to `OwnedFd`.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Open an existing entry `name` relative to `dir` for reading with
/// `O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`.
pub(crate) fn openat_readonly_nofollow(dir: &impl AsFd, name: &CStr) -> io::Result<File> {
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    // SAFETY: `dir` is a live borrowed directory fd and `name` is a valid
    // NUL-terminated `CStr`. `O_CREAT` is not set, so no mode argument is used.
    let fd = unsafe { libc::openat(dir.as_fd().as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd >= 0` was just returned by `openat`, transferring sole
    // ownership of the opened file descriptor to `File`.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Open or create a regular file `name` relative to `dir` for appending with
/// `O_WRONLY | O_CREAT | O_APPEND | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` and
/// `mode`.
pub(crate) fn openat_append_nofollow(dir: &impl AsFd, name: &CStr, mode: u32) -> io::Result<File> {
    let flags = libc::O_WRONLY
        | libc::O_CREAT
        | libc::O_APPEND
        | libc::O_NOFOLLOW
        | libc::O_NONBLOCK
        | libc::O_CLOEXEC;
    // SAFETY: `dir` is a live borrowed directory fd and `name` is a valid
    // NUL-terminated `CStr`. On POSIX variadic `openat`, the `mode_t` argument
    // is promoted to `libc::c_uint`.
    let fd = unsafe {
        libc::openat(
            dir.as_fd().as_raw_fd(),
            name.as_ptr(),
            flags,
            mode as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd >= 0` was just returned by `openat`, transferring sole
    // ownership of the opened file descriptor to `File`.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Atomically create a new regular file `name` relative to `dir` with
/// `O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC` and `mode`.
pub(crate) fn openat_create_excl_nofollow(
    dir: &impl AsFd,
    name: &CStr,
    mode: u32,
) -> io::Result<File> {
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `dir` is a live borrowed directory fd and `name` is a valid
    // NUL-terminated `CStr`. On POSIX variadic `openat`, the `mode_t` argument
    // is promoted to `libc::c_uint`.
    let fd = unsafe {
        libc::openat(
            dir.as_fd().as_raw_fd(),
            name.as_ptr(),
            flags,
            mode as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd >= 0` was just returned by `openat`, transferring sole
    // ownership of the newly created file descriptor to `File`.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Create a directory `name` relative to `dir` with `mode`.
pub(crate) fn mkdirat(dir: &impl AsFd, name: &CStr, mode: u32) -> io::Result<()> {
    // SAFETY: `dir` is a live borrowed directory fd and `name` is a valid
    // NUL-terminated `CStr`.
    let rc = unsafe { libc::mkdirat(dir.as_fd().as_raw_fd(), name.as_ptr(), mode as libc::mode_t) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Inspect the entry `name` relative to `dir` without following symlinks
/// (`AT_SYMLINK_NOFOLLOW`). Returns `Ok(None)` if `name` does not exist.
pub(crate) fn fstatat_stat_nofollow(dir: &impl AsFd, name: &CStr) -> io::Result<Option<EntryStat>> {
    // SAFETY: `libc::stat` is a plain C POD struct where all-zero bits are
    // valid prior to initialization by `fstatat`.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `dir` is a live borrowed directory fd, `name` is a valid
    // NUL-terminated `CStr`, and `&raw mut st` is a valid aligned writable
    // buffer pointer.
    let rc = unsafe {
        libc::fstatat(
            dir.as_fd().as_raw_fd(),
            name.as_ptr(),
            &raw mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc == 0 {
        let kind = match st.st_mode & libc::S_IFMT {
            libc::S_IFDIR => EntryKind::Dir,
            libc::S_IFREG => EntryKind::File,
            libc::S_IFLNK => EntryKind::Symlink,
            _ => EntryKind::Other,
        };
        #[expect(
            clippy::allow_attributes,
            reason = "st_dev and st_ino integer widths vary across Unix targets"
        )]
        #[allow(
            clippy::unnecessary_cast,
            reason = "st_dev/st_ino match u64 on some Unix targets and are narrower on others"
        )]
        return Ok(Some(EntryStat {
            kind,
            dev: st.st_dev as u64,
            ino: st.st_ino as u64,
        }));
    }
    let err = io::Error::last_os_error();
    if err.kind() == io::ErrorKind::NotFound {
        Ok(None)
    } else {
        Err(err)
    }
}

/// Inspect the entry `name` relative to `dir` without following symlinks
/// (`AT_SYMLINK_NOFOLLOW`), returning only its coarse `EntryKind`.
pub(crate) fn fstatat_nofollow(dir: &impl AsFd, name: &CStr) -> io::Result<Option<EntryKind>> {
    Ok(fstatat_stat_nofollow(dir, name)?.map(|s| s.kind))
}

/// Read the target bytes of symbolic link `name` relative to `dir`.
pub(crate) fn readlinkat(dir: &impl AsFd, name: &CStr) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; 256];
    loop {
        // SAFETY: `dir` is a live borrowed directory fd, `name` is a valid
        // NUL-terminated `CStr`, and `buf` is a valid writable buffer of length
        // `buf.len()`.
        let n = unsafe {
            libc::readlinkat(
                dir.as_fd().as_raw_fd(),
                name.as_ptr(),
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let n = n as usize;
        if n < buf.len() {
            buf.truncate(n);
            return Ok(buf);
        }
        if buf.len() >= 1 << 20 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "symlink target exceeds maximum supported length",
            ));
        }
        buf.resize(buf.len() * 2, 0);
    }
}

fn clear_errno() {
    // SAFETY: `errno_ptr()` returns a valid, aligned pointer to this thread's
    // thread-local `errno` slot, dereferenced on the same thread without
    // creating overlapping Rust references.
    unsafe {
        *super::errno_ptr() = 0;
    }
}

#[must_use = "dropping DirGuard immediately closes the DIR handle"]
struct DirGuard(*mut libc::DIR);

impl Drop for DirGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a valid `DIR*` returned by `fdopendir` and
        // closed exactly once here.
        unsafe {
            libc::closedir(self.0);
        }
    }
}

/// Return `true` if the open directory `dir_fd` contains no entries other than
/// `.` and `..`. Takes ownership of `dir_fd`.
pub(crate) fn dir_fd_is_empty(dir_fd: OwnedFd) -> io::Result<bool> {
    let raw_fd = dir_fd.into_raw_fd();
    // SAFETY: `raw_fd` is a valid open directory fd whose ownership transfers
    // to `fdopendir` on success; on failure we reclaim and close it below.
    let dirp = unsafe { libc::fdopendir(raw_fd) };
    if dirp.is_null() {
        let err = io::Error::last_os_error();
        // SAFETY: `fdopendir` failed, so `raw_fd` was not adopted and must be
        // closed to avoid leaking the descriptor.
        unsafe {
            let _ = OwnedFd::from_raw_fd(raw_fd);
        }
        return Err(err);
    }
    let _guard = DirGuard(dirp);

    loop {
        clear_errno();
        // SAFETY: `dirp` is a valid live `DIR*` owned exclusively by `_guard`.
        let entry = unsafe { libc::readdir(dirp) };
        if entry.is_null() {
            let err = io::Error::last_os_error();
            if err.raw_os_error().unwrap_or(0) != 0 {
                return Err(err);
            }
            return Ok(true);
        }
        // SAFETY: `entry` is non-null and valid until the next `readdir` or
        // `closedir`; `&raw const (*entry).d_name` projects to the start of
        // `d_name` without creating an intermediate `&[libc::c_char; N]`
        // reference over a variable-length `dirent` record while preserving
        // `entry`'s provenance, and `d_name` is a NUL-terminated C string.
        let name = unsafe { CStr::from_ptr((&raw const (*entry).d_name).cast::<libc::c_char>()) };
        let bytes = name.to_bytes();
        if bytes != b"." && bytes != b".." {
            return Ok(false);
        }
    }
}

/// List all entry names (excluding `.` and `..`) inside the open directory
/// `dir`, without consuming or closing `dir`.
pub(crate) fn read_dir_entry_names(dir: &impl AsFd) -> io::Result<Vec<CString>> {
    let dup_fd = dir.as_fd().try_clone_to_owned()?.into_raw_fd();
    // SAFETY: `dup_fd` is a valid open directory fd whose ownership transfers
    // to `fdopendir` on success; on failure we reclaim and close it below.
    let dirp = unsafe { libc::fdopendir(dup_fd) };
    if dirp.is_null() {
        let err = io::Error::last_os_error();
        // SAFETY: `fdopendir` failed, so `dup_fd` was not adopted and must be
        // closed to avoid leaking the descriptor.
        unsafe {
            let _ = OwnedFd::from_raw_fd(dup_fd);
        }
        return Err(err);
    }
    let _guard = DirGuard(dirp);
    // SAFETY: `dirp` is a valid live `DIR*` owned exclusively by `_guard`.
    unsafe {
        libc::rewinddir(dirp);
    }

    let mut names = Vec::new();
    loop {
        clear_errno();
        // SAFETY: `dirp` is a valid live `DIR*` owned exclusively by `_guard`.
        let entry = unsafe { libc::readdir(dirp) };
        if entry.is_null() {
            let err = io::Error::last_os_error();
            if err.raw_os_error().unwrap_or(0) != 0 {
                return Err(err);
            }
            return Ok(names);
        }
        // SAFETY: `entry` is non-null and valid until the next `readdir` or
        // `closedir`; `&raw const (*entry).d_name` projects to the start of
        // `d_name` without creating an intermediate `&[libc::c_char; N]`
        // reference over a variable-length `dirent` record while preserving
        // `entry`'s provenance, and `d_name` is a NUL-terminated C string.
        let name = unsafe { CStr::from_ptr((&raw const (*entry).d_name).cast::<libc::c_char>()) };
        let bytes = name.to_bytes();
        if bytes != b"." && bytes != b".." {
            names.push(name.to_owned());
        }
    }
}

/// Unlink a file, symlink, or (when `remove_dir` is true) empty directory
/// `name` relative to `dir`.
pub(crate) fn unlinkat(dir: &impl AsFd, name: &CStr, remove_dir: bool) -> io::Result<()> {
    let flags = if remove_dir { libc::AT_REMOVEDIR } else { 0 };
    // SAFETY: `dir` is a live borrowed directory fd and `name` is a valid
    // NUL-terminated `CStr`.
    let rc = unsafe { libc::unlinkat(dir.as_fd().as_raw_fd(), name.as_ptr(), flags) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Create a symbolic link `link_name` pointing to `target` relative to `dir`.
pub(crate) fn symlinkat(target: &CStr, dir: &impl AsFd, link_name: &CStr) -> io::Result<()> {
    // SAFETY: `dir` is a live borrowed directory fd and `target` / `link_name`
    // are valid NUL-terminated `CStr`s.
    let rc =
        unsafe { libc::symlinkat(target.as_ptr(), dir.as_fd().as_raw_fd(), link_name.as_ptr()) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Atomically rename `old_name` under `old_dir` to `new_name` under `new_dir`.
pub(crate) fn renameat(
    old_dir: &impl AsFd,
    old_name: &CStr,
    new_dir: &impl AsFd,
    new_name: &CStr,
) -> io::Result<()> {
    // SAFETY: `old_dir` and `new_dir` are live borrowed directory fds and
    // `old_name` / `new_name` are valid NUL-terminated `CStr`s.
    let rc = unsafe {
        libc::renameat(
            old_dir.as_fd().as_raw_fd(),
            old_name.as_ptr(),
            new_dir.as_fd().as_raw_fd(),
            new_name.as_ptr(),
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Atomically rename `old_name` under `old_dir` to `new_name` under `new_dir`
/// without replacing an existing entry at `new_name`.
///
/// Uses `renameatx_np(..., RENAME_EXCL)` on macOS and `SYS_renameat2(...,
/// RENAME_NOREPLACE)` on Linux. Returns `ENOSYS` on platforms without a native
/// atomic no-replace rename primitive, and `EOPNOTSUPP`/`ENOTSUP`/`EINVAL` on
/// filesystems that do not support the flag.
pub(crate) fn renameat_noreplace(
    old_dir: &impl AsFd,
    old_name: &CStr,
    new_dir: &impl AsFd,
    new_name: &CStr,
) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: `old_dir` and `new_dir` are live borrowed directory fds and
        // `old_name` / `new_name` are valid NUL-terminated `CStr`s.
        let rc = unsafe {
            libc::renameatx_np(
                old_dir.as_fd().as_raw_fd(),
                old_name.as_ptr(),
                new_dir.as_fd().as_raw_fd(),
                new_name.as_ptr(),
                libc::RENAME_EXCL,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        #[expect(
            clippy::allow_attributes,
            reason = "c_long/c_ulong match raw fd/flag widths only on 32-bit Linux"
        )]
        #[allow(
            clippy::unnecessary_cast,
            reason = "widen syscall integer arguments to c_long/c_ulong across 32-bit and 64-bit Linux"
        )]
        let (old_fd, new_fd, flags) = (
            old_dir.as_fd().as_raw_fd() as libc::c_long,
            new_dir.as_fd().as_raw_fd() as libc::c_long,
            libc::RENAME_NOREPLACE as libc::c_ulong,
        );
        // SAFETY: `old_dir` and `new_dir` are live borrowed directory fds,
        // `old_name` / `new_name` are valid NUL-terminated `CStr`s, and the
        // integer arguments are widened to `c_long`/`c_ulong` to match
        // variadic `libc::syscall(c_long, ...)` ABI extraction for
        // `SYS_renameat2`.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                old_fd,
                old_name.as_ptr(),
                new_fd,
                new_name.as_ptr(),
                flags,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (old_dir, old_name, new_dir, new_name);
        Err(io::Error::from_raw_os_error(libc::ENOSYS))
    }
}

/// Create a hard link `new_name` under `new_dir` referring to `old_name` under
/// `old_dir` without following symlinks (`flags = 0`).
pub(crate) fn linkat(
    old_dir: &impl AsFd,
    old_name: &CStr,
    new_dir: &impl AsFd,
    new_name: &CStr,
) -> io::Result<()> {
    // SAFETY: `old_dir` and `new_dir` are live borrowed directory fds and
    // `old_name` / `new_name` are valid NUL-terminated `CStr`s.
    let rc = unsafe {
        libc::linkat(
            old_dir.as_fd().as_raw_fd(),
            old_name.as_ptr(),
            new_dir.as_fd().as_raw_fd(),
            new_name.as_ptr(),
            0,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::os::unix::fs::OpenOptionsExt;

    fn open_dir_fd(path: &std::path::Path) -> OwnedFd {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY)
            .open(path)
            .expect("open directory");
        OwnedFd::from(file)
    }

    #[test]
    fn read_dir_entry_names_preserves_dir_fd_and_ignores_stale_errno() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        std::fs::write(tmp.path().join("alpha"), b"a").expect("write alpha");
        std::fs::write(tmp.path().join("beta"), b"b").expect("write beta");

        let dir_fd = open_dir_fd(tmp.path());

        // Pre-populate thread-local `errno` with a stale error before each read
        // to ensure `clear_errno()` clears it before `readdir`.
        // SAFETY: `errno_ptr()` returns this thread's live, aligned `errno`
        // slot, accessed exclusively on the current thread.
        unsafe {
            *super::super::errno_ptr() = libc::EXDEV;
        }
        let mut first: Vec<Vec<u8>> = read_dir_entry_names(&dir_fd)
            .expect("first read_dir_entry_names")
            .into_iter()
            .map(|c| c.into_bytes())
            .collect();
        first.sort();
        assert_eq!(first, vec![b"alpha".to_vec(), b"beta".to_vec()]);

        // Repeated call on the same borrowed `dir_fd` verifies `try_clone_to_owned`
        // did not close `dir_fd` and `rewinddir` resets the stream.
        // SAFETY: `errno_ptr()` returns this thread's live, aligned `errno`
        // slot, accessed exclusively on the current thread.
        unsafe {
            *super::super::errno_ptr() = libc::ENOENT;
        }
        let mut second: Vec<Vec<u8>> = read_dir_entry_names(&dir_fd)
            .expect("second read_dir_entry_names")
            .into_iter()
            .map(|c| c.into_bytes())
            .collect();
        second.sort();
        assert_eq!(second, vec![b"alpha".to_vec(), b"beta".to_vec()]);
    }

    #[test]
    fn dir_fd_is_empty_ignores_stale_errno() {
        let tmp = tempfile::TempDir::new().expect("tempdir");

        let empty_fd = open_dir_fd(tmp.path());
        // SAFETY: `errno_ptr()` returns this thread's live, aligned `errno`
        // slot, accessed exclusively on the current thread.
        unsafe {
            *super::super::errno_ptr() = libc::EXDEV;
        }
        assert!(dir_fd_is_empty(empty_fd).expect("empty dir check"));

        std::fs::write(tmp.path().join("entry"), b"x").expect("write entry");
        let nonempty_fd = open_dir_fd(tmp.path());
        // SAFETY: `errno_ptr()` returns this thread's live, aligned `errno`
        // slot, accessed exclusively on the current thread.
        unsafe {
            *super::super::errno_ptr() = libc::EXDEV;
        }
        assert!(!dir_fd_is_empty(nonempty_fd).expect("non-empty dir check"));
    }

    #[test]
    fn renameat_and_linkat_operate_relative_to_directory_fds() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let dir_fd = open_dir_fd(tmp.path());

        std::fs::write(tmp.path().join("src.txt"), b"v1").expect("write src");
        std::fs::write(tmp.path().join("dst.txt"), b"old").expect("write dst");

        // linkat creates a hard link sharing the same (dev, ino) and fails if destination exists.
        linkat(&dir_fd, c"src.txt", &dir_fd, c"hard.txt").expect("linkat");
        let src_stat = fstatat_stat_nofollow(&dir_fd, c"src.txt")
            .expect("stat src")
            .expect("src exists");
        let hard_stat = fstatat_stat_nofollow(&dir_fd, c"hard.txt")
            .expect("stat hard")
            .expect("hard exists");
        assert_eq!(src_stat.dev, hard_stat.dev);
        assert_eq!(src_stat.ino, hard_stat.ino);

        let exists_err = linkat(&dir_fd, c"src.txt", &dir_fd, c"dst.txt").unwrap_err();
        assert_eq!(exists_err.kind(), io::ErrorKind::AlreadyExists);

        // renameat atomically replaces an existing entry within the same directory FD.
        renameat(&dir_fd, c"src.txt", &dir_fd, c"dst.txt").expect("renameat");
        assert!(
            fstatat_nofollow(&dir_fd, c"src.txt")
                .expect("stat moved src")
                .is_none()
        );
        assert_eq!(
            std::fs::read(tmp.path().join("dst.txt")).expect("read dst"),
            b"v1"
        );
        let dst_stat = fstatat_stat_nofollow(&dir_fd, c"dst.txt")
            .expect("stat dst")
            .expect("dst exists");
        assert_eq!(dst_stat.ino, hard_stat.ino);

        // renameat reports NotFound when source is missing.
        let missing_err = renameat(&dir_fd, c"missing.txt", &dir_fd, c"dst.txt").unwrap_err();
        assert_eq!(missing_err.kind(), io::ErrorKind::NotFound);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn renameat_noreplace_installs_exclusively_across_dirs_and_refuses_existing_targets() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::TempDir::new().expect("tempdir");
        let outside = tmp.path().join("outside");
        let work = tmp.path().join("work");
        let stage = work.join("stage");
        std::fs::create_dir(&outside).expect("create outside");
        std::fs::create_dir(&work).expect("create work");
        std::fs::create_dir(&stage).expect("create stage");

        let work_fd = open_dir_fd(&work);
        let stage_fd = open_dir_fd(&stage);

        // Move from staging subdir to parent dir when destination is absent.
        std::fs::write(stage.join("staged.txt"), b"fresh").expect("write staged");
        let staged_stat = fstatat_stat_nofollow(&stage_fd, c"staged.txt")
            .expect("stat staged")
            .expect("staged exists");
        renameat_noreplace(&stage_fd, c"staged.txt", &work_fd, c"published.txt")
            .expect("renameat_noreplace");
        assert!(
            fstatat_nofollow(&stage_fd, c"staged.txt")
                .expect("stat moved staged")
                .is_none()
        );
        let pub_stat = fstatat_stat_nofollow(&work_fd, c"published.txt")
            .expect("stat published")
            .expect("published exists");
        assert_eq!(pub_stat.dev, staged_stat.dev);
        assert_eq!(pub_stat.ino, staged_stat.ino);
        assert_eq!(
            std::fs::read(work.join("published.txt")).expect("read published"),
            b"fresh"
        );

        // Existing regular file: refused with AlreadyExists, both source and target preserved.
        std::fs::write(stage.join("collision.txt"), b"new").expect("write collision");
        let file_err = renameat_noreplace(&stage_fd, c"collision.txt", &work_fd, c"published.txt")
            .unwrap_err();
        assert_eq!(file_err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            std::fs::read(work.join("published.txt")).expect("read published"),
            b"fresh"
        );
        assert_eq!(
            std::fs::read(stage.join("collision.txt")).expect("read collision"),
            b"new"
        );

        // Existing live symlink: refused with AlreadyExists without modifying target.
        let outside_file = outside.join("victim.txt");
        std::fs::write(&outside_file, b"keep").expect("write outside");
        symlink(&outside_file, work.join("live-link.txt")).expect("symlink live");
        let live_err = renameat_noreplace(&stage_fd, c"collision.txt", &work_fd, c"live-link.txt")
            .unwrap_err();
        assert_eq!(live_err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            fstatat_nofollow(&work_fd, c"live-link.txt").expect("stat live link"),
            Some(EntryKind::Symlink)
        );
        assert_eq!(std::fs::read(&outside_file).expect("read outside"), b"keep");

        // Existing dangling symlink: refused with AlreadyExists without creating target.
        let dangling_target = outside.join("missing.txt");
        symlink(&dangling_target, work.join("dangling-link.txt")).expect("symlink dangling");
        let dangling_err =
            renameat_noreplace(&stage_fd, c"collision.txt", &work_fd, c"dangling-link.txt")
                .unwrap_err();
        assert_eq!(dangling_err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            fstatat_nofollow(&work_fd, c"dangling-link.txt").expect("stat dangling link"),
            Some(EntryKind::Symlink)
        );
        assert!(!dangling_target.exists());

        // Existing empty and non-empty directories: refused with AlreadyExists.
        std::fs::create_dir(work.join("empty-dir")).expect("create empty dir");
        let empty_dir_err =
            renameat_noreplace(&stage_fd, c"collision.txt", &work_fd, c"empty-dir").unwrap_err();
        assert_eq!(empty_dir_err.kind(), io::ErrorKind::AlreadyExists);
        assert!(work.join("empty-dir").is_dir());

        std::fs::create_dir(work.join("nonempty-dir")).expect("create nonempty dir");
        std::fs::write(work.join("nonempty-dir/item"), b"x").expect("write item");
        let nonempty_dir_err =
            renameat_noreplace(&stage_fd, c"collision.txt", &work_fd, c"nonempty-dir").unwrap_err();
        assert_eq!(nonempty_dir_err.kind(), io::ErrorKind::AlreadyExists);
        assert!(work.join("nonempty-dir").is_dir());

        // Missing source: reports NotFound.
        let missing_err =
            renameat_noreplace(&stage_fd, c"absent.txt", &work_fd, c"fresh.txt").unwrap_err();
        assert_eq!(missing_err.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn openat_dir_search_nofollow_traverses_execute_only_dirs_and_rejects_symlinks() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::TempDir::new().expect("tempdir");
        let real_dir = tmp.path().join("real");
        let child_dir = real_dir.join("child");
        std::fs::create_dir_all(&child_dir).expect("create dirs");
        let link_dir = tmp.path().join("link");
        symlink(&real_dir, &link_dir).expect("create symlink");
        let file = tmp.path().join("file.txt");
        std::fs::write(&file, b"hi").expect("write file");

        let root_fd = open_dir_fd(tmp.path());
        assert!(openat_dir_search_nofollow(&root_fd, c"link").is_err());
        assert!(openat_dir_search_nofollow(&root_fd, c"file.txt").is_err());

        let search_fd = openat_dir_search_nofollow(&root_fd, c"real").expect("open real");
        let child_fd = openat_dir_nofollow(&search_fd, c"child").expect("open child via search fd");
        assert!(fstatat_stat_nofollow(&child_fd, c".").unwrap().is_some());
        drop(child_fd);
        drop(search_fd);

        if !crate::test_common::skip_if_root(
            "execute-only dir check in openat_dir_search_nofollow_traverses_execute_only_dirs_and_rejects_symlinks",
        ) {
            let mut perms = crate::test_common::PermissionsGuard::new();
            perms.set_mode(&real_dir, 0o111, 0o755);
            let exec_only_fd = openat_dir_search_nofollow(&root_fd, c"real")
                .expect("openat_dir_search_nofollow must traverse 0111 directory");
            let st = fstatat_stat_nofollow(&exec_only_fd, c".")
                .expect("fstatat on search fd")
                .expect("dir stat");
            assert_eq!(st.kind, EntryKind::Dir);
            let child_fd =
                openat_dir_nofollow(&exec_only_fd, c"child").expect("open child beneath 0111 dir");
            drop(child_fd);
            drop(exec_only_fd);

            // `open_dir_search` must also anchor an execute-only (`0111`) directory directly.
            let direct_fd =
                open_dir_search(&real_dir).expect("open_dir_search must anchor 0111 directory");
            let st_direct = fstatat_stat_nofollow(&direct_fd, c".")
                .expect("fstatat on direct search fd")
                .expect("dir stat");
            assert_eq!(st_direct.kind, EntryKind::Dir);
            let child_via_direct = openat_dir_nofollow(&direct_fd, c"child")
                .expect("open child beneath direct 0111 dir");
            drop(child_via_direct);
            drop(direct_fd);

            perms.restore_now(&real_dir);
        }
    }
}
