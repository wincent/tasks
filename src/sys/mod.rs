//! Centralized internal POSIX/`libc` FFI boundary.
//!
//! All production POSIX syscalls without safe `std` equivalents (filesystem
//! `*at` calls, non-blocking FD flags, direct `execve`, session/process-group
//! control, signal handlers, `poll`, `TIOCGWINSZ`, and `localtime_r`/`tzset`)
//! are isolated in this module behind small, safe, RAII-backed wrappers.

pub(crate) mod fs;
pub(crate) mod process;
pub(crate) mod signal;

use std::os::fd::{AsRawFd, BorrowedFd};
use std::sync::Once;

pub(crate) use fs::{
    EntryKind, EntryStat, dir_fd_is_empty, fstatat_nofollow, fstatat_stat_nofollow, geteuid,
    linkat, mkdirat, open_dir_search, openat_append_nofollow, openat_create_excl_nofollow,
    openat_dir_nofollow, openat_dir_search_nofollow, openat_readonly_nofollow,
    read_dir_entry_names, readlinkat, renameat, renameat_noreplace, set_nonblocking, symlinkat,
    unlinkat,
};
pub use process::adopt_inherited_fd;
pub(crate) use process::{
    DirectExecConfig, PreparedExec, configure_new_session, is_executable_access, poll_fd_ready,
    poll_readable, process_group_alive, redirect_stderr_to, signal_pid, signal_process_group,
    spawn_detached_child, spawn_direct_execve, try_signal_pid, wait_child_nowait,
};
#[cfg(test)]
pub(crate) use signal::SIGNAL_TEST_LOCK;
pub(crate) use signal::{InteractiveSignalGuard, WatchSignals, reraise_signal};

/// Return a pointer to the calling thread's thread-local `errno`.
///
/// # Safety
/// Callers must only dereference the returned pointer on the same thread that
/// called `errno_ptr`, without creating overlapping Rust references to `errno`.
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos",
    target_os = "freebsd",
    target_os = "dragonfly",
))]
#[inline]
unsafe fn errno_ptr() -> *mut libc::c_int {
    // SAFETY: `libc::__error` is async-signal-safe and always returns a valid,
    // aligned pointer to the calling thread's thread-local `errno`.
    unsafe { libc::__error() }
}

/// Return a pointer to the calling thread's thread-local `errno`.
///
/// # Safety
/// Callers must only dereference the returned pointer on the same thread that
/// called `errno_ptr`, without creating overlapping Rust references to `errno`.
#[cfg(any(target_os = "linux", target_os = "hurd", target_os = "redox"))]
#[inline]
unsafe fn errno_ptr() -> *mut libc::c_int {
    // SAFETY: `libc::__errno_location` is async-signal-safe and always returns
    // a valid, aligned pointer to the calling thread's thread-local `errno`.
    unsafe { libc::__errno_location() }
}

/// Return a pointer to the calling thread's thread-local `errno`.
///
/// # Safety
/// Callers must only dereference the returned pointer on the same thread that
/// called `errno_ptr`, without creating overlapping Rust references to `errno`.
#[cfg(any(
    target_os = "android",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "cygwin",
))]
#[inline]
unsafe fn errno_ptr() -> *mut libc::c_int {
    // SAFETY: `libc::__errno` is async-signal-safe and always returns a valid,
    // aligned pointer to the calling thread's thread-local `errno`.
    unsafe { libc::__errno() }
}

/// Return a pointer to the calling thread's thread-local `errno`.
///
/// # Safety
/// Callers must only dereference the returned pointer on the same thread that
/// called `errno_ptr`, without creating overlapping Rust references to `errno`.
#[cfg(any(target_os = "solaris", target_os = "illumos"))]
#[inline]
unsafe fn errno_ptr() -> *mut libc::c_int {
    // SAFETY: `libc::___errno` is async-signal-safe and always returns a
    // valid, aligned pointer to the calling thread's thread-local `errno`.
    unsafe { libc::___errno() }
}

/// Query the terminal column width of `fd` via `ioctl(TIOCGWINSZ)`.
/// Returns `0` if `fd` is not a TTY or the query fails.
pub(crate) fn terminal_columns_fd(fd: BorrowedFd<'_>) -> usize {
    // SAFETY: `libc::winsize` is a plain C struct of integers where an
    // all-zero bit pattern is valid.
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is a live `BorrowedFd<'_>` valid for the duration of this
    // call, and `&raw mut ws` is a valid, aligned writable `libc::winsize`
    // pointer for `TIOCGWINSZ`; if `fd` is not a TTY, `ioctl` returns `-1`
    // without modifying the result and `terminal_columns_fd` returns `0`.
    let rc = unsafe { libc::ioctl(fd.as_raw_fd(), libc::TIOCGWINSZ, &raw mut ws) };
    if rc == 0 { ws.ws_col as usize } else { 0 }
}

/// Compute the local timezone offset in minutes at `unix_secs` using
/// `libc::localtime_r` (`tm_gmtoff`), falling back to UTC (0) on failure.
pub(crate) fn local_offset_minutes(unix_secs: i64) -> i32 {
    // `libc` 0.2 only binds `tzset` on Windows, not Unix, and POSIX does not
    // require `localtime_r` to call `tzset` implicitly.
    unsafe extern "C" {
        fn tzset();
    }
    static TZ_INIT: Once = Once::new();
    // SAFETY: `tzset()` initializes process timezone globals from `TZ` once
    // via `Once`. This program never mutates `TZ` or other process environment
    // variables after startup, so no thread races on the environment during
    // `tzset()` or subsequent `localtime_r()` calls.
    TZ_INIT.call_once(|| unsafe {
        tzset();
    });
    #[expect(
        clippy::allow_attributes,
        reason = "libc::time_t width varies across Unix targets"
    )]
    #[allow(
        clippy::unnecessary_cast,
        reason = "libc::time_t is i64 on 64-bit Unix targets and narrower on 32-bit targets"
    )]
    let t = unix_secs as libc::time_t;
    #[expect(
        clippy::allow_attributes,
        reason = "libc::time_t width varies across Unix targets"
    )]
    #[allow(
        clippy::unnecessary_cast,
        reason = "libc::time_t is i64 on 64-bit Unix targets and narrower on 32-bit targets"
    )]
    if t as i64 != unix_secs {
        return 0;
    }
    // SAFETY: `libc::tm` is a plain C POD struct where all-zero bits are valid
    // prior to initialization by `localtime_r`.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `TZ_INIT` ensures `tzset()` has already completed, `TZ` is never
    // mutated concurrently in-process, and `&raw const t` / `&raw mut tm` are
    // valid non-aliasing stack pointers.
    let res = unsafe { libc::localtime_r(&raw const t, &raw mut tm) };
    if res.is_null() {
        return 0;
    }
    (tm.tm_gmtoff / 60) as i32
}
