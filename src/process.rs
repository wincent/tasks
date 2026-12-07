use std::borrow::Cow;
use std::ffi::{CString, OsString};
use std::fs::{self, File};
use std::io::{self, Read as _, Write as _};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Shell-like word splitting (no shell evaluation, expansion, or pipelines).
pub fn split_words(value: &str) -> Result<Vec<String>, String> {
    let mut result = Vec::new();
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut started = false;
    let chars: Vec<char> = value.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        let c = chars[i];
        if quote == Some('\'') {
            if c == '\'' {
                quote = None;
            } else {
                word.push(c);
            }
            i += 1;
            continue;
        }
        if c == '\\' {
            if i + 1 == chars.len() {
                return Err("editor command ends with an escape".to_string());
            }
            i += 1;
            let next = chars[i];
            if quote == Some('"') && next != '"' && next != '\\' {
                word.push('\\');
            }
            word.push(next);
            started = true;
            i += 1;
            continue;
        }
        if quote == Some('"') {
            if c == '"' {
                quote = None;
            } else {
                word.push(c);
            }
            i += 1;
            continue;
        }
        if c == '\'' || c == '"' {
            quote = Some(c);
            started = true;
            i += 1;
            continue;
        }
        if matches!(c, ' ' | '\t' | '\r' | '\n') {
            if started {
                result.push(std::mem::take(&mut word));
                started = false;
            }
            i += 1;
            continue;
        }
        word.push(c);
        started = true;
        i += 1;
    }

    if quote.is_some() {
        return Err("editor command has an unterminated quote".to_string());
    }
    if started {
        result.push(word);
    }
    if result.is_empty() || result[0].is_empty() {
        return Err("editor command must not be empty".to_string());
    }
    Ok(result)
}

/// Format a POSIX signal number into its human-readable name matching Go's
/// `syscall.Signal.String()`.
pub fn signal_name(sig: i32) -> Cow<'static, str> {
    match sig {
        libc::SIGHUP => Cow::Borrowed("hangup"),
        libc::SIGINT => Cow::Borrowed("interrupt"),
        libc::SIGQUIT => Cow::Borrowed("quit"),
        libc::SIGILL => Cow::Borrowed("illegal instruction"),
        libc::SIGTRAP => Cow::Borrowed("trace/BPT trap"),
        libc::SIGABRT => Cow::Borrowed("abort trap"),
        libc::SIGBUS => Cow::Borrowed("bus error"),
        libc::SIGFPE => Cow::Borrowed("floating point exception"),
        libc::SIGKILL => Cow::Borrowed("killed"),
        libc::SIGSEGV => Cow::Borrowed("segmentation fault"),
        libc::SIGPIPE => Cow::Borrowed("broken pipe"),
        libc::SIGALRM => Cow::Borrowed("alarm clock"),
        libc::SIGTERM => Cow::Borrowed("terminated"),
        libc::SIGUSR1 => Cow::Borrowed("user defined signal 1"),
        libc::SIGUSR2 => Cow::Borrowed("user defined signal 2"),
        libc::SIGSYS => Cow::Borrowed("bad system call"),
        libc::SIGXCPU => Cow::Borrowed("CPU time limit exceeded"),
        libc::SIGXFSZ => Cow::Borrowed("file size limit exceeded"),
        libc::SIGVTALRM => Cow::Borrowed("virtual timer expired"),
        libc::SIGPROF => Cow::Borrowed("profiling timer expired"),
        _ => Cow::Owned(format!("signal {sig}")),
    }
}

struct PreparedExec {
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

fn is_executable_regular_file(path: &Path) -> Result<bool, bool> {
    let Ok(meta) = fs::metadata(path) else {
        return Ok(false);
    };
    if !meta.is_file() {
        return Ok(false);
    }
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return Ok(false);
    };
    if meta.permissions().mode() & 0o111 != 0
        // SAFETY: `c_path` is a live, NUL-terminated `CString` valid for the
        // duration of `access`.
        && unsafe { libc::access(c_path.as_ptr(), libc::X_OK) } == 0
    {
        Ok(true)
    } else {
        Err(true)
    }
}

fn resolve_executable_path(
    program: &str,
    dir: Option<&Path>,
    path_env: Option<&OsString>,
) -> Result<PathBuf, io::Error> {
    if program.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "empty external command",
        ));
    }
    if program.contains('/') {
        return Ok(PathBuf::from(program));
    }
    let Some(path_os) = path_env.filter(|p| !p.is_empty()) else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "executable file not found in $PATH",
        ));
    };
    let mut saw_permission_denied = false;
    for segment in path_os.as_bytes().split(|&b| b == b':') {
        let seg_path = Path::new(std::ffi::OsStr::from_bytes(segment));
        let (check_path, exec_candidate) = if segment.is_empty() || seg_path == Path::new(".") {
            let check = dir
                .map(|d| d.join(program))
                .unwrap_or_else(|| PathBuf::from(program));
            (check, PathBuf::from(program))
        } else if seg_path.is_relative() {
            let rel = seg_path.join(program);
            let check = dir.map(|d| d.join(&rel)).unwrap_or_else(|| rel.clone());
            (check, rel)
        } else {
            let full = seg_path.join(program);
            (full.clone(), full)
        };
        match is_executable_regular_file(&check_path) {
            Ok(true) => return Ok(exec_candidate),
            Ok(false) => {}
            Err(_) => saw_permission_denied = true,
        }
    }
    if saw_permission_denied {
        Err(io::Error::from_raw_os_error(libc::EACCES))
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "executable file not found in $PATH",
        ))
    }
}

