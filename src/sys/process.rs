use std::ffi::{CString, OsStr};
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use super::signal::reset_child_signals;

/// Pre-built `execve` payload keeping all `CString` buffers and NULL-terminated
/// pointer tables alive together across `fork` / `execve`.
pub(crate) struct PreparedExec {
    exec_path: CString,
    // Declare pointer tables before their backing `CString` vectors so fields
    // drop in safe order (pointer tables before the buffers they reference).
    argv_ptrs: Vec<*const libc::c_char>,
    _argv_cs: Vec<CString>,
    env_ptrs: Vec<*const libc::c_char>,
    _env_cs: Vec<CString>,
}

// SAFETY: `PreparedExec` owns all backing `CString` heap allocations
// (`_argv_cs`, `_env_cs`) and never mutates or reallocates them after
// construction. `argv_ptrs` and `env_ptrs` contain only pointers into those
// immutable heap allocations plus trailing NULL terminators, so moving
// `PreparedExec` across threads preserves validity of every pointer.
unsafe impl Send for PreparedExec {}
// SAFETY: `PreparedExec` provides only shared read-only access to its
// immutable `CString` heap buffers and pointer tables, with no interior
// mutability, so sharing `&PreparedExec` across threads is sound.
unsafe impl Sync for PreparedExec {}

impl PreparedExec {
    pub(crate) fn new(exec_path: CString, argv_cs: Vec<CString>, env_cs: Vec<CString>) -> Self {
        let mut argv_ptrs: Vec<*const libc::c_char> = argv_cs.iter().map(|s| s.as_ptr()).collect();
        argv_ptrs.push(std::ptr::null());

        let mut env_ptrs: Vec<*const libc::c_char> = env_cs.iter().map(|s| s.as_ptr()).collect();
        env_ptrs.push(std::ptr::null());

        Self {
            exec_path,
            argv_ptrs,
            _argv_cs: argv_cs,
            env_ptrs,
            _env_cs: env_cs,
        }
    }

    fn exec_path_ptr(&self) -> *const libc::c_char {
        self.exec_path.as_ptr()
    }

    fn argv_ptr(&self) -> *const *const libc::c_char {
        self.argv_ptrs.as_ptr()
    }

    fn env_ptr(&self) -> *const *const libc::c_char {
        self.env_ptrs.as_ptr()
    }

    /// Invoke `libc::execve` directly with the prepared path, argv, and envp.
    ///
    /// # Safety
    /// Must only be called in a forked child process (e.g. inside
    /// `Command::pre_exec`), as `execve` replaces the current process image.
    /// Async-signal-safe: performs only pointer reads and the `execve` syscall.
    unsafe fn execve(&self) -> io::Error {
        // SAFETY: `self` owns live NUL-terminated `CString`s for `exec_path`,
        // `_argv_cs`, and `_env_cs`, and `argv_ptrs`/`env_ptrs` are valid
        // NULL-terminated arrays of pointers into those buffers. Caller upholds
        // the `# Safety` contract that this runs only in a forked child.
        unsafe {
            libc::execve(self.exec_path_ptr(), self.argv_ptr(), self.env_ptr());
        }
        io::Error::last_os_error()
    }
}

/// Invoke `libc::dup2(oldfd, newfd)`, retrying on `EINTR` per POSIX.
///
/// Async-signal-safe: invokes only `dup2` and reads `errno`.
///
/// # Safety
/// `oldfd` must be a valid open file descriptor, and overwriting `newfd` must
/// be safe with respect to descriptor ownership in the current process (for
/// example redirecting `STDOUT_FILENO`/`STDERR_FILENO`).
unsafe fn dup2_retry_eintr(oldfd: RawFd, newfd: RawFd) -> io::Result<()> {
    loop {
        // SAFETY: Caller upholds `# Safety` on `oldfd` and `newfd`; `dup2`
        // takes no pointer arguments and is async-signal-safe.
        if unsafe { libc::dup2(oldfd, newfd) } != -1 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EINTR) {
            return Err(err);
        }
    }
}

