use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::errno_ptr;
use super::fs::create_nonblocking_pipe;
use super::process::poll_readable;

/// Reset `SIGINT`, `SIGTERM`, and `SIGPIPE` to default dispositions and unblock
/// `SIGINT`/`SIGTERM` in a forked child before `execve`. Async-signal-safe.
///
/// # Safety
/// Must only be called in a forked child process prior to `execve` (such as
/// inside `Command::pre_exec`), where resetting process signal dispositions
/// and unblocking signals will not disturb the parent's signal handlers or
/// other threads.
pub(super) unsafe fn reset_child_signals() {
    // SAFETY: `libc::sigaction` is a plain C POD struct where all-zero bits
    // are valid prior to initialization with `sigemptyset`.
    let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
    sa.sa_sigaction = libc::SIG_DFL;
    // SAFETY: Caller guarantees this runs in a forked child before `execve`.
    // Every call here is async-signal-safe, `sa` and `set` are valid stack
    // POD structs initialized via `zeroed`/`sigemptyset`, and old-action /
    // old-mask out-pointers are NULL.
    unsafe {
        libc::sigemptyset(&raw mut sa.sa_mask);
        libc::sigaction(libc::SIGINT, &raw const sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGTERM, &raw const sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGPIPE, &raw const sa, std::ptr::null_mut());
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&raw mut set);
        libc::sigaddset(&raw mut set, libc::SIGINT);
        libc::sigaddset(&raw mut set, libc::SIGTERM);
        libc::sigprocmask(libc::SIG_UNBLOCK, &raw const set, std::ptr::null_mut());
    }
}

/// Restore the default disposition for `sig`, unblock it, and re-raise it so
/// the process terminates with the original signal. Falls back to `128 + sig`
/// if `raise` returns.
pub(crate) fn reraise_signal(sig: i32) -> i32 {
    if sig > 0 {
        // SAFETY: `sig > 0` is the interrupting signal number. Both
        // `libc::sigaction` and `libc::sigset_t` are plain C POD structs where
        // all-zero bits are valid prior to `sigemptyset`/`sigaddset`, all
        // pointer arguments point to live stack locals or NULL, and restoring
        // `SIG_DFL`, unblocking `sig`, and calling `raise(sig)` intentionally
        // terminates the process with the original signal.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = libc::SIG_DFL;
            libc::sigemptyset(&raw mut sa.sa_mask);
            libc::sigaction(sig, &raw const sa, std::ptr::null_mut());
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&raw mut set);
            libc::sigaddset(&raw mut set, sig);
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &raw const set, std::ptr::null_mut());
            libc::raise(sig);
        }
    }
    128 + sig
}

/// Async-signal-safe RAII guard that preserves the calling thread's `errno`
/// across signal handler execution.
#[must_use = "dropping ErrnoGuard immediately restores thread-local errno"]
struct ErrnoGuard {
    ptr: *mut libc::c_int,
    saved: libc::c_int,
}

impl ErrnoGuard {
    /// Capture the calling thread's current `errno` to restore it on drop.
    ///
    /// # Safety
    /// Must be called and dropped on the same thread (enforced by `!Send` on
    /// `ErrnoGuard`), with no overlapping Rust references aliasing `errno`.
    #[inline]
    unsafe fn save() -> Self {
        // SAFETY: `ErrnoGuard` is `!Send`, so `ptr` is only dereferenced on
        // this same thread without aliasing Rust references.
        let ptr = unsafe { errno_ptr() };
        // SAFETY: `ptr` points to this thread's live, aligned `errno` slot.
        let saved = unsafe { *ptr };
        Self { ptr, saved }
    }
}

impl Drop for ErrnoGuard {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: `self.ptr` is the live, aligned thread-local `errno` pointer
        // captured on this same thread (`ErrnoGuard` is `!Send`), with no
        // aliasing Rust references.
        unsafe {
            *self.ptr = self.saved;
        }
    }
}

