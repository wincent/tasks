#![allow(
    dead_code,
    reason = "shared test harness helpers used unevenly across unit and integration test crates"
)]

use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Window dimensions passed to `openpty`.
#[derive(Debug, Clone, Copy)]
pub struct PtySize {
    pub rows: u16,
    pub cols: u16,
}

/// Configuration for [`open_pty`].
#[derive(Debug, Clone, Copy, Default)]
pub struct PtyOptions {
    pub size: Option<PtySize>,
    pub disable_onlcr: bool,
}

/// Open a PTY `(master, slave)` pair wrapped in RAII [`File`] handles.
///
/// Both descriptors have `FD_CLOEXEC` set immediately, optional `winsize` is
/// passed via `&mut libc::winsize`, and `ONLCR` is optionally cleared on the
/// slave so callers can compare raw `\n` bytes.
pub fn open_pty(opts: PtyOptions) -> (File, File) {
    let mut master_fd: libc::c_int = -1;
    let mut slave_fd: libc::c_int = -1;
    let mut ws = opts.size.map(|size| libc::winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    });
    let ws_ptr = ws.as_mut().map_or(std::ptr::null_mut(), std::ptr::from_mut);

    // SAFETY: `&raw mut master_fd` and `&raw mut slave_fd` are valid, aligned
    // writable stack pointers, `name` and `termp` are NULL, and `ws_ptr` is
    // either NULL or points to the live stack-allocated `ws`.
    let rc = unsafe {
        libc::openpty(
            &raw mut master_fd,
            &raw mut slave_fd,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            ws_ptr,
        )
    };
    assert_eq!(rc, 0, "openpty failed: {}", std::io::Error::last_os_error());
    assert!(
        master_fd >= 0 && slave_fd >= 0,
        "openpty returned invalid fds: master={master_fd}, slave={slave_fd}"
    );

    // Wrap both descriptors immediately so any later assertion closes them.
    // SAFETY: `openpty` succeeded and returned distinct, open descriptors
    // (`>= 0`) whose sole ownership is transferred to `master` and `slave`.
    let master = unsafe { File::from_raw_fd(master_fd) };
    // SAFETY: Sole ownership of `slave_fd >= 0` from `openpty` transfers to `slave`.
    let slave = unsafe { File::from_raw_fd(slave_fd) };

    set_cloexec(&master);
    set_cloexec(&slave);

    if opts.disable_onlcr {
        disable_onlcr(&slave);
    }

    (master, slave)
}

/// Duplicate a PTY slave `File` into `(stdin, stdout, stderr)` `Stdio` handles
/// using safe [`File::try_clone`], consuming `slave` so the parent keeps no
/// extra copy open.
pub fn pty_stdio_all(slave: File) -> (Stdio, Stdio, Stdio) {
    let stdin = slave.try_clone().expect("clone pty slave for stdin");
    let stdout = slave.try_clone().expect("clone pty slave for stdout");
    (Stdio::from(stdin), Stdio::from(stdout), Stdio::from(slave))
}

/// Set `O_NONBLOCK` on a file descriptor (e.g. a PTY master).
pub fn set_nonblocking(file: &File) {
    let fd = file.as_raw_fd();
    // SAFETY: `file` is a live owned `File` and `F_GETFL` takes no pointer
    // arguments.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    assert!(
        flags >= 0,
        "fcntl(F_GETFL) failed: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: `file` is a live owned `File` and `F_SETFL` takes only an
    // integer flags mask.
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    assert_eq!(
        rc,
        0,
        "fcntl(F_SETFL, O_NONBLOCK) failed: {}",
        std::io::Error::last_os_error()
    );
}

fn set_cloexec(file: &File) {
    let fd = file.as_raw_fd();
    // SAFETY: `file` is a live owned `File` and `F_GETFD` takes no pointer
    // arguments.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    assert!(
        flags >= 0,
        "fcntl(F_GETFD) failed: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: `file` is a live owned `File` and `F_SETFD` takes only an
    // integer descriptor flags mask.
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) };
    assert_eq!(
        rc,
        0,
        "fcntl(F_SETFD, FD_CLOEXEC) failed: {}",
        std::io::Error::last_os_error()
    );
}