pub(crate) struct DirectExecConfig<'a> {
    pub(crate) dir: Option<&'a Path>,
    pub(crate) stdin: Stdio,
    pub(crate) stdout: Stdio,
    pub(crate) stderr: Stdio,
    pub(crate) new_session: bool,
    pub(crate) stdout_to_stderr: bool,
    pub(crate) inherit_files: &'a [File],
}

/// Spawn `prepared` via `Command::spawn` with direct `libc::execve` inside
/// `pre_exec`.
///
/// Rust's `std::process::Command::spawn` delegates to `execvp` on Unix, which
/// silently falls back to `/bin/sh` on `ENOEXEC`. Invoking `libc::execve`
/// directly in `pre_exec` preserves `ENOEXEC` failures (exit 127 without shell
/// fallback) while reusing `Command::spawn`'s stdio setup, `chdir`, `fork`,
/// and error-pipe propagation (all of which run before `pre_exec`).
///
/// Owning `prepared` inside the `pre_exec` closure enforces structurally that
/// every `execve` buffer stays alive across `fork`/`execve` with intact
/// pointer provenance (no pointer-to-`usize` round-trip), and constructing the
/// `Command` internally guarantees no post-`pre_exec` `Command` configuration
/// (such as `Command::env`) can be silently bypassed.
pub(crate) fn spawn_direct_execve(
    prepared: PreparedExec,
    config: DirectExecConfig<'_>,
) -> io::Result<Child> {
    let mut cmd = Command::new(OsStr::from_bytes(prepared.exec_path.as_bytes()));
    if let Some(d) = config.dir {
        cmd.current_dir(d);
    }
    cmd.stdin(config.stdin)
        .stdout(config.stdout)
        .stderr(config.stderr);
    let DirectExecConfig {
        new_session,
        stdout_to_stderr,
        inherit_files,
        ..
    } = config;
    let inherit_fds: Vec<RawFd> = inherit_files.iter().map(|f| f.as_raw_fd()).collect();
    // SAFETY: Runs in the forked child before `execve` and only invokes
    // async-signal-safe libc calls (`setsid`, `dup2`, `fcntl`, `sigemptyset`,
    // `sigaddset`, `sigaction`, `sigprocmask`, `execve`) and raw pointer reads
    // into `prepared` and `inherit_fds`, both owned by the closure and never
    // mutated or dropped in the child. `inherit_files` stays borrowed across
    // `cmd.spawn()`, so every fd in `inherit_fds` remains live until after
    // `fork`.
    unsafe {
        cmd.pre_exec(move || {
            if new_session && libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            if stdout_to_stderr {
                dup2_retry_eintr(libc::STDERR_FILENO, libc::STDOUT_FILENO)?;
            }
            for &fd in &inherit_fds {
                if fd >= 0 {
                    let flags = libc::fcntl(fd, libc::F_GETFD);
                    if flags < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    if (flags & libc::FD_CLOEXEC) != 0
                        && libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0
                    {
                        return Err(io::Error::last_os_error());
                    }
                }
            }
            reset_child_signals();
            Err(prepared.execve())
        });
    }
    cmd.spawn()
}

/// Check whether `path` is executable by the current user via `access(X_OK)`.
pub(crate) fn is_executable_access(path: &Path) -> bool {
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `c_path` is a live, NUL-terminated `CString` valid for the
    // duration of `access`.
    unsafe { libc::access(c_path.as_ptr(), libc::X_OK) == 0 }
}

/// Configure `cmd` to reset `SIGINT`/`SIGTERM`/`SIGPIPE` dispositions and
/// unblock `SIGINT`/`SIGTERM` in the child before `exec`.
pub(crate) fn configure_reset_child_signals(cmd: &mut Command) {
    // SAFETY: Runs in the forked child before `execve` and only calls
    // `reset_child_signals()`, which performs async-signal-safe `sigaction`
    // and `sigprocmask` calls.
    unsafe {
        cmd.pre_exec(|| {
            reset_child_signals();
            Ok(())
        });
    }
}