/// Process-lifetime non-blocking self-pipe. Stored in `OnceLock` statics and
/// never closed once created so an in-flight signal handler on another thread
/// can never race with `close()` and write into a reused file descriptor.
struct SelfPipe {
    read: io::PipeReader,
    write: io::PipeWriter,
}

impl SelfPipe {
    fn new() -> io::Result<Self> {
        let (read, write) = create_nonblocking_pipe()?;
        Ok(Self { read, write })
    }
}

static STOP_PIPE: OnceLock<SelfPipe> = OnceLock::new();
static WINCH_PIPE: OnceLock<SelfPipe> = OnceLock::new();
static STOP_SIG: AtomicI32 = AtomicI32::new(0);
static STOP_WAKE_WR_FD: AtomicI32 = AtomicI32::new(-1);
static WINCH_GEN: AtomicUsize = AtomicUsize::new(0);
static WINCH_WAKE_WR_FD: AtomicI32 = AtomicI32::new(-1);

struct SignalHandlerState {
    stop_active: usize,
    winch_active: usize,
    old_int: libc::sigaction,
    old_term: libc::sigaction,
    old_winch: libc::sigaction,
}

static SIGNAL_STATE: Mutex<Option<SignalHandlerState>> = Mutex::new(None);

extern "C" fn stop_signal_handler(sig: libc::c_int) {
    // SAFETY: Runs on the interrupted thread and drops before returning;
    // `ErrnoGuard` is `!Send` and uses only async-signal-safe operations.
    let _errno = unsafe { ErrnoGuard::save() };
    let _ = STOP_SIG.compare_exchange(0, sig, Ordering::SeqCst, Ordering::SeqCst);
    let fd = STOP_WAKE_WR_FD.load(Ordering::Acquire);
    if fd >= 0 {
        let byte = 1u8;
        // SAFETY: `fd >= 0` was published via `Release` from the
        // process-lifetime `STOP_PIPE` whose write end is never closed (so
        // `fd` cannot be closed or reused concurrently), `&raw const byte`
        // points to 1 initialized stack byte, and `write` is async-signal-safe.
        unsafe {
            let _ = libc::write(fd, (&raw const byte).cast(), 1);
        }
    }
}

extern "C" fn winch_signal_handler(_sig: libc::c_int) {
    // SAFETY: Runs on the interrupted thread and drops before returning;
    // `ErrnoGuard` is `!Send` and uses only async-signal-safe operations.
    let _errno = unsafe { ErrnoGuard::save() };
    WINCH_GEN.fetch_add(1, Ordering::AcqRel);
    let fd = WINCH_WAKE_WR_FD.load(Ordering::Acquire);
    if fd >= 0 {
        let byte = 2u8;
        // SAFETY: `fd >= 0` was published via `Release` from the
        // process-lifetime `WINCH_PIPE` whose write end is never closed (so
        // `fd` cannot be closed or reused concurrently), `&raw const byte`
        // points to 1 initialized stack byte, and `write` is async-signal-safe.
        unsafe {
            let _ = libc::write(fd, (&raw const byte).cast(), 1);
        }
    }
}

fn drain_pipe(mut reader: &io::PipeReader) {
    let mut buf = [0u8; 64];
    loop {
        match reader.read(&mut buf) {
            Ok(n) if n > 0 => continue,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            _ => break,
        }
    }
}

fn rearm_pipe(mut writer: &io::PipeWriter) {
    let byte = [1u8];
    loop {
        match writer.write(&byte) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            _ => break,
        }
    }
}

fn ensure_stop_pipe() -> io::Result<&'static SelfPipe> {
    if let Some(pipe) = STOP_PIPE.get() {
        return Ok(pipe);
    }
    let pipe = SelfPipe::new()?;
    let pipe = STOP_PIPE.get_or_init(|| pipe);
    STOP_WAKE_WR_FD.store(pipe.write.as_raw_fd(), Ordering::Release);
    Ok(pipe)
}