fn disable_onlcr(slave: &File) {
    let fd = slave.as_raw_fd();
    // SAFETY: `libc::termios` is a plain C POD struct where all-zero bits are
    // valid prior to initialization by `tcgetattr`.
    let mut tio: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: `slave` is a live owned PTY descriptor and `&raw mut tio` is a
    // valid, aligned writable `libc::termios` pointer.
    let rc = unsafe { libc::tcgetattr(fd, &raw mut tio) };
    assert_eq!(
        rc,
        0,
        "tcgetattr failed: {}",
        std::io::Error::last_os_error()
    );
    tio.c_oflag &= !libc::ONLCR;
    // SAFETY: `slave` is a live owned PTY descriptor and `&raw const tio`
    // points to an initialized `libc::termios` struct populated by `tcgetattr`.
    let rc = unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw const tio) };
    assert_eq!(
        rc,
        0,
        "tcsetattr failed: {}",
        std::io::Error::last_os_error()
    );
}

/// Query the terminal window dimensions of a PTY descriptor via `TIOCGWINSZ`.
pub fn pty_size(file: &File) -> PtySize {
    // SAFETY: `libc::winsize` is a plain C struct of integers where an
    // all-zero bit pattern is valid prior to `TIOCGWINSZ`.
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: `file` is a live owned PTY descriptor and `&raw mut ws` is a
    // valid, aligned writable `libc::winsize` pointer.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), libc::TIOCGWINSZ, &raw mut ws) };
    assert_eq!(
        rc,
        0,
        "ioctl(TIOCGWINSZ) failed: {}",
        io::Error::last_os_error()
    );
    PtySize {
        rows: ws.ws_row,
        cols: ws.ws_col,
    }
}

/// Return `true` if `ONLCR` is enabled on a PTY descriptor.
pub fn pty_onlcr_enabled(file: &File) -> bool {
    // SAFETY: `libc::termios` is a plain C POD struct where all-zero bits are
    // valid prior to initialization by `tcgetattr`.
    let mut tio: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: `file` is a live owned PTY descriptor and `&raw mut tio` is a
    // valid, aligned writable `libc::termios` pointer.
    let rc = unsafe { libc::tcgetattr(file.as_raw_fd(), &raw mut tio) };
    assert_eq!(rc, 0, "tcgetattr failed: {}", io::Error::last_os_error());
    (tio.c_oflag & libc::ONLCR) != 0
}

/// Create a named pipe (FIFO) at `path` with mode `0o600`.
pub fn make_fifo(path: &Path) {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .unwrap_or_else(|e| panic!("invalid FIFO path {}: {e}", path.display()));
    // SAFETY: `c_path` is a live, NUL-terminated `CString` valid for the
    // duration of `mkfifo`.
    let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
    assert_eq!(
        rc,
        0,
        "mkfifo failed for {}: {}",
        path.display(),
        io::Error::last_os_error()
    );
}

/// RAII handle for a background FIFO writer thread spawned by
/// [`spawn_fifo_writer`].
///
/// Opens the FIFO with `O_RDWR | O_NONBLOCK` synchronously before spawning the
/// writer thread, writes the non-empty payload without blocking, and keeps the
/// descriptor open until the reader drains the buffered bytes (observed via
/// `POLLIN` clearing on the `O_RDWR` descriptor) before closing it to deliver
/// EOF. Keeping the descriptor open until the reader drains eliminates the
/// macOS XNU `fifo_open`/`fifo_close` lost-EOF race where a writer closing
/// during the reader's `open(O_RDONLY)` handshake can clear `SBS_CANTRCVMORE`
/// and leave the reader blocked forever in `read()`.
///
/// Calling [`FifoWriter::finish`] or dropping the handle closes an internal
/// wake pipe so the writer thread exits promptly without deadlocking even if
/// the reader stops early (e.g., byte-cap rejection) or exits before opening
/// the FIFO.
#[derive(Debug)]
#[must_use = "dropping FifoWriter immediately cancels and joins the writer thread"]
pub struct FifoWriter {
    cancel_tx: Option<io::PipeWriter>,
    handle: Option<thread::JoinHandle<io::Result<()>>>,
}

impl FifoWriter {
    /// Signal the writer thread to stop waiting (if it has not already
    /// finished draining) and join it, returning any I/O error from writing.
    pub fn finish(mut self) -> io::Result<()> {
        drop(self.cancel_tx.take());
        match self.handle.take() {
            Some(handle) => handle
                .join()
                .unwrap_or_else(|payload| std::panic::resume_unwind(payload)),
            None => Ok(()),
        }
    }
}

