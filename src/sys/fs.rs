use std::ffi::CStr;
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};

/// Coarse file type returned by `fstatat_nofollow`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryKind {
    Dir,
    Symlink,
    Other,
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

/// Open an existing subdirectory `name` relative to `dir` with
/// `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`.
pub(crate) fn openat_dir_nofollow(dir: &impl AsFd, name: &CStr) -> io::Result<OwnedFd> {
    // SAFETY: `dir` is a live borrowed directory fd and `name` is a valid
    // NUL-terminated `CStr`.
    let fd = unsafe {
        libc::openat(
            dir.as_fd().as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd >= 0` was just returned by `openat`, transferring sole
    // ownership of the new directory descriptor to `OwnedFd`.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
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
pub(crate) fn fstatat_nofollow(dir: &impl AsFd, name: &CStr) -> io::Result<Option<EntryKind>> {
    // SAFETY: `libc::stat` is a plain C POD struct where all-zero bits are
    // valid prior to initialization by `fstatat`.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `dir` is a live borrowed directory fd, `name` is a valid
    // NUL-terminated `CStr`, and `&mut st` is a valid aligned writable buffer.
    let rc = unsafe {
        libc::fstatat(
            dir.as_fd().as_raw_fd(),
            name.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc == 0 {
        let kind = match st.st_mode & libc::S_IFMT {
            libc::S_IFDIR => EntryKind::Dir,
            libc::S_IFLNK => EntryKind::Symlink,
            _ => EntryKind::Other,
        };
        return Ok(Some(kind));
    }
    let err = io::Error::last_os_error();
    if err.kind() == io::ErrorKind::NotFound {
        Ok(None)
    } else {
        Err(err)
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