fn ensure_winch_pipe() -> io::Result<&'static SelfPipe> {
    if let Some(pipe) = WINCH_PIPE.get() {
        return Ok(pipe);
    }
    let pipe = SelfPipe::new()?;
    let pipe = WINCH_PIPE.get_or_init(|| pipe);
    WINCH_WAKE_WR_FD.store(pipe.write.as_raw_fd(), Ordering::Release);
    Ok(pipe)
}

fn install_stop_handlers(
    state: &mut SignalHandlerState,
    stop_pipe: &'static SelfPipe,
) -> io::Result<()> {
    STOP_SIG.store(0, Ordering::SeqCst);
    drain_pipe(&stop_pipe.read);
    // SAFETY: `libc::sigaction` is a plain C POD struct where all-zero bits
    // are valid prior to initialization with `sigemptyset`.
    let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
    sa.sa_sigaction = stop_signal_handler as *const () as usize;
    // SAFETY: Caller holds `SIGNAL_STATE`, `stop_signal_handler` is an
    // async-signal-safe `extern "C"` function matching POSIX `sa_handler`, and
    // `&raw const sa`, `&raw mut state.old_int`, and `&raw mut state.old_term`
    // are valid, aligned, non-aliasing pointers.
    unsafe {
        libc::sigemptyset(&raw mut sa.sa_mask);
        if libc::sigaction(libc::SIGINT, &raw const sa, &raw mut state.old_int) != 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::sigaction(libc::SIGTERM, &raw const sa, &raw mut state.old_term) != 0 {
            let err = io::Error::last_os_error();
            libc::sigaction(libc::SIGINT, &raw const state.old_int, std::ptr::null_mut());
            return Err(err);
        }
    }
    Ok(())
}

fn restore_stop_handlers(state: &SignalHandlerState, stop_pipe: &'static SelfPipe) {
    // SAFETY: Caller holds `SIGNAL_STATE`, and `state.old_int` / `state.old_term`
    // hold valid dispositions previously populated by `sigaction`.
    unsafe {
        libc::sigaction(libc::SIGINT, &raw const state.old_int, std::ptr::null_mut());
        libc::sigaction(
            libc::SIGTERM,
            &raw const state.old_term,
            std::ptr::null_mut(),
        );
    }
    STOP_SIG.store(0, Ordering::SeqCst);
    drain_pipe(&stop_pipe.read);
}