fn prepare_exec(
    args: &[String],
    dir: Option<&Path>,
    base_env: Option<&[(String, String)]>,
    extra_env: &[(String, String)],
) -> Result<PreparedExec, io::Error> {
    if args.is_empty() || args[0].is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "empty external command",
        ));
    }
    let mut env_pairs: Vec<(OsString, OsString)> = match base_env {
        Some(vars) => vars
            .iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v)))
            .collect(),
        None => std::env::vars_os().collect(),
    };
    for (k, v) in extra_env {
        let key = OsString::from(k);
        let val = OsString::from(v);
        if let Some(slot) = env_pairs.iter_mut().find(|(ek, _)| *ek == key) {
            slot.1 = val;
        } else {
            env_pairs.push((key, val));
        }
    }
    let path_env = env_pairs
        .iter()
        .rev()
        .find(|(k, _)| k.as_bytes() == b"PATH")
        .map(|(_, v)| v.clone());

    let resolved_prog = resolve_executable_path(&args[0], dir, path_env.as_ref())?;
    let exec_path = CString::new(resolved_prog.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "executable path contains NUL"))?;

    let mut argv_cs = Vec::with_capacity(args.len());
    for arg in args {
        argv_cs.push(
            CString::new(arg.as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "argument contains NUL")
            })?,
        );
    }
    let mut argv_ptrs: Vec<*const libc::c_char> = argv_cs.iter().map(|s| s.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());

    let mut env_cs = Vec::with_capacity(env_pairs.len());
    for (k, v) in env_pairs {
        let mut entry = Vec::with_capacity(k.as_bytes().len() + 1 + v.as_bytes().len());
        entry.extend_from_slice(k.as_bytes());
        entry.push(b'=');
        entry.extend_from_slice(v.as_bytes());
        if let Ok(cs) = CString::new(entry) {
            env_cs.push(cs);
        }
    }
    let mut env_ptrs: Vec<*const libc::c_char> = env_cs.iter().map(|s| s.as_ptr()).collect();
    env_ptrs.push(std::ptr::null());

    Ok(PreparedExec {
        exec_path,
        argv_ptrs,
        _argv_cs: argv_cs,
        env_ptrs,
        _env_cs: env_cs,
    })
}

/// Reset SIGINT, SIGTERM, and SIGPIPE to default dispositions and unblock
/// SIGINT/SIGTERM in the child before `execve`. Async-signal-safe.
///
/// # Safety
/// Must only be called in a forked child process prior to `execve` (such as
/// inside `Command::pre_exec`), where resetting process signal dispositions
/// and unblocking signals will not disturb the parent's signal handlers or
/// other threads.
unsafe fn reset_child_signals() {
    // SAFETY: `libc::sigaction` is a plain C POD struct where all-zero bits
    // are valid prior to initialization with `sigemptyset`.
    let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
    sa.sa_sigaction = libc::SIG_DFL;
    // SAFETY: Caller guarantees this runs in a forked child before `execve`.
    // Every call here is async-signal-safe, `sa` and `set` are valid stack
    // POD structs initialized via `zeroed`/`sigemptyset`, and old-action /
    // old-mask out-pointers are NULL.
    unsafe {
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGPIPE, &sa, std::ptr::null_mut());
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigprocmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
    }
}