/// Configure `cmd` to start a new session and process group (`setsid()`) in
/// the forked child before `exec`.
pub(crate) fn configure_new_session(cmd: &mut Command) {
    // SAFETY: Runs in the forked child before `execve` and only calls
    // `setsid()`, which is async-signal-safe and places the child in its own
    // session and process group.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Configure a detached child command to start a new session (`setsid`), clear
/// `FD_CLOEXEC` on `inherit_fd` so it is inherited across `exec`, and reset
/// child signals to default dispositions.
///
/// The caller must keep the descriptor backing `inherit_fd` open until
/// `cmd.spawn()` returns.
pub(crate) fn configure_detached_child(cmd: &mut Command, inherit_fd: &impl AsFd) {
    let raw_fd = inherit_fd.as_fd().as_raw_fd();
    // SAFETY: Runs in the forked child before `execve` and only invokes
    // async-signal-safe libc calls (`setsid`, `fcntl`, and
    // `reset_child_signals`). `fcntl(F_GETFD/F_SETFD)` takes no pointer
    // arguments.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            let flags = libc::fcntl(raw_fd, libc::F_GETFD);
            if flags == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::fcntl(raw_fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) == -1 {
                return Err(io::Error::last_os_error());
            }
            reset_child_signals();
            Ok(())
        });
    }
}

/// Wait until direct child `child_pid` exits without reaping it (`WNOWAIT`), so
/// its PID cannot be recycled while concurrent signalers may still call `kill`.
pub(crate) fn wait_child_nowait(child_pid: u32) {
    loop {
        // SAFETY: `libc::siginfo_t` is a plain C POD struct where all-zero
        // bits are valid prior to initialization by `waitid`.
        let mut siginfo: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `&mut siginfo` is a valid, aligned writable `libc::siginfo_t`
        // buffer, and `WNOWAIT` leaves `child_pid` unreaped so the caller can
        // later reap it with `child.wait()`.
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                child_pid as libc::id_t,
                &mut siginfo,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if rc == 0 {
            break;
        }
        if io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            break;
        }
    }
}

/// Poll `N` borrowed file descriptors for `POLLIN` readiness.
///
/// Returns `Ok(Some(ready))` with `ready[i] == true` when `fds[i]` reported
/// any `revents != 0`, `Ok(None)` on timeout (`poll` returned `0`), or
/// `Err(e)` on syscall error (including `ErrorKind::Interrupted` for `EINTR`).
pub(crate) fn poll_readable<const N: usize>(
    fds: [BorrowedFd<'_>; N],
    timeout: Option<Duration>,
) -> io::Result<Option<[bool; N]>> {
    let timeout_ms: libc::c_int = match timeout {
        Some(dur) => dur.as_millis().min(i32::MAX as u128) as libc::c_int,
        None => -1,
    };
    let mut pfds = [libc::pollfd {
        fd: -1,
        events: libc::POLLIN,
        revents: 0,
    }; N];
    for (slot, fd) in pfds.iter_mut().zip(fds) {
        slot.fd = fd.as_raw_fd();
    }
    // SAFETY: `pfds` is a valid `N`-element initialized `libc::pollfd` array
    // matching `nfds = N`, and every fd is a live `BorrowedFd<'_>` valid for
    // the duration of this call.
    let rc = unsafe { libc::poll(pfds.as_mut_ptr(), N as libc::nfds_t, timeout_ms) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    if rc == 0 {
        return Ok(None);
    }
    let mut ready = [false; N];
    for (out, pfd) in ready.iter_mut().zip(pfds) {
        *out = pfd.revents != 0;
    }
    Ok(Some(ready))
}

/// Wait until `fd` becomes readable or `timeout` elapses (retrying `EINTR`).
/// Returns `true` if `fd` became readable, `false` on timeout or error.
pub(crate) fn poll_fd_ready(fd: BorrowedFd<'_>, timeout: Option<Duration>) -> bool {
    let deadline = timeout.map(|d| Instant::now() + d);
    loop {
        let rem = deadline.map(|dl| dl.saturating_duration_since(Instant::now()));
        match poll_readable([fd], rem) {
            Ok(Some([ready])) if ready => return true,
            Ok(Some(_)) | Ok(None) => return false,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                if deadline.is_some_and(|dl| Instant::now() >= dl) {
                    return false;
                }
                continue;
            }
            Err(_) => return false,
        }
    }
}

/// Send signal `sig` to a single process `pid` (`pid > 0`).
pub(crate) fn signal_pid(pid: u32, sig: i32) {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return;
    };
    if pid <= 0 {
        return;
    }
    // SAFETY: `pid > 0` targets a single specific process (never `0` or `-1`).
    // Callers guarantee `pid` is an unreaped child so its PID cannot be reused
    // during signaling.
    unsafe {
        libc::kill(pid, sig);
    }
}