fn install_winch_handler(
    state: &mut SignalHandlerState,
    winch_pipe: &'static SelfPipe,
) -> io::Result<()> {
    drain_pipe(&winch_pipe.read);
    // SAFETY: `libc::sigaction` is a plain C POD struct where all-zero bits
    // are valid prior to initialization with `sigemptyset`.
    let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
    sa.sa_sigaction = winch_signal_handler as *const () as usize;
    // SAFETY: Caller holds `SIGNAL_STATE`, `winch_signal_handler` is an
    // async-signal-safe `extern "C"` function matching POSIX `sa_handler`, and
    // `&raw const sa` / `&raw mut state.old_winch` are valid, aligned,
    // non-aliasing pointers.
    unsafe {
        libc::sigemptyset(&raw mut sa.sa_mask);
        if libc::sigaction(libc::SIGWINCH, &raw const sa, &raw mut state.old_winch) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn restore_winch_handler(state: &SignalHandlerState, winch_pipe: &'static SelfPipe) {
    // SAFETY: Caller holds `SIGNAL_STATE` and `state.old_winch` holds a valid
    // disposition previously populated by `sigaction`.
    unsafe {
        libc::sigaction(
            libc::SIGWINCH,
            &raw const state.old_winch,
            std::ptr::null_mut(),
        );
    }
    drain_pipe(&winch_pipe.read);
}

fn lock_signal_state() -> std::sync::MutexGuard<'static, Option<SignalHandlerState>> {
    SIGNAL_STATE
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

fn init_signal_state(slot: &mut Option<SignalHandlerState>) -> &mut SignalHandlerState {
    slot.get_or_insert_with(|| SignalHandlerState {
        stop_active: 0,
        winch_active: 0,
        // SAFETY: `libc::sigaction` is a plain C POD struct where all-zero
        // bits are valid as an initial placeholder before `sigaction` writes it.
        old_int: unsafe { std::mem::zeroed() },
        // SAFETY: `libc::sigaction` is a plain C POD struct where all-zero
        // bits are valid as an initial placeholder before `sigaction` writes it.
        old_term: unsafe { std::mem::zeroed() },
        // SAFETY: `libc::sigaction` is a plain C POD struct where all-zero
        // bits are valid as an initial placeholder before `sigaction` writes it.
        old_winch: unsafe { std::mem::zeroed() },
    })
}

#[must_use = "dropping InteractiveSignalGuard immediately restores previous signal handlers"]
pub(crate) struct InteractiveSignalGuard {
    stop_pipe: &'static SelfPipe,
}

impl InteractiveSignalGuard {
    pub(crate) fn install() -> io::Result<Self> {
        let mut guard = lock_signal_state();
        let state = init_signal_state(&mut guard);
        let stop_pipe = ensure_stop_pipe()?;
        if state.stop_active == 0 {
            install_stop_handlers(state, stop_pipe)?;
        }
        state.stop_active += 1;
        Ok(Self { stop_pipe })
    }

    pub(crate) fn pending_stop_signal(&self) -> Option<i32> {
        let sig = STOP_SIG.load(Ordering::SeqCst);
        (sig != 0).then_some(sig)
    }

    /// Drain a stale wakeup byte observed on `stop_pipe.read` while `STOP_SIG == 0`.
    /// If a real stop signal raced with the drain, re-arm the level-triggered
    /// pipe so any other concurrent waiters still wake up.
    fn drain_stale_stop_wake(&self) -> Option<i32> {
        drain_pipe(&self.stop_pipe.read);
        let sig = STOP_SIG.load(Ordering::SeqCst);
        if sig != 0 {
            rearm_pipe(&self.stop_pipe.write);
            Some(sig)
        } else {
            None
        }
    }

    pub(crate) fn wait_for_stop_timeout(&self, timeout: Duration) -> Option<i32> {
        if let Some(sig) = self.pending_stop_signal() {
            return Some(sig);
        }
        let deadline = Instant::now() + timeout;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return self.pending_stop_signal();
            }
            match poll_readable([self.stop_pipe.read.as_fd()], Some(rem)) {
                Ok(Some([stop_ready])) => {
                    if let Some(sig) = self.pending_stop_signal() {
                        return Some(sig);
                    }
                    if stop_ready {
                        if let Some(sig) = self.drain_stale_stop_wake() {
                            return Some(sig);
                        }
                    }
                }
                Ok(None) => return self.pending_stop_signal(),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                    if let Some(sig) = self.pending_stop_signal() {
                        return Some(sig);
                    }
                }
                Err(_) => return self.pending_stop_signal(),
            }
        }
    }

    pub(crate) fn wait_for_stop_or_done(&self, done_fd: BorrowedFd<'_>) -> Option<i32> {
        if let Some(sig) = self.pending_stop_signal() {
            return Some(sig);
        }
        loop {
            match poll_readable([self.stop_pipe.read.as_fd(), done_fd], None) {
                Ok(Some([stop_ready, done_ready])) => {
                    if done_ready {
                        return None;
                    }
                    if let Some(sig) = self.pending_stop_signal() {
                        return Some(sig);
                    }
                    if stop_ready {
                        if let Some(sig) = self.drain_stale_stop_wake() {
                            return Some(sig);
                        }
                    }
                }
                Ok(None) => continue,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                    if let Some(sig) = self.pending_stop_signal() {
                        return Some(sig);
                    }
                }
                Err(_) => return None,
            }
        }
    }
}