struct DirectExecConfig<'a> {
    dir: Option<&'a Path>,
    stdin: Stdio,
    stdout: Stdio,
    stderr: Stdio,
    new_session: bool,
    stdout_to_stderr: bool,
    inherit_fds: Vec<i32>,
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
fn spawn_direct_execve(
    prepared: PreparedExec,
    config: DirectExecConfig<'_>,
) -> io::Result<std::process::Child> {
    let mut cmd = Command::new(std::ffi::OsStr::from_bytes(prepared.exec_path.as_bytes()));
    if let Some(d) = config.dir {
        cmd.current_dir(d);
    }
    cmd.stdin(config.stdin)
        .stdout(config.stdout)
        .stderr(config.stderr);
    let DirectExecConfig {
        new_session,
        stdout_to_stderr,
        inherit_fds,
        ..
    } = config;
    // SAFETY: Runs in the forked child before `execve` and only invokes
    // async-signal-safe libc calls (`setsid`, `dup2`, `fcntl`, `sigemptyset`,
    // `sigaddset`, `sigaction`, `sigprocmask`, `execve`) and raw pointer reads
    // into `prepared` and `inherit_fds`, both owned by the closure and never
    // mutated or dropped in the child.
    unsafe {
        cmd.pre_exec(move || {
            if new_session && libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            if stdout_to_stderr && libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO) == -1 {
                return Err(io::Error::last_os_error());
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

#[derive(Debug, Clone)]
pub struct RunResult {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub err: Option<String>,
    pub raw_os_error: Option<i32>,
}

/// Run an external non-Git command capturing stdout/stderr, optionally in its
/// own process group (`setsid`). Uses direct `execve` so invalid binaries fail
/// with `ENOEXEC` rather than silently falling back to `/bin/sh`.
pub fn run_captured(
    args: &[String],
    dir: Option<&Path>,
    env: Option<&[(String, String)]>,
    stdin_data: Option<&[u8]>,
    new_session: bool,
) -> RunResult {
    if args.is_empty() {
        return RunResult {
            code: 127,
            stdout: Vec::new(),
            stderr: Vec::new(),
            err: Some("empty external command".to_string()),
            raw_os_error: None,
        };
    }
    let prepared = match prepare_exec(args, dir, env, &[]) {
        Ok(p) => p,
        Err(e) => {
            return RunResult {
                code: 127,
                stdout: Vec::new(),
                stderr: Vec::new(),
                err: Some(e.to_string()),
                raw_os_error: e.raw_os_error(),
            };
        }
    };
    let stdin = if stdin_data.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    };
    let spawn_res = spawn_direct_execve(
        prepared,
        DirectExecConfig {
            dir,
            stdin,
            stdout: Stdio::piped(),
            stderr: Stdio::piped(),
            new_session,
            stdout_to_stderr: false,
            inherit_fds: Vec::new(),
        },
    );
    let mut child = match spawn_res {
        Ok(c) => c,
        Err(e) => {
            return RunResult {
                code: 127,
                stdout: Vec::new(),
                stderr: Vec::new(),
                err: Some(e.to_string()),
                raw_os_error: e.raw_os_error(),
            };
        }
    };

    let stdin_job = stdin_data.and_then(|input| child.stdin.take().map(|stdin| (stdin, input)));
    let wait_res = std::thread::scope(|scope| {
        let writer = stdin_job.map(|(mut stdin, input)| {
            scope.spawn(move || {
                use std::io::Write;
                let _ = stdin.write_all(input);
            })
        });
        let output = child.wait_with_output();
        if let Some(handle) = writer {
            let _ = handle.join();
        }
        output
    });

    match wait_res {
        Ok(out) => {
            let code = if let Some(c) = out.status.code() {
                c
            } else if let Some(sig) = out.status.signal() {
                -sig
            } else {
                1
            };
            RunResult {
                code,
                stdout: out.stdout,
                stderr: out.stderr,
                err: None,
                raw_os_error: None,
            }
        }
        Err(e) => RunResult {
            code: 1,
            stdout: Vec::new(),
            stderr: Vec::new(),
            err: Some(e.to_string()),
            raw_os_error: e.raw_os_error(),
        },
    }
}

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

/// Async-signal-safe RAII guard that preserves the calling thread's `errno`
/// across signal handler execution.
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

fn create_nonblocking_pipe() -> io::Result<(io::PipeReader, io::PipeWriter)> {
    let (reader, writer) = io::pipe()?;
    for fd in [reader.as_raw_fd(), writer.as_raw_fd()] {
        // SAFETY: `fd` belongs to the freshly created live `PipeReader` or
        // `PipeWriter` owned by this function, and `F_GETFL`/`F_SETFL` take no
        // pointer arguments.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags < 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok((reader, writer))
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
        // `fd` cannot be closed or reused concurrently), `&byte` points to 1
        // initialized stack byte, and `write` is async-signal-safe.
        unsafe {
            let _ = libc::write(fd, (&byte as *const u8).cast(), 1);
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
        // `fd` cannot be closed or reused concurrently), `&byte` points to 1
        // initialized stack byte, and `write` is async-signal-safe.
        unsafe {
            let _ = libc::write(fd, (&byte as *const u8).cast(), 1);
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
    // `&sa`, `&mut state.old_int`, and `&mut state.old_term` are valid,
    // aligned, non-aliasing references.
    unsafe {
        libc::sigemptyset(&mut sa.sa_mask);
        if libc::sigaction(libc::SIGINT, &sa, &mut state.old_int) != 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::sigaction(libc::SIGTERM, &sa, &mut state.old_term) != 0 {
            let err = io::Error::last_os_error();
            libc::sigaction(libc::SIGINT, &state.old_int, std::ptr::null_mut());
            return Err(err);
        }
    }
    Ok(())
}

fn restore_stop_handlers(state: &SignalHandlerState, stop_pipe: &'static SelfPipe) {
    // SAFETY: Caller holds `SIGNAL_STATE`, and `state.old_int` / `state.old_term`
    // hold valid dispositions previously populated by `sigaction`.
    unsafe {
        libc::sigaction(libc::SIGINT, &state.old_int, std::ptr::null_mut());
        libc::sigaction(libc::SIGTERM, &state.old_term, std::ptr::null_mut());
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
    // `&sa` / `&mut state.old_winch` are valid, aligned, non-aliasing
    // references.
    unsafe {
        libc::sigemptyset(&mut sa.sa_mask);
        if libc::sigaction(libc::SIGWINCH, &sa, &mut state.old_winch) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn restore_winch_handler(state: &SignalHandlerState, winch_pipe: &'static SelfPipe) {
    // SAFETY: Caller holds `SIGNAL_STATE` and `state.old_winch` holds a valid
    // disposition previously populated by `sigaction`.
    unsafe {
        libc::sigaction(libc::SIGWINCH, &state.old_winch, std::ptr::null_mut());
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

    fn wait_for_stop_or_done(&self, done_fd: i32) -> Option<i32> {
        if let Some(sig) = self.pending_stop_signal() {
            return Some(sig);
        }
        loop {
            let mut pfds = [
                libc::pollfd {
                    fd: self.stop_pipe.read.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: done_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: `pfds` is a valid 2-element `libc::pollfd` array
            // matching `nfds = 2`; `stop_pipe.read` is a process-lifetime open
            // descriptor and `done_fd` stays open across the caller's scoped
            // wait.
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
            if rc < 0 {
                if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    if let Some(sig) = self.pending_stop_signal() {
                        return Some(sig);
                    }
                    continue;
                }
                return None;
            }
            if pfds[1].revents != 0 {
                return None;
            }
            if let Some(sig) = self.pending_stop_signal() {
                return Some(sig);
            }
            if pfds[0].revents != 0 {
                if let Some(sig) = self.drain_stale_stop_wake() {
                    return Some(sig);
                }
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

    pub(crate) fn stop_read_fd(&self) -> i32 {
        self.stop_pipe.read.as_raw_fd()
    }

    pub(crate) fn winch_read_fd(&self) -> i32 {
        self.winch_pipe.read.as_raw_fd()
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

pub(crate) fn wait_child_nowait(child_pid: libc::pid_t) {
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InteractiveOutcome {
    Exited(i32),
    Signaled(i32),
    /// Parent received SIGINT/SIGTERM, forwarded it to the child (with 1s
    /// escalation to SIGKILL), and waited for the child to exit.
    Interrupted(i32),
    SpawnError {
        code: i32,
        message: String,
    },
    WaitError {
        message: String,
    },
}

fn poll_done_or_timeout(done_fd: i32, grace: Duration) -> bool {
    let deadline = Instant::now() + grace;
    loop {
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        let rem_ms = (deadline - now).as_millis().min(i32::MAX as u128) as i32;
        let mut pfd = libc::pollfd {
            fd: done_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `&mut pfd` points to a single initialized `libc::pollfd`
        // matching `nfds = 1`, and `done_fd` remains open across the caller's
        // scoped wait.
        let rc = unsafe { libc::poll(&mut pfd, 1, rem_ms) };
        if rc > 0 {
            return true;
        }
        if rc == 0 {
            return false;
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EINTR) {
            return false;
        }
    }
}

/// Run an interactive external command inheriting stdio and optional
/// non-`O_CLOEXEC` file descriptors (closing parent duplicates immediately
/// after `spawn`). Uses direct `execve` (no `execvp` `/bin/sh` fallback on
/// `ENOEXEC`), returns exit code 127 on spawn failures (matching Go
/// `internal/process/process.go`), and forwards `SIGINT`/`SIGTERM` to the
/// running child with a 1-second grace period before escalating to `SIGKILL`.
pub fn run_interactive_detailed_with_files(
    args: &[String],
    dir: Option<&Path>,
    extra_env: &[(String, String)],
    inherited_files: Vec<File>,
) -> InteractiveOutcome {
    run_interactive_inner(args, dir, extra_env, inherited_files, false)
}

/// Run an interactive external command with child stdout redirected to stderr
/// (dup of fd 2), so command substitutions (`path=$(tasks ...)`) never capture
/// interactive editor TUI output.
pub fn run_interactive_stdout_to_stderr(
    args: &[String],
    dir: Option<&Path>,
    extra_env: &[(String, String)],
) -> InteractiveOutcome {
    run_interactive_inner(args, dir, extra_env, Vec::new(), true)
}

fn run_interactive_inner(
    args: &[String],
    dir: Option<&Path>,
    extra_env: &[(String, String)],
    inherited_files: Vec<File>,
    stdout_to_stderr: bool,
) -> InteractiveOutcome {
    if args.is_empty() || args[0].is_empty() {
        drop(inherited_files);
        return InteractiveOutcome::SpawnError {
            code: 127,
            message: "empty external command".to_string(),
        };
    }

    let signal_guard = match InteractiveSignalGuard::install() {
        Ok(g) => g,
        Err(e) => {
            drop(inherited_files);
            return InteractiveOutcome::SpawnError {
                code: 127,
                message: format!("run {:?}: {e}", args[0]),
            };
        }
    };

    if let Some(early_sig) = signal_guard.pending_stop_signal() {
        drop(inherited_files);
        drop(signal_guard);
        return InteractiveOutcome::Interrupted(early_sig);
    }

    let prepared = match prepare_exec(args, dir, None, extra_env) {
        Ok(p) => p,
        Err(e) => {
            drop(inherited_files);
            drop(signal_guard);
            return InteractiveOutcome::SpawnError {
                code: 127,
                message: format!("run {:?}: {e}", args[0]),
            };
        }
    };

    let inherit_fds: Vec<i32> = inherited_files.iter().map(|f| f.as_raw_fd()).collect();
    let spawn_res = spawn_direct_execve(
        prepared,
        DirectExecConfig {
            dir,
            stdin: Stdio::inherit(),
            stdout: Stdio::inherit(),
            stderr: Stdio::inherit(),
            new_session: false,
            stdout_to_stderr,
            inherit_fds,
        },
    );
    let mut child = match spawn_res {
        Ok(c) => {
            // Child has inherited the non-CLOEXEC descriptors; close parent's
            // duplicates immediately so unrelated threads cannot inherit them.
            drop(inherited_files);
            c
        }
        Err(e) => {
            drop(inherited_files);
            drop(signal_guard);
            return InteractiveOutcome::SpawnError {
                code: 127,
                message: format!("run {:?}: {e}", args[0]),
            };
        }
    };

    let child_pid = child.id() as libc::pid_t;
    let done_pipe = io::pipe();

    let (wait_res, forwarded_sig) = match done_pipe {
        Ok((done_r, done_w)) => {
            let done_r_fd = done_r.as_raw_fd();
            let signal_guard_ref = &signal_guard;
            let forwarded = std::thread::scope(|scope| {
                let watcher = scope.spawn(move || {
                    let sig = signal_guard_ref.wait_for_stop_or_done(done_r_fd)?;
                    // Forward the received signal to the child and escalate to
                    // SIGKILL after 1s if it has not exited.
                    // SAFETY: `child_pid` is our direct child; the outer thread
                    // waits via `wait_child_nowait` (`WNOWAIT`) and only calls
                    // `child.wait()` after `watcher` joins, so `child_pid`
                    // cannot be reaped or reused while `watcher` signals it.
                    unsafe {
                        libc::kill(child_pid, sig);
                    }
                    if !poll_done_or_timeout(done_r_fd, Duration::from_secs(1)) {
                        // SAFETY: Same non-reaped PID guarantee as above;
                        // `child.wait()` does not run until after `watcher`
                        // joins.
                        unsafe {
                            libc::kill(child_pid, libc::SIGKILL);
                        }
                    }
                    Some(sig)
                });

                // Wait for the child to exit WITHOUT reaping it (`WNOWAIT`) so
                // its PID cannot be reused while `watcher` may still call kill().
                wait_child_nowait(child_pid);
                drop(done_w);
                watcher.join().unwrap_or(None)
            });
            drop(done_r);
            let status = child.wait();
            (status, forwarded)
        }
        Err(_) => (child.wait(), None),
    };

    let final_sig = forwarded_sig.or_else(|| signal_guard.pending_stop_signal());
    drop(signal_guard);

    if let Some(sig) = final_sig {
        return InteractiveOutcome::Interrupted(sig);
    }

    match wait_res {
        Ok(status) => {
            if let Some(code) = status.code() {
                InteractiveOutcome::Exited(code)
            } else if let Some(sig) = status.signal() {
                InteractiveOutcome::Signaled(sig)
            } else {
                InteractiveOutcome::Exited(1)
            }
        }
        Err(e) => InteractiveOutcome::WaitError {
            message: format!("wait {:?}: {e}", args[0]),
        },
    }
}

/// Run an external command with piped stdin and inherited stdout/stderr while
/// tracking parent `SIGINT`/`SIGTERM` separately from child-only signals.
pub fn run_piped_stdin_interactive(
    program: &Path,
    args: &[&str],
    dir: &Path,
    stdin_data: &[u8],
) -> (InteractiveOutcome, Option<io::Error>) {
    let signal_guard = match InteractiveSignalGuard::install() {
        Ok(g) => g,
        Err(e) => {
            return (
                InteractiveOutcome::SpawnError {
                    code: 127,
                    message: e.to_string(),
                },
                None,
            );
        }
    };

    if let Some(early_sig) = signal_guard.pending_stop_signal() {
        drop(signal_guard);
        return (InteractiveOutcome::Interrupted(early_sig), None);
    }

    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    // SAFETY: Runs in the forked child before `execve` and only calls
    // `reset_child_signals()`, which performs async-signal-safe `sigaction`
    // and `sigprocmask` calls.
    unsafe {
        cmd.pre_exec(|| {
            reset_child_signals();
            Ok(())
        });
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let early = signal_guard.pending_stop_signal();
            drop(signal_guard);
            if let Some(sig) = early {
                return (InteractiveOutcome::Interrupted(sig), None);
            }
            return (
                InteractiveOutcome::SpawnError {
                    code: 127,
                    message: e.to_string(),
                },
                None,
            );
        }
    };

    let child_pid = child.id() as libc::pid_t;
    let stdin_pipe = child.stdin.take();
    let done_pipe = io::pipe();

    let (wait_res, forwarded_sig, write_err) = match done_pipe {
        Ok((done_r, done_w)) => {
            let done_r_fd = done_r.as_raw_fd();
            let signal_guard_ref = &signal_guard;
            let (forwarded, write_err) = std::thread::scope(|scope| {
                let writer = scope.spawn(move || {
                    stdin_pipe
                        .and_then(|mut stdin| stdin.write_all(stdin_data).err())
                        .filter(|e| e.kind() != io::ErrorKind::BrokenPipe)
                });
                let watcher = scope.spawn(move || {
                    let sig = signal_guard_ref.wait_for_stop_or_done(done_r_fd)?;
                    // SAFETY: `child_pid` is our direct child; the outer thread
                    // waits via `wait_child_nowait` (`WNOWAIT`) and only calls
                    // `child.wait()` after `watcher` joins, so `child_pid`
                    // cannot be reaped or reused while `watcher` signals it.
                    unsafe {
                        libc::kill(child_pid, sig);
                    }
                    if !poll_done_or_timeout(done_r_fd, Duration::from_secs(1)) {
                        // SAFETY: Same non-reaped PID guarantee as above;
                        // `child.wait()` does not run until after `watcher`
                        // joins.
                        unsafe {
                            libc::kill(child_pid, libc::SIGKILL);
                        }
                    }
                    Some(sig)
                });

                wait_child_nowait(child_pid);
                drop(done_w);
                let forwarded = watcher.join().unwrap_or(None);
                let write_err = writer.join().unwrap_or(None);
                (forwarded, write_err)
            });
            drop(done_r);
            (child.wait(), forwarded, write_err)
        }
        Err(_) => {
            let write_err = stdin_pipe
                .and_then(|mut stdin| stdin.write_all(stdin_data).err())
                .filter(|e| e.kind() != io::ErrorKind::BrokenPipe);
            (child.wait(), None, write_err)
        }
    };

    let final_sig = forwarded_sig.or_else(|| signal_guard.pending_stop_signal());
    drop(signal_guard);

    if let Some(sig) = final_sig {
        return (InteractiveOutcome::Interrupted(sig), None);
    }

    let outcome = match wait_res {
        Ok(status) => {
            if let Some(code) = status.code() {
                InteractiveOutcome::Exited(code)
            } else if let Some(sig) = status.signal() {
                InteractiveOutcome::Signaled(sig)
            } else {
                InteractiveOutcome::Exited(1)
            }
        }
        Err(e) => InteractiveOutcome::WaitError {
            message: e.to_string(),
        },
    };
    (outcome, write_err)
}

/// Outcome of running a process-group command with piped stdout (`setsid` +
/// signal forwarding to `-child_pid` + process-group exit verification).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupPipedOutcome {
    Exited(i32),
    Signaled(i32),
    /// Parent received `SIGINT`/`SIGTERM`, forwarded it to `-child_pid` (with
    /// 1s grace period + `SIGKILL`), and waited for the child to exit.
    Interrupted(i32),
    /// Child exited, but its process group still has running processes.
    GroupStillRunning,
    SpawnError {
        code: i32,
        message: String,
    },
    WaitError {
        message: String,
    },
}

/// Run an external command in its own session/process group (`setsid`) with
/// `/dev/null` stdin, inherited stderr, piped stdout streamed to `on_stdout`,
/// optional non-`O_CLOEXEC` inherited files (dropped in parent right after
/// `spawn`), `SIGINT`/`SIGTERM` forwarding to `-child_pid` (1s grace then
/// `SIGKILL`), 2s post-exit stdout drain (`WaitDelay`), and `kill(-pid, 0)`
/// process-group exit verification (matching Go `internal/process/process.go`).
pub fn run_group_piped_stdout<F>(
    args: &[String],
    dir: Option<&Path>,
    extra_env: &[(String, String)],
    inherited_files: Vec<File>,
    mut on_stdout: F,
) -> GroupPipedOutcome
where
    F: FnMut(&[u8]),
{
    if args.is_empty() || args[0].is_empty() {
        drop(inherited_files);
        return GroupPipedOutcome::SpawnError {
            code: 127,
            message: "empty external command".to_string(),
        };
    }

    let signal_guard = match InteractiveSignalGuard::install() {
        Ok(g) => g,
        Err(e) => {
            drop(inherited_files);
            return GroupPipedOutcome::SpawnError {
                code: 127,
                message: format!("run {:?}: {e}", args[0]),
            };
        }
    };

    if let Some(early_sig) = signal_guard.pending_stop_signal() {
        drop(inherited_files);
        drop(signal_guard);
        return GroupPipedOutcome::Interrupted(early_sig);
    }

    let prepared = match prepare_exec(args, dir, None, extra_env) {
        Ok(p) => p,
        Err(e) => {
            drop(inherited_files);
            drop(signal_guard);
            return GroupPipedOutcome::SpawnError {
                code: 127,
                message: format!("run {:?}: {e}", args[0]),
            };
        }
    };

    let inherit_fds: Vec<i32> = inherited_files.iter().map(|f| f.as_raw_fd()).collect();
    let spawn_res = spawn_direct_execve(
        prepared,
        DirectExecConfig {
            dir,
            stdin: Stdio::null(),
            stdout: Stdio::piped(),
            stderr: Stdio::inherit(),
            new_session: true,
            stdout_to_stderr: false,
            inherit_fds,
        },
    );
    let mut child = match spawn_res {
        Ok(c) => {
            // Child inherited the non-CLOEXEC descriptors; close parent copies
            // immediately so unrelated threads cannot inherit them.
            drop(inherited_files);
            c
        }
        Err(e) => {
            drop(inherited_files);
            drop(signal_guard);
            return GroupPipedOutcome::SpawnError {
                code: 127,
                message: format!("run {:?}: {e}", args[0]),
            };
        }
    };

    let child_pid = child.id() as libc::pid_t;
    let stdout = child.stdout.take();
    if let Some(ref s) = stdout {
        // SAFETY: `s` is the live owned `ChildStdout` descriptor and
        // `F_GETFL`/`F_SETFL` take no pointer arguments.
        unsafe {
            let flags = libc::fcntl(s.as_raw_fd(), libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(s.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
        }
    }

    let done_pipe = io::pipe();
    let (wait_res, forwarded_sig, timed_out_wait_delay) = match done_pipe {
        Ok((done_r, done_w)) => {
            let done_r_fd = done_r.as_raw_fd();
            let signal_guard_ref = &signal_guard;
            let (forwarded, wait_delay_hit) = std::thread::scope(|scope| {
                // Thread 1: wait for `child_pid` without reaping (`WNOWAIT`),
                // then drop `done_w` so both `watcher` and stdout drain see EOF.
                let reaper_waiter = scope.spawn(move || {
                    wait_child_nowait(child_pid);
                    drop(done_w);
                });

                // Thread 2: watch for parent SIGINT/SIGTERM and forward to
                // `-child_pid` with 1s grace period before SIGKILL.
                let watcher = scope.spawn(move || {
                    let sig = signal_guard_ref.wait_for_stop_or_done(done_r_fd)?;
                    // SAFETY: The child was spawned with `new_session: true`
                    // (`setsid()`), placing it in its own process group
                    // `pgid == child_pid`. `reaper_waiter` uses
                    // `wait_child_nowait` (`WNOWAIT`) and `child.wait()` only
                    // runs after `watcher` joins, so `child_pid` cannot be
                    // reaped or reused during signaling.
                    unsafe {
                        libc::kill(-child_pid, sig);
                    }
                    let _ = poll_done_or_timeout(done_r_fd, Duration::from_secs(1));
                    // Always follow up with SIGKILL on the process group so no
                    // orphaned tools survive cancellation (matching Go process.go).
                    // SAFETY: Same non-reaped process-group leader guarantee
                    // as above; `child.wait()` only runs after `watcher` joins.
                    unsafe {
                        libc::kill(-child_pid, libc::SIGKILL);
                    }
                    Some(sig)
                });

                // Main thread: stream child stdout with 2s WaitDelay after child exit.
                let mut wait_delay_hit = false;
                if let Some(mut stdout_file) = stdout {
                    let stdout_fd = stdout_file.as_raw_fd();
                    let mut buf = [0u8; 8192];
                    let mut exit_deadline: Option<Instant> = None;
                    loop {
                        let mut eof = false;
                        loop {
                            match stdout_file.read(&mut buf) {
                                Ok(0) => {
                                    eof = true;
                                    break;
                                }
                                Ok(n) => {
                                    on_stdout(&buf[..n]);
                                    continue;
                                }
                                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                                Err(_) => {
                                    eof = true;
                                    break;
                                }
                            }
                        }
                        if eof {
                            break;
                        }
                        let timeout_ms = if let Some(dl) = exit_deadline {
                            let rem = dl.saturating_duration_since(Instant::now());
                            if rem.is_zero() {
                                wait_delay_hit = true;
                                break;
                            }
                            rem.as_millis().min(i32::MAX as u128) as libc::c_int
                        } else {
                            -1
                        };
                        let mut pfds = [
                            libc::pollfd {
                                fd: stdout_fd,
                                events: libc::POLLIN,
                                revents: 0,
                            },
                            libc::pollfd {
                                fd: done_r_fd,
                                events: libc::POLLIN,
                                revents: 0,
                            },
                        ];
                        let nfds = if exit_deadline.is_some() { 1 } else { 2 };
                        // SAFETY: `pfds` is a valid 2-element `libc::pollfd`
                        // array and `nfds` is `1` or `2` (`<= pfds.len()`).
                        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), nfds, timeout_ms) };
                        if rc < 0 {
                            if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                                continue;
                            }
                            break;
                        }
                        if rc == 0 {
                            wait_delay_hit = true;
                            break;
                        }
                        if nfds == 2 && pfds[1].revents != 0 && exit_deadline.is_none() {
                            exit_deadline = Some(Instant::now() + Duration::from_secs(2));
                        }
                    }
                    drop(stdout_file);
                }

                let _ = reaper_waiter.join();
                let forwarded = watcher.join().unwrap_or(None);
                (forwarded, wait_delay_hit)
            });
            drop(done_r);
            (child.wait(), forwarded, wait_delay_hit)
        }
        Err(_) => {
            if let Some(mut stdout_file) = stdout {
                let mut buf = [0u8; 8192];
                while let Ok(n) = stdout_file.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    on_stdout(&buf[..n]);
                }
            }
            (child.wait(), None, false)
        }
    };

    let final_sig = forwarded_sig.or_else(|| signal_guard.pending_stop_signal());
    drop(signal_guard);

    if let Some(sig) = final_sig {
        return GroupPipedOutcome::Interrupted(sig);
    }

    if child_pid > 1 {
        // SAFETY: `child_pid > 1` was spawned in its own session (`pgid ==
        // child_pid`), and signal `0` only checks whether any process remains
        // in that group without delivering a signal.
        let rc = unsafe { libc::kill(-child_pid, 0) };
        if rc == 0 || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
            return GroupPipedOutcome::GroupStillRunning;
        }
    }
    if timed_out_wait_delay {
        return GroupPipedOutcome::GroupStillRunning;
    }

    match wait_res {
        Ok(status) => {
            if let Some(code) = status.code() {
                GroupPipedOutcome::Exited(code)
            } else if let Some(sig) = status.signal() {
                GroupPipedOutcome::Signaled(sig)
            } else {
                GroupPipedOutcome::Exited(1)
            }
        }
        Err(e) => GroupPipedOutcome::WaitError {
            message: format!("wait {:?}: {e}", args[0]),
        },
    }
}

/// Run an interactive external command inheriting stdio and distinguish normal
/// exit codes, signal termination, interruption, and spawn failures (127).
pub fn run_interactive_detailed(
    args: &[String],
    dir: Option<&Path>,
    extra_env: &[(String, String)],
) -> InteractiveOutcome {
    run_interactive_detailed_with_files(args, dir, extra_env, Vec::new())
}

/// Run an interactive external command inheriting stdio and optional
/// non-`O_CLOEXEC` file descriptors (closing parent duplicates immediately
/// after `spawn`).
pub fn run_interactive_with_files(
    args: &[String],
    dir: Option<&Path>,
    extra_env: &[(String, String)],
    inherited_files: Vec<File>,
) -> Result<i32, String> {
    match run_interactive_detailed_with_files(args, dir, extra_env, inherited_files) {
        InteractiveOutcome::Exited(code) => Ok(code),
        InteractiveOutcome::Signaled(sig) | InteractiveOutcome::Interrupted(sig) => Ok(-sig),
        InteractiveOutcome::SpawnError { message, .. }
        | InteractiveOutcome::WaitError { message } => Err(message),
    }
}

/// Run an interactive external command inheriting stdio.
pub fn run_interactive(
    args: &[String],
    dir: Option<&Path>,
    extra_env: &[(String, String)],
) -> Result<i32, String> {
    run_interactive_with_files(args, dir, extra_env, Vec::new())
}

fn quote_arg(value: &str) -> String {
    if !value.is_empty()
        && !value
            .chars()
            .any(|c| " \t\r\n'\"\\$`;&|<>()*?![]{}~".contains(c))
    {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

pub fn format_failure(args: &[String], result: &RunResult) -> String {
    let cmd_disp: Vec<String> = args.iter().map(|a| quote_arg(a)).collect();
    let mut parts = vec![format!(
        "Command failed (exit {}): {}",
        result.code,
        cmd_disp.join(" ")
    )];
    let stdout = String::from_utf8_lossy(&result.stdout);
    let stderr = String::from_utf8_lossy(&result.stderr);
    if !stdout.trim().is_empty() {
        parts.push(format!("stdout:\n{}", stdout.trim()));
    }
    if !stderr.trim().is_empty() {
        parts.push(format!("stderr:\n{}", stderr.trim()));
    }
    if parts.len() == 1 {
        if let Some(ref e) = result.err {
            parts.push(e.clone());
        } else {
            parts.push("No stdout or stderr diagnostics were produced.".to_string());
        }
    }
    parts.join("\n")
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
        // into the live, aligned stack struct `&mut sa`.
        let rc = unsafe { libc::sigaction(sig, std::ptr::null(), &mut sa) };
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
        let stop_r = first.stop_read_fd();
        let stop_w = STOP_WAKE_WR_FD.load(Ordering::Acquire);
        let winch_r = first.winch_read_fd();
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
            assert_eq!(g_watch.stop_read_fd(), stop_r);
            assert_eq!(g_watch.winch_read_fd(), winch_r);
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
                g1.wait_for_stop_or_done(done_r1.as_raw_fd())
            });
            let h2 = scope.spawn(|| {
                ready.wait();
                g2.wait_for_stop_or_done(done_r2.as_raw_fd())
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
                // SAFETY: `&mut pfd` points to a single initialized
                // `libc::pollfd` matching `nfds = 1` for a live test pipe fd.
                let rc = unsafe { libc::poll(&mut pfd, 1, rem) };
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
    fn prepared_exec_preserves_pointers_when_moved_into_send_sync_closure() {
        use std::ffi::CStr;

        let args = vec![
            "/bin/echo".to_string(),
            "hello".to_string(),
            "world".to_string(),
        ];
        let base_env = vec![
            ("PATH".to_string(), "/usr/bin:/bin".to_string()),
            ("FOO".to_string(), "old".to_string()),
        ];
        let extra_env = vec![
            ("FOO".to_string(), "new".to_string()),
            ("BAR".to_string(), "baz".to_string()),
        ];
        let prepared =
            prepare_exec(&args, None, Some(&base_env), &extra_env).expect("prepare_exec");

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
    fn run_captured_direct_execve_rejects_enoexec_and_honors_custom_env() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let bad_script = tmp.path().join("no-shebang");
        fs::write(&bad_script, "echo SHOULD_NOT_RUN\n").expect("write script");
        fs::set_permissions(&bad_script, fs::Permissions::from_mode(0o755)).expect("chmod");

        let res = run_captured(
            &[bad_script.to_string_lossy().into_owned()],
            Some(tmp.path()),
            None,
            None,
            false,
        );
        assert_eq!(res.code, 127);
        assert_eq!(res.raw_os_error, Some(libc::ENOEXEC));
        assert!(
            res.stdout.is_empty(),
            "ENOEXEC must not fall back to /bin/sh"
        );

        let custom_env = vec![
            ("PATH".to_string(), "/usr/bin:/bin".to_string()),
            ("TASKS_TEST_VAR".to_string(), "direct_execve_ok".to_string()),
        ];
        let ok = run_captured(
            &[
                "sh".to_string(),
                "-c".to_string(),
                "printf '%s:%s' \"$TASKS_TEST_VAR\" \"$(pwd -P)\"".to_string(),
            ],
            Some(tmp.path()),
            Some(&custom_env),
            None,
            true,
        );
        assert_eq!(ok.code, 0, "err={:?}", ok.err);
        let canonical = fs::canonicalize(tmp.path()).expect("canonicalize");
        assert_eq!(
            String::from_utf8_lossy(&ok.stdout),
            format!("direct_execve_ok:{}", canonical.display())
        );
    }
}