/// Send signal `sig` to process group `-pgid` (`pgid > 1`).
pub(crate) fn signal_process_group(pgid: u32, sig: i32) {
    let Ok(pgid) = libc::pid_t::try_from(pgid) else {
        return;
    };
    if pgid <= 1 {
        return;
    }
    // SAFETY: `pgid > 1`, so `-pgid < -1` targets only that specific process
    // group (never `0` or `-1`). Callers guarantee the session leader child
    // has not been reaped while signaling its group.
    unsafe {
        libc::kill(-pgid, sig);
    }
}

/// Check whether any process remains alive in process group `-pgid` (`pgid > 1`).
pub(crate) fn process_group_alive(pgid: u32) -> bool {
    let Ok(pgid) = libc::pid_t::try_from(pgid) else {
        return false;
    };
    if pgid <= 1 {
        return false;
    }
    // SAFETY: `pgid > 1` identifies a child session/process group, and signal
    // `0` only checks existence without delivering a signal.
    let rc = unsafe { libc::kill(-pgid, 0) };
    rc == 0 || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// Redirect `STDERR_FILENO` (fd 2) to `file` via `dup2`, retrying on `EINTR`.
pub(crate) fn redirect_stderr_to(file: &impl AsFd) -> io::Result<()> {
    // SAFETY: `file` is a live borrowed descriptor from `AsFd` and
    // `STDERR_FILENO` is the standard error descriptor slot; `dup2` takes no
    // pointers and leaves `file` valid and owned by the caller.
    unsafe { dup2_retry_eintr(file.as_fd().as_raw_fd(), libc::STDERR_FILENO) }
}

/// Validate an inherited file descriptor (`fd >= 3`), mark it `FD_CLOEXEC` so
/// child processes never inherit it, verify it via `fstat`, and take exclusive
/// ownership of it as a `File`.
///
/// # Safety
///
/// If `fd >= 3` refers to an open file descriptor in this process, the caller
/// must guarantee exclusive ownership of `fd` (for example, a descriptor
/// inherited across `exec` specifically for this worker) and that no other
/// `OwnedFd`, `File`, or handle in the process owns, borrows, or will
/// independently close `fd`. Passing a `< 3` or closed descriptor fails closed
/// with `Err` without adopting it; passing an open descriptor owned elsewhere
/// violates I/O safety (double-close or closing an unrelated descriptor).
pub(crate) unsafe fn adopt_inherited_fd(fd: i32) -> Result<File, String> {
    if fd < 3 {
        return Err(format!("invalid --ready-fd value: {fd}"));
    }
    // SAFETY: `fd >= 3`, and `F_GETFD`/`F_SETFD` take no pointer arguments. If
    // `fd` is not open, `F_GETFD` fails closed (`EBADF`); if open, the caller
    // guarantees exclusive ownership under `# Safety`.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags < 0 {
            return Err(format!(
                "invalid readiness descriptor: {}",
                io::Error::last_os_error()
            ));
        }
        if libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) < 0 {
            return Err(format!(
                "invalid readiness descriptor: {}",
                io::Error::last_os_error()
            ));
        }
    }
    // SAFETY: `fcntl(F_GETFD)` confirmed `fd >= 3` is an open descriptor, and
    // the caller guarantees exclusive ownership under `# Safety`, transferring
    // sole ownership to `file`.
    let file = unsafe { File::from_raw_fd(fd) };
    if let Err(e) = file.metadata() {
        return Err(format!("invalid readiness descriptor: {e}"));
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CStr;

    #[test]
    fn prepared_exec_preserves_pointers_when_moved_into_send_sync_closure() {
        let exec_path = CString::new("/bin/echo").unwrap();
        let argv_cs = vec![
            CString::new("/bin/echo").unwrap(),
            CString::new("hello").unwrap(),
            CString::new("world").unwrap(),
        ];
        let env_cs = vec![
            CString::new("PATH=/usr/bin:/bin").unwrap(),
            CString::new("FOO=new").unwrap(),
            CString::new("BAR=baz").unwrap(),
        ];
        let prepared = PreparedExec::new(exec_path, argv_cs, env_cs);

        type ExecSnapshotFn = Box<dyn FnMut() -> (String, Vec<String>, Vec<String>) + Send + Sync>;
        let closure: ExecSnapshotFn = Box::new(move || {
            // SAFETY: `prepared` is owned by this closure and keeps all backing
            // NUL-terminated `CString` buffers alive; `argv_ptr()` and
            // `env_ptr()` are NULL-terminated arrays of valid pointers into
            // those buffers.
            unsafe {
                let exec_path = CStr::from_ptr(prepared.exec_path_ptr())
                    .to_string_lossy()
                    .into_owned();
                let mut argv = Vec::new();
                let mut p = prepared.argv_ptr();
                while !(*p).is_null() {
                    argv.push(CStr::from_ptr(*p).to_string_lossy().into_owned());
                    p = p.add(1);
                }
                let mut envp = Vec::new();
                let mut e = prepared.env_ptr();
                while !(*e).is_null() {
                    envp.push(CStr::from_ptr(*e).to_string_lossy().into_owned());
                    e = e.add(1);
                }
                (exec_path, argv, envp)
            }
        });

        let (exec_path, argv, envp) = std::thread::spawn(closure).join().unwrap();
        assert_eq!(exec_path, "/bin/echo");
        assert_eq!(argv, vec!["/bin/echo", "hello", "world"]);
        assert_eq!(envp, vec!["PATH=/usr/bin:/bin", "FOO=new", "BAR=baz"]);
    }

    #[test]
    fn adopt_inherited_fd_rejects_invalid_and_sets_cloexec_on_adopted_fd() {
        use std::io::{Read as _, Write as _};
        use std::os::fd::{IntoRawFd, OwnedFd};

        // 1. Rejects invalid fd numbers (< 3) before touching syscalls.
        for bad_fd in [-1, 0, 1, 2] {
            // SAFETY: `bad_fd < 3` is rejected immediately before any syscall
            // or ownership adoption (see `# Safety`).
            let err = unsafe { adopt_inherited_fd(bad_fd) }.unwrap_err();
            assert!(
                err.contains("invalid --ready-fd value"),
                "fd={bad_fd} err={err:?}"
            );
        }

        // 2. Adopts an exclusively owned raw FD >= 3, restores `FD_CLOEXEC`,
        //    and transfers ownership to the returned `File`.
        let (mut r, w) = io::pipe().expect("pipe");
        let raw_w = OwnedFd::from(w).into_raw_fd();
        assert!(raw_w >= 3);
        // SAFETY: `raw_w` is an exclusively owned live pipe write descriptor
        // just released from `OwnedFd::into_raw_fd()`, and `F_GETFD`/`F_SETFD`
        // take no pointer arguments.
        unsafe {
            let flags = libc::fcntl(raw_w, libc::F_GETFD);
            assert!(flags >= 0);
            assert_eq!(
                libc::fcntl(raw_w, libc::F_SETFD, flags & !libc::FD_CLOEXEC),
                0
            );
        }
        // SAFETY: `raw_w >= 3` is an open pipe descriptor owned exclusively by
        // this test after `into_raw_fd()`, transferring sole ownership to
        // `adopted`.
        let mut adopted = unsafe { adopt_inherited_fd(raw_w) }.expect("adopt valid raw fd");
        assert!(
            crate::test_common::fd_has_cloexec(&adopted),
            "adopted readiness fd must have FD_CLOEXEC set"
        );
        adopted.write_all(b"ready\n").expect("write adopted pipe");
        drop(adopted);

        let mut buf = String::new();
        r.read_to_string(&mut buf).expect("read adopted payload");
        assert_eq!(buf, "ready\n");
    }
}