impl Drop for InteractiveSignalGuard {
    fn drop(&mut self) {
        let mut guard = lock_signal_state();
        if let Some(state) = guard.as_mut() {
            state.stop_active = state.stop_active.saturating_sub(1);
            if state.stop_active == 0 {
                restore_stop_handlers(state, self.stop_pipe);
            }
        }
    }
}

/// Refcounted, synchronized process signal guard for `SIGINT`/`SIGTERM` and
/// `SIGWINCH` backed by the same process-lifetime self-pipes and mutex as
/// `InteractiveSignalGuard`.
#[must_use = "dropping WatchSignals immediately restores previous signal handlers"]
pub(crate) struct WatchSignals {
    stop_pipe: &'static SelfPipe,
    winch_pipe: &'static SelfPipe,
    last_winch_gen: AtomicUsize,
}

impl WatchSignals {
    pub(crate) fn install() -> io::Result<Self> {
        let mut guard = lock_signal_state();
        let state = init_signal_state(&mut guard);
        let stop_pipe = ensure_stop_pipe()?;
        let winch_pipe = ensure_winch_pipe()?;
        let installed_stop = if state.stop_active == 0 {
            install_stop_handlers(state, stop_pipe)?;
            true
        } else {
            false
        };
        let initial_winch_gen = WINCH_GEN.load(Ordering::Acquire);
        if state.winch_active == 0 {
            if let Err(err) = install_winch_handler(state, winch_pipe) {
                if installed_stop {
                    restore_stop_handlers(state, stop_pipe);
                }
                return Err(err);
            }
        }
        state.stop_active += 1;
        state.winch_active += 1;
        Ok(Self {
            stop_pipe,
            winch_pipe,
            last_winch_gen: AtomicUsize::new(initial_winch_gen),
        })
    }

    pub(crate) fn stop_read_fd(&self) -> BorrowedFd<'static> {
        self.stop_pipe.read.as_fd()
    }

    pub(crate) fn winch_read_fd(&self) -> BorrowedFd<'static> {
        self.winch_pipe.read.as_fd()
    }

    pub(crate) fn drain_winch(&self) {
        drain_pipe(&self.winch_pipe.read);
    }

    pub(crate) fn pending_stop_signal(&self) -> Option<i32> {
        let sig = STOP_SIG.load(Ordering::SeqCst);
        (sig != 0).then_some(sig)
    }

    pub(crate) fn take_pending_winch(&self) -> bool {
        let current = WINCH_GEN.load(Ordering::Acquire);
        self.last_winch_gen.swap(current, Ordering::AcqRel) != current
    }

    pub(crate) fn drain_stale_stop_wake(&self) -> Option<i32> {
        drain_pipe(&self.stop_pipe.read);
        let sig = STOP_SIG.load(Ordering::SeqCst);
        if sig != 0 {
            rearm_pipe(&self.stop_pipe.write);
            Some(sig)
        } else {
            None
        }
    }
}

impl Drop for WatchSignals {
    fn drop(&mut self) {
        let mut guard = lock_signal_state();
        if let Some(state) = guard.as_mut() {
            state.stop_active = state.stop_active.saturating_sub(1);
            if state.stop_active == 0 {
                restore_stop_handlers(state, self.stop_pipe);
            }
            state.winch_active = state.winch_active.saturating_sub(1);
            if state.winch_active == 0 {
                restore_winch_handler(state, self.winch_pipe);
            }
        }
    }
}