impl Drop for FifoWriter {
    fn drop(&mut self) {
        drop(self.cancel_tx.take());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn poll_fds<const N: usize>(
    entries: [(BorrowedFd<'_>, libc::c_short); N],
    timeout_ms: libc::c_int,
) -> io::Result<[libc::c_short; N]> {
    let mut pfds = [libc::pollfd {
        fd: -1,
        events: 0,
        revents: 0,
    }; N];
    for (slot, (fd, events)) in pfds.iter_mut().zip(entries) {
        slot.fd = fd.as_raw_fd();
        slot.events = events;
    }
    loop {
        // SAFETY: `pfds` is a valid `N`-element initialized `libc::pollfd`
        // array matching `nfds = N`, and every descriptor is a live
        // `BorrowedFd<'_>` valid for the duration of this call.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), N as libc::nfds_t, timeout_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        let mut revents = [0; N];
        for (out, pfd) in revents.iter_mut().zip(pfds) {
            *out = pfd.revents;
        }
        return Ok(revents);
    }
}

fn write_nonblocking_progress(
    file: &mut File,
    payload: &[u8],
    written: &mut usize,
) -> io::Result<bool> {
    while *written < payload.len() {
        match file.write(&payload[*written..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "zero-length FIFO write",
                ));
            }
            Ok(n) => *written += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(err) => return Err(err),
        }
    }
    Ok(true)
}

/// Spawn a background writer for an existing FIFO at `path`.
///
/// Requires a non-empty `payload` so buffer drain (`POLLIN` clearing on the
/// `O_RDWR` descriptor) reliably proves the reader completed `open(O_RDONLY)`
/// and consumed the bytes before the write end closes to deliver EOF.
pub fn spawn_fifo_writer(path: &Path, payload: impl AsRef<[u8]>) -> FifoWriter {
    let payload = payload.as_ref().to_vec();
    assert!(
        !payload.is_empty(),
        "spawn_fifo_writer requires a non-empty payload for {}",
        path.display()
    );

    let mut rw_fd = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .unwrap_or_else(|e| {
            panic!(
                "open FIFO {} with O_RDWR|O_NONBLOCK failed: {e}",
                path.display()
            )
        });
    let meta = rw_fd
        .metadata()
        .unwrap_or_else(|e| panic!("fstat FIFO {} failed: {e}", path.display()));
    assert!(
        meta.file_type().is_fifo(),
        "spawn_fifo_writer expected a FIFO at {}",
        path.display()
    );

    let mut written = 0;
    let initial_done = write_nonblocking_progress(&mut rw_fd, &payload, &mut written)
        .unwrap_or_else(|e| {
            panic!(
                "initial non-blocking FIFO write to {} failed: {e}",
                path.display()
            )
        });

    let (cancel_rx, cancel_tx) = io::pipe().expect("create FIFO writer cancel pipe");
    let handle = thread::spawn(move || -> io::Result<()> {
        if !initial_done {
            while written < payload.len() {
                let [rw_revents, cancel_revents] = poll_fds(
                    [
                        (rw_fd.as_fd(), libc::POLLOUT),
                        (cancel_rx.as_fd(), libc::POLLIN),
                    ],
                    -1,
                )?;
                if cancel_revents != 0 {
                    return Ok(());
                }
                if (rw_revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
                    return Err(io::Error::other(format!(
                        "unexpected FIFO write poll revents={rw_revents:#x}"
                    )));
                }
                if write_nonblocking_progress(&mut rw_fd, &payload, &mut written)? {
                    break;
                }
            }
        }

        // Wait for the reader to drain the buffered payload (`POLLIN` clears),
        // proving `open(O_RDONLY)` completed before we close `rw_fd` for EOF,
        // or exit immediately if the handle is cancelled/dropped.
        let mut spins = 0u32;
        loop {
            let [rw_revents] = poll_fds([(rw_fd.as_fd(), libc::POLLIN)], 0)?;
            if (rw_revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
                return Err(io::Error::other(format!(
                    "unexpected FIFO drain poll revents={rw_revents:#x}"
                )));
            }
            if (rw_revents & libc::POLLIN) == 0 {
                break;
            }
            let timeout_ms = if spins < 32 { 0 } else { 1 };
            let [cancel_revents] = poll_fds([(cancel_rx.as_fd(), libc::POLLIN)], timeout_ms)?;
            if cancel_revents != 0 {
                break;
            }
            if spins < 32 {
                spins += 1;
                thread::yield_now();
            }
        }

        drop(rw_fd);
        Ok(())
    });

    FifoWriter {
        cancel_tx: Some(cancel_tx),
        handle: Some(handle),
    }
}

/// Send `sig` to a single positive `pid` (`pid > 0`).
///
/// Rejects `pid <= 0` with [`io::ErrorKind::InvalidInput`] so callers cannot
/// accidentally broadcast to the current process group (`0`), all processes
/// (`-1`), or a negative process group; use [`kill_process_group`] for
/// process-group signaling.
pub fn send_signal(pid: libc::pid_t, sig: libc::c_int) -> io::Result<()> {
    if pid <= 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("send_signal requires pid > 0, got {pid}"),
        ));
    }
    // SAFETY: `pid > 0` targets a single process ID and `libc::kill` takes no
    // pointer arguments.
    let rc = unsafe { libc::kill(pid, sig) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Send `sig` to the process group identified by `pgid` (`pgid > 1`).
///
/// Rejects `pgid <= 1` with [`io::ErrorKind::InvalidInput`] so callers can
/// never pass `0` or `-1` to `kill(2)`.
pub fn kill_process_group(pgid: libc::pid_t, sig: libc::c_int) -> io::Result<()> {
    if pgid <= 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("kill_process_group requires pgid > 1, got {pgid}"),
        ));
    }
    // SAFETY: `pgid > 1`, so `-pgid < -1` targets only that specific process
    // group and `libc::kill` takes no pointer arguments.
    let rc = unsafe { libc::kill(-pgid, sig) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Deliver `sig` (`sig > 0`) synchronously to the calling thread via `raise(3)`.
pub fn raise_signal(sig: libc::c_int) -> io::Result<()> {
    if sig <= 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("raise_signal requires sig > 0, got {sig}"),
        ));
    }
    // SAFETY: `sig > 0` is a positive signal number and `libc::raise` takes no
    // pointer arguments.
    let rc = unsafe { libc::raise(sig) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Return `true` if a process with `pid > 0` currently exists (either
/// `kill(pid, 0)` succeeds or fails with `EPERM`).
pub fn pid_alive(pid: libc::pid_t) -> bool {
    if pid <= 0 {
        return false;
    }
    match send_signal(pid, 0) {
        Ok(()) => true,
        Err(err) => err.raw_os_error() == Some(libc::EPERM),
    }
}

/// Return `true` if any process in process group `pgid > 1` currently exists
/// (either `kill(-pgid, 0)` succeeds or fails with `EPERM`).
pub fn pgid_alive(pgid: libc::pid_t) -> bool {
    if pgid <= 1 {
        return false;
    }
    match kill_process_group(pgid, 0) {
        Ok(()) => true,
        Err(err) => err.raw_os_error() == Some(libc::EPERM),
    }
}

/// Return `true` if the current effective user ID is `0` (`root`).
pub fn is_root() -> bool {
    // SAFETY: `libc::geteuid` has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

/// Return `true` and log a diagnostic to stderr when running as `root`
/// (which bypasses Unix permission checks).
pub fn skip_if_root(check: &str) -> bool {
    if is_root() {
        eprintln!("skipping {check}: root bypasses Unix permission checks");
        true
    } else {
        false
    }
}

/// Return `true` if `FD_CLOEXEC` is set on `fd`.
///
/// Panics if `fcntl(F_GETFD)` fails (for example, if `fd` is not open).
pub fn fd_has_cloexec(fd: &impl AsFd) -> bool {
    let raw = fd.as_fd().as_raw_fd();
    // SAFETY: `fd` is a live `AsFd` handle and `libc::fcntl(F_GETFD)` takes no
    // pointer arguments.
    let flags = unsafe { libc::fcntl(raw, libc::F_GETFD) };
    assert!(
        flags >= 0,
        "fcntl(F_GETFD) failed for fd {raw}: {}",
        io::Error::last_os_error()
    );
    (flags & libc::FD_CLOEXEC) != 0
}

/// Spawn `cmd` with `FD_CLOEXEC` cleared on `inherited_fd` in the forked child
/// right before `execve`, then close the caller's handle once `spawn` returns.
///
/// Taking both `cmd` and `inherited_fd` by value guarantees `inherited_fd`
/// remains open across `fork`/`exec`, cannot be observed by a later reuse of
/// `cmd`, and is closed in the parent immediately after spawning.
pub fn spawn_with_inherited_fd<T: AsFd>(mut cmd: Command, inherited_fd: T) -> io::Result<Child> {
    let raw_fd = inherited_fd.as_fd().as_raw_fd();
    // SAFETY: Runs in the forked child before `execve` and only invokes
    // async-signal-safe `fcntl(F_GETFD)`/`fcntl(F_SETFD)` on `raw_fd`, which
    // belongs to `inherited_fd` (kept open in the parent until after `spawn`).
    unsafe {
        cmd.pre_exec(move || {
            let flags = libc::fcntl(raw_fd, libc::F_GETFD);
            if flags == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::fcntl(raw_fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let res = cmd.spawn();
    drop(inherited_fd);
    res
}

/// RAII guard that sends `SIGKILL` to each tracked PID (`pid > 0`) on drop so
/// test failures never leak helper processes.
#[derive(Debug, Default)]
#[must_use = "dropping PidGuard immediately sends SIGKILL to tracked PIDs"]
pub struct PidGuard(Vec<libc::pid_t>);

impl PidGuard {
    pub fn new() -> Self {
        Self(Vec::new())
    }

    pub fn push(&mut self, pid: libc::pid_t) {
        self.0.push(pid);
    }

    pub fn pids(&self) -> &[libc::pid_t] {
        &self.0
    }
}

impl Drop for PidGuard {
    fn drop(&mut self) {
        for &pid in &self.0 {
            let _ = send_signal(pid, libc::SIGKILL);
        }
    }
}

/// RAII guard that sends `SIGKILL` to each tracked process group (`pgid > 1`)
/// and individual PID (`pid > 0`) on drop so test failures never leak
/// `setsid()` workers or their grandchildren.
#[derive(Debug, Default)]
#[must_use = "dropping ProcessGroupGuard immediately sends SIGKILL to tracked process groups and PIDs"]
pub struct ProcessGroupGuard(Vec<libc::pid_t>);

impl ProcessGroupGuard {
    pub fn new() -> Self {
        Self(Vec::new())
    }

    pub fn push(&mut self, pid: libc::pid_t) {
        self.0.push(pid);
    }

    pub fn extend(&mut self, pids: impl IntoIterator<Item = libc::pid_t>) {
        self.0.extend(pids);
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        for &pid in &self.0 {
            let _ = kill_process_group(pid, libc::SIGKILL);
            let _ = send_signal(pid, libc::SIGKILL);
        }
    }
}

/// RAII guard that restores Unix permissions on tracked paths when dropped so
/// assertion panics never leave `0o000` directories that `TempDir::drop` cannot
/// remove.
///
/// Declare this guard **after** `TempDir` so it drops before `TempDir::drop`
/// attempts recursive removal.
#[derive(Debug, Default)]
#[must_use = "dropping PermissionsGuard immediately restores recorded path permissions"]
pub struct PermissionsGuard {
    restore: Vec<(PathBuf, u32)>,
}

impl PermissionsGuard {
    pub fn new() -> Self {
        Self::default()
    }

    /// Set `path` to `mode` and record `restore_mode` to be restored on drop
    /// (unless explicitly restored earlier via [`Self::restore_now`]).
    pub fn set_mode(&mut self, path: impl Into<PathBuf>, mode: u32, restore_mode: u32) {
        let path = path.into();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode))
            .unwrap_or_else(|e| panic!("set permissions {mode:#o} on {}: {e}", path.display()));
        if let Some((_, existing_restore)) = self.restore.iter_mut().find(|(p, _)| *p == path) {
            *existing_restore = restore_mode;
        } else {
            self.restore.push((path, restore_mode));
        }
    }

    /// Immediately restore `path` to its recorded mode and remove it from the
    /// guard's pending list.
    pub fn restore_now(&mut self, path: &Path) {
        let pos = self
            .restore
            .iter()
            .position(|(p, _)| p == path)
            .unwrap_or_else(|| {
                panic!(
                    "PermissionsGuard::restore_now called for untracked path {}",
                    path.display()
                )
            });
        let (path, mode) = self.restore.remove(pos);
        fs::set_permissions(&path, fs::Permissions::from_mode(mode))
            .unwrap_or_else(|e| panic!("restore permissions {mode:#o} on {}: {e}", path.display()));
    }
}

impl Drop for PermissionsGuard {
    fn drop(&mut self) {
        // Restore shallower (ancestor) paths first so nested entries remain
        // reachable if both a parent directory and a descendant were locked.
        self.restore
            .sort_by_key(|(path, _)| path.components().count());
        for (path, mode) in self.restore.drain(..) {
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(mode));
        }
    }
}

/// Poll `cond` until it returns `true` or panic after `timeout`.
pub fn wait_until(timeout: Duration, desc: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if cond() {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out after {timeout:?} waiting for {desc}");
}

/// Wait for `path` to contain a newline-terminated valid PID (`> 1`) and return it.
pub fn read_pid_file(path: &Path) -> libc::pid_t {
    let mut parsed = None;
    wait_until(
        Duration::from_secs(10),
        &format!("pid file {}", path.display()),
        || {
            parsed = fs::read_to_string(path)
                .ok()
                .filter(|s| s.ends_with('\n'))
                .and_then(|s| s.trim().parse::<libc::pid_t>().ok())
                .filter(|&p| p > 1);
            parsed.is_some()
        },
    );
    parsed.unwrap()
}

/// Write an executable script (`0o755`) to `path` without opening the target
/// executable inode for writing in this multithreaded test process.
///
/// On Linux, opening an executable file for writing in a multithreaded test
/// runner allows a sibling test thread's `fork()` -> `execve()` window to
/// inherit that writable file descriptor (even with `O_CLOEXEC`), causing a
/// subsequent `execve(path)` to fail transiently with `ETXTBSY` (`os error 26`).
/// Staging the contents in a non-executed temporary file and materializing
/// `path` in a short-lived single-threaded `install -m 0755` child process
/// ensures the test runner never holds a writable descriptor to `path`'s inode.
pub fn write_executable(path: &Path, script: &str) {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut staged = tempfile::NamedTempFile::new_in(parent)
        .unwrap_or_else(|e| panic!("create staging file for {}: {e}", path.display()));
    staged
        .write_all(script.as_bytes())
        .unwrap_or_else(|e| panic!("write staging file for {}: {e}", path.display()));
    let staged_path = staged.into_temp_path();
    let out = Command::new("install")
        .args(["-m", "0755", "--"])
        .arg(&staged_path)
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|e| panic!("spawn install for {}: {e}", path.display()));
    assert!(
        out.status.success(),
        "install -m 0755 failed for {} ({}): {}",
        path.display(),
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    drop(staged_path);
}

struct IsolatedGitHome {
    dir: tempfile::TempDir,
}

impl IsolatedGitHome {
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("tasks-test-empty-home-")
            .tempdir()
            .expect("create isolated git home");
        let path = dir.path();
        let meta = fs::symlink_metadata(path).expect("stat isolated git home");
        assert!(
            meta.file_type().is_dir(),
            "isolated git home {} must be a real directory",
            path.display()
        );
        assert!(
            fs::read_dir(path)
                .expect("read isolated git home")
                .next()
                .is_none(),
            "isolated git home {} must be empty",
            path.display()
        );
        fs::set_permissions(path, fs::Permissions::from_mode(0o500))
            .expect("mark isolated git home read-only");
        Self { dir }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }
}

impl Drop for IsolatedGitHome {
    fn drop(&mut self) {
        let _ = fs::set_permissions(self.dir.path(), fs::Permissions::from_mode(0o700));
    }
}

/// Run `f` with a thread-local, read-only empty runtime temp directory for
/// isolated `git` invocations so `run_git*` avoids allocating a throwaway
/// `TempDir` per call while automatically cleaning up when the thread exits.
pub fn with_isolated_git_home<T>(f: impl FnOnce(&Path) -> T) -> T {
    thread_local! {
        static HOME: IsolatedGitHome = IsolatedGitHome::new();
    }
    HOME.with(|home| f(home.path()))
}