#[cfg(test)]
pub(crate) static SIGNAL_TEST_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    fn query_sigaction(sig: i32) -> usize {
        // SAFETY: `libc::sigaction` is a plain C POD struct where all-zero
        // bits are valid prior to initialization by `sigaction`.
        let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
        // SAFETY: Passing NULL for `act` only queries the current disposition
        // into the live, aligned stack struct `&raw mut sa`.
        let rc = unsafe { libc::sigaction(sig, std::ptr::null(), &raw mut sa) };
        assert_eq!(rc, 0);
        sa.sa_sigaction
    }

    fn fill_nonblocking_pipe(mut writer: &io::PipeWriter) {
        let chunk = [b'x'; 4096];
        loop {
            match writer.write(&chunk) {
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("unexpected write error filling pipe: {e}"),
            }
        }
    }

    #[test]
    fn signal_handlers_preserve_errno_when_wake_pipe_is_full() {
        let _lock = SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        let guard = WatchSignals::install().expect("install watch signals");
        assert!(
            STOP_WAKE_WR_FD.load(Ordering::Acquire) >= 0
                && WINCH_WAKE_WR_FD.load(Ordering::Acquire) >= 0
        );

        // Fill the stop wake pipe so `libc::write` inside `stop_signal_handler`
        // fails with EAGAIN/EWOULDBLOCK, then verify thread-local `errno` is
        // restored to our sentinel value.
        fill_nonblocking_pipe(&guard.stop_pipe.write);
        // SAFETY: `errno_ptr()` returns this thread's live, aligned `errno`
        // slot, accessed exclusively on the current thread.
        unsafe {
            *errno_ptr() = libc::EXDEV;
        }
        // SAFETY: `SIGNAL_TEST_LOCK` is held and `guard` has installed
        // `stop_signal_handler` for `SIGINT`.
        assert_eq!(unsafe { libc::raise(libc::SIGINT) }, 0);
        // SAFETY: `errno_ptr()` returns this thread's live, aligned `errno`
        // slot, accessed exclusively on the current thread.
        let after_stop = unsafe { *errno_ptr() };
        assert_eq!(
            after_stop,
            libc::EXDEV,
            "stop_signal_handler clobbered errno"
        );
        assert_eq!(guard.pending_stop_signal(), Some(libc::SIGINT));

        // Same check for `winch_signal_handler` with a distinct sentinel errno.
        fill_nonblocking_pipe(&guard.winch_pipe.write);
        // SAFETY: `errno_ptr()` returns this thread's live, aligned `errno`
        // slot, accessed exclusively on the current thread.
        unsafe {
            *errno_ptr() = libc::ENOENT;
        }
        // SAFETY: `SIGNAL_TEST_LOCK` is held and `guard` has installed
        // `winch_signal_handler` for `SIGWINCH`.
        assert_eq!(unsafe { libc::raise(libc::SIGWINCH) }, 0);
        // SAFETY: `errno_ptr()` returns this thread's live, aligned `errno`
        // slot, accessed exclusively on the current thread.
        let after_winch = unsafe { *errno_ptr() };
        assert_eq!(
            after_winch,
            libc::ENOENT,
            "winch_signal_handler clobbered errno"
        );
        assert!(guard.take_pending_winch());

        drop(guard);
    }

    #[test]
    fn repeated_and_nested_signal_guards_reuse_process_pipes_and_restore_dispositions() {
        let _lock = SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        let orig_int = query_sigaction(libc::SIGINT);
        let orig_term = query_sigaction(libc::SIGTERM);
        let orig_winch = query_sigaction(libc::SIGWINCH);

        let first = WatchSignals::install().expect("first install");
        let stop_r = first.stop_read_fd().as_raw_fd();
        let stop_w = STOP_WAKE_WR_FD.load(Ordering::Acquire);
        let winch_r = first.winch_read_fd().as_raw_fd();
        let winch_w = WINCH_WAKE_WR_FD.load(Ordering::Acquire);

        for fd in [stop_r, stop_w, winch_r, winch_w] {
            // SAFETY: Each `fd` belongs to a process-lifetime `SelfPipe` that
            // is never closed, and `F_GETFD`/`F_GETFL` take no pointer args.
            let fd_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            assert!(fd_flags >= 0 && (fd_flags & libc::FD_CLOEXEC) != 0);
            // SAFETY: Same live process-lifetime pipe descriptor as above.
            let fl_flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            assert!(fl_flags >= 0 && (fl_flags & libc::O_NONBLOCK) != 0);
        }
        drop(first);

        assert_eq!(query_sigaction(libc::SIGINT), orig_int);
        assert_eq!(query_sigaction(libc::SIGTERM), orig_term);
        assert_eq!(query_sigaction(libc::SIGWINCH), orig_winch);

        // Process-lifetime self-pipe FDs must stay open across drop so an
        // in-flight signal handler can never race into a reused FD.
        for fd in [stop_r, stop_w, winch_r, winch_w] {
            assert!(
                // SAFETY: `F_GETFD` takes no pointer arguments and probes
                // whether the process-lifetime self-pipe descriptor stays open.
                unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0,
                "self-pipe fd {fd} was closed on Drop"
            );
        }

        let stop_handler_addr = stop_signal_handler as *const () as usize;
        let winch_handler_addr = winch_signal_handler as *const () as usize;

        for _ in 0..200 {
            let g_int = InteractiveSignalGuard::install().expect("install interactive");
            let g_watch = WatchSignals::install().expect("install nested watch");
            assert_eq!(g_int.stop_pipe.read.as_raw_fd(), stop_r);
            assert_eq!(g_watch.stop_read_fd().as_raw_fd(), stop_r);
            assert_eq!(g_watch.winch_read_fd().as_raw_fd(), winch_r);
            assert_eq!(query_sigaction(libc::SIGINT), stop_handler_addr);
            assert_eq!(query_sigaction(libc::SIGTERM), stop_handler_addr);
            assert_eq!(query_sigaction(libc::SIGWINCH), winch_handler_addr);

            // Drop outer interactive guard first: nested watch guard must keep
            // SIGINT/SIGTERM installed.
            drop(g_int);
            assert_eq!(query_sigaction(libc::SIGINT), stop_handler_addr);
            assert_eq!(query_sigaction(libc::SIGTERM), stop_handler_addr);
            assert_eq!(query_sigaction(libc::SIGWINCH), winch_handler_addr);

            drop(g_watch);
            assert_eq!(query_sigaction(libc::SIGINT), orig_int);
            assert_eq!(query_sigaction(libc::SIGTERM), orig_term);
            assert_eq!(query_sigaction(libc::SIGWINCH), orig_winch);
        }
    }

    #[test]
    fn concurrent_signal_guards_install_drop_and_deliver_stop_to_all_waiters() {
        let _lock = SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        let orig_int = query_sigaction(libc::SIGINT);
        let orig_term = query_sigaction(libc::SIGTERM);
        let orig_winch = query_sigaction(libc::SIGWINCH);

        // Hammer concurrent install/drop cycles across 8 threads.
        let barrier = Arc::new(Barrier::new(8));
        std::thread::scope(|scope| {
            for t in 0..8 {
                let b = Arc::clone(&barrier);
                scope.spawn(move || {
                    b.wait();
                    for i in 0..50 {
                        if (t + i) % 2 == 0 {
                            let _g = InteractiveSignalGuard::install().expect("install");
                            std::thread::yield_now();
                        } else {
                            let _g = WatchSignals::install().expect("install");
                            std::thread::yield_now();
                        }
                    }
                });
            }
        });

        assert_eq!(query_sigaction(libc::SIGINT), orig_int);
        assert_eq!(query_sigaction(libc::SIGTERM), orig_term);
        assert_eq!(query_sigaction(libc::SIGWINCH), orig_winch);

        // Two concurrent waiters polling the shared process-lifetime stop pipe
        // must BOTH wake up when a single SIGTERM is delivered.
        let g1 = InteractiveSignalGuard::install().expect("install g1");
        let g2 = InteractiveSignalGuard::install().expect("install g2");
        let (done_r1, _done_w1) = io::pipe().expect("pipe 1");
        let (done_r2, _done_w2) = io::pipe().expect("pipe 2");
        let ready = Barrier::new(3);

        let (r1, r2) = std::thread::scope(|scope| {
            let h1 = scope.spawn(|| {
                ready.wait();
                g1.wait_for_stop_or_done(done_r1.as_fd())
            });
            let h2 = scope.spawn(|| {
                ready.wait();
                g2.wait_for_stop_or_done(done_r2.as_fd())
            });

            ready.wait();
            std::thread::sleep(Duration::from_millis(20));
            // SAFETY: `SIGNAL_TEST_LOCK` is held and `g1`/`g2` have installed
            // `stop_signal_handler` for `SIGTERM`.
            assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);

            (h1.join().unwrap(), h2.join().unwrap())
        });

        assert_eq!(r1, Some(libc::SIGTERM));
        assert_eq!(r2, Some(libc::SIGTERM));

        drop(g1);
        drop(g2);
        assert_eq!(query_sigaction(libc::SIGINT), orig_int);
        assert_eq!(query_sigaction(libc::SIGTERM), orig_term);
        assert_eq!(query_sigaction(libc::SIGWINCH), orig_winch);
    }

    #[test]
    fn nonblocking_pipe_raii_closes_descriptors_on_drop_and_panic_unwind() {
        let poll_ready = |fd: i32, events: libc::c_short| -> libc::c_short {
            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                let rem = deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .min(i32::MAX as u128) as libc::c_int;
                let mut pfd = libc::pollfd {
                    fd,
                    events,
                    revents: 0,
                };
                // SAFETY: `&raw mut pfd` points to a single initialized
                // `libc::pollfd` matching `nfds = 1` for a live test pipe fd.
                let rc = unsafe { libc::poll(&raw mut pfd, 1, rem) };
                if rc > 0 {
                    return pfd.revents;
                }
                if rc < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                panic!("poll timed out or failed on fd {fd}: rc={rc}");
            }
        };

        // Dropping the write end during a panic unwind must close it (reader observes EOF).
        // Use a short poll timeout so any concurrent test's fork->exec window
        // (before FD_CLOEXEC closes the inherited duplicate) cannot race with the check.
        let (mut reader, writer) = create_nonblocking_pipe().expect("create pipe");
        let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _keep = writer;
            panic!("simulated panic holding write end");
        }));
        assert!(unwind.is_err());
        let _ = poll_ready(reader.as_raw_fd(), libc::POLLIN);
        let mut buf = [0u8; 1];
        assert_eq!(reader.read(&mut buf).expect("read after writer unwind"), 0);

        // Dropping the read end during a panic unwind must close it (writer observes POLLERR/POLLHUP).
        let (reader, writer) = create_nonblocking_pipe().expect("create pipe");
        let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _keep = reader;
            panic!("simulated panic holding read end");
        }));
        assert!(unwind.is_err());
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let revents = poll_ready(writer.as_raw_fd(), libc::POLLOUT);
            if (revents & (libc::POLLERR | libc::POLLHUP)) != 0 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for POLLERR/POLLHUP after read end closed, revents={revents:#x}"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn interactive_signal_guard_wait_for_stop_timeout_times_out_and_wakes_on_signal() {
        let _lock = SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        let guard = InteractiveSignalGuard::install().expect("install guard");
        assert_eq!(guard.wait_for_stop_timeout(Duration::from_millis(10)), None);

        // SAFETY: `SIGNAL_TEST_LOCK` is held and `guard` has installed
        // `stop_signal_handler` for `SIGTERM`.
        assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
        assert_eq!(
            guard.wait_for_stop_timeout(Duration::from_secs(1)),
            Some(libc::SIGTERM)
        );
        drop(guard);
    }
}
