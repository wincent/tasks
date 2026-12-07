use std::borrow::Cow;
use std::ffi::{CString, OsString};
use std::fs::{self, File};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicI32, Ordering};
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
    _argv_cs: Vec<CString>,
    argv_ptrs: Vec<*const libc::c_char>,
    _env_cs: Vec<CString>,
    env_ptrs: Vec<*const libc::c_char>,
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
        _argv_cs: argv_cs,
        argv_ptrs,
        _env_cs: env_cs,
        env_ptrs,
    })
}

/// Reset SIGINT, SIGTERM, and SIGPIPE to default dispositions and unblock
/// SIGINT/SIGTERM in the child before `execve`. Async-signal-safe.
unsafe fn reset_child_signals() {
    let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
    sa.sa_sigaction = libc::SIG_DFL;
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

fn attach_direct_execve(
    cmd: &mut Command,
    prepared: &PreparedExec,
    new_session: bool,
    stdout_to_stderr: bool,
    inherit_fds: &[i32],
) {
    let prog_addr = prepared.exec_path.as_ptr() as usize;
    let argv_addr = prepared.argv_ptrs.as_ptr() as usize;
    let env_addr = prepared.env_ptrs.as_ptr() as usize;
    let mut keep_fds = [-1i32; 8];
    let keep_len = inherit_fds.len().min(keep_fds.len());
    keep_fds[..keep_len].copy_from_slice(&inherit_fds[..keep_len]);
    unsafe {
        cmd.pre_exec(move || {
            if new_session && libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            if stdout_to_stderr && libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO) == -1 {
                return Err(io::Error::last_os_error());
            }
            for &fd in &keep_fds[..keep_len] {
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
            libc::execve(
                prog_addr as *const libc::c_char,
                argv_addr as *const *const libc::c_char,
                env_addr as *const *const libc::c_char,
            );
            Err(io::Error::last_os_error())
        });
    }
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
    let mut cmd = Command::new(&args[0]);
    cmd.args(&args[1..]);
    if let Some(d) = dir {
        cmd.current_dir(d);
    }
    if stdin_data.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    attach_direct_execve(&mut cmd, &prepared, new_session, false, &[]);

    let spawn_res = cmd.spawn();
    drop(prepared);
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

const MAX_WAKE_SLOTS: usize = 64;
static INTERACTIVE_SIGNAL: AtomicI32 = AtomicI32::new(0);
static WAKE_FDS: [AtomicI32; MAX_WAKE_SLOTS] = [const { AtomicI32::new(-1) }; MAX_WAKE_SLOTS];

struct SignalHandlerState {
    active: usize,
    old_int: libc::sigaction,
    old_term: libc::sigaction,
}

static SIGNAL_STATE: Mutex<Option<SignalHandlerState>> = Mutex::new(None);

extern "C" fn interactive_signal_handler(sig: libc::c_int) {
    let _ = INTERACTIVE_SIGNAL.compare_exchange(0, sig, Ordering::SeqCst, Ordering::SeqCst);
    let byte = 1u8;
    for slot in &WAKE_FDS {
        let fd = slot.load(Ordering::Acquire);
        if fd >= 0 {
            unsafe {
                libc::write(fd, (&byte as *const u8).cast(), 1);
            }
        }
    }
}

fn create_nonblocking_cloexec_pipe() -> Result<(i32, i32), io::Error> {
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    for fd in fds {
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
            let fd_flags = libc::fcntl(fd, libc::F_GETFD);
            if fd_flags >= 0 {
                libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
            }
        }
    }
    Ok((fds[0], fds[1]))
}

struct InteractiveSignalGuard {
    read_fd: i32,
    write_fd: i32,
    slot: Option<usize>,
}

impl InteractiveSignalGuard {
    fn install() -> Result<Self, io::Error> {
        let (read_fd, write_fd) = create_nonblocking_cloexec_pipe()?;
        let mut guard = SIGNAL_STATE
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let state = guard.get_or_insert_with(|| SignalHandlerState {
            active: 0,
            old_int: unsafe { std::mem::zeroed() },
            old_term: unsafe { std::mem::zeroed() },
        });
        let mut slot = None;
        for (idx, cell) in WAKE_FDS.iter().enumerate() {
            if cell
                .compare_exchange(-1, write_fd, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                slot = Some(idx);
                break;
            }
        }
        if state.active == 0 {
            INTERACTIVE_SIGNAL.store(0, Ordering::SeqCst);
            let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
            sa.sa_sigaction = interactive_signal_handler as *const () as usize;
            unsafe {
                libc::sigemptyset(&mut sa.sa_mask);
                libc::sigaction(libc::SIGINT, &sa, &mut state.old_int);
                libc::sigaction(libc::SIGTERM, &sa, &mut state.old_term);
            }
        }
        state.active += 1;
        Ok(Self {
            read_fd,
            write_fd,
            slot,
        })
    }
}

impl Drop for InteractiveSignalGuard {
    fn drop(&mut self) {
        let mut guard = SIGNAL_STATE
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(idx) = self.slot {
            WAKE_FDS[idx].store(-1, Ordering::Release);
        }
        if let Some(state) = guard.as_mut() {
            state.active = state.active.saturating_sub(1);
            if state.active == 0 {
                unsafe {
                    libc::sigaction(libc::SIGINT, &state.old_int, std::ptr::null_mut());
                    libc::sigaction(libc::SIGTERM, &state.old_term, std::ptr::null_mut());
                }
                INTERACTIVE_SIGNAL.store(0, Ordering::SeqCst);
            }
        }
        unsafe {
            libc::close(self.read_fd);
            libc::close(self.write_fd);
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

    let early_sig = INTERACTIVE_SIGNAL.load(Ordering::SeqCst);
    if early_sig != 0 {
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

    let mut cmd = Command::new(&args[0]);
    cmd.args(&args[1..]);
    if let Some(d) = dir {
        cmd.current_dir(d);
    }
    let inherit_fds: Vec<i32> = inherited_files.iter().map(|f| f.as_raw_fd()).collect();
    attach_direct_execve(&mut cmd, &prepared, false, stdout_to_stderr, &inherit_fds);

    let spawn_res = cmd.spawn();
    drop(prepared);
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
    let done_pipe = create_nonblocking_cloexec_pipe();

    let (wait_res, forwarded_sig) = match done_pipe {
        Ok((done_r, done_w)) => {
            let sig_r = signal_guard.read_fd;
            let forwarded = std::thread::scope(|scope| {
                let watcher = scope.spawn(move || {
                    let mut sig = INTERACTIVE_SIGNAL.load(Ordering::SeqCst);
                    if sig == 0 {
                        loop {
                            let mut pfds = [
                                libc::pollfd {
                                    fd: sig_r,
                                    events: libc::POLLIN,
                                    revents: 0,
                                },
                                libc::pollfd {
                                    fd: done_r,
                                    events: libc::POLLIN,
                                    revents: 0,
                                },
                            ];
                            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
                            if rc < 0 {
                                if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                                    sig = INTERACTIVE_SIGNAL.load(Ordering::SeqCst);
                                    if sig != 0 {
                                        break;
                                    }
                                    continue;
                                }
                                return None;
                            }
                            if pfds[1].revents != 0 {
                                return None;
                            }
                            sig = INTERACTIVE_SIGNAL.load(Ordering::SeqCst);
                            if sig != 0 {
                                break;
                            }
                            if pfds[0].revents != 0 {
                                let mut buf = [0u8; 32];
                                unsafe {
                                    libc::read(sig_r, buf.as_mut_ptr().cast(), buf.len());
                                }
                                sig = INTERACTIVE_SIGNAL.load(Ordering::SeqCst);
                                if sig != 0 {
                                    break;
                                }
                            }
                        }
                    }
                    // Forward the received signal to the child and escalate to
                    // SIGKILL after 1s if it has not exited.
                    unsafe {
                        libc::kill(child_pid, sig);
                    }
                    if !poll_done_or_timeout(done_r, Duration::from_secs(1)) {
                        unsafe {
                            libc::kill(child_pid, libc::SIGKILL);
                        }
                    }
                    Some(sig)
                });

                // Wait for the child to exit WITHOUT reaping it (`WNOWAIT`) so
                // its PID cannot be reused while `watcher` may still call kill().
                loop {
                    let mut siginfo: libc::siginfo_t = unsafe { std::mem::zeroed() };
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
                unsafe {
                    libc::close(done_w);
                }
                watcher.join().unwrap_or(None)
            });
            unsafe {
                libc::close(done_r);
            }
            let status = child.wait();
            (status, forwarded)
        }
        Err(_) => (child.wait(), None),
    };

    let final_sig = forwarded_sig.or_else(|| {
        let s = INTERACTIVE_SIGNAL.load(Ordering::SeqCst);
        (s != 0).then_some(s)
    });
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

    let early_sig = INTERACTIVE_SIGNAL.load(Ordering::SeqCst);
    if early_sig != 0 {
        drop(signal_guard);
        return (InteractiveOutcome::Interrupted(early_sig), None);
    }

    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    unsafe {
        cmd.pre_exec(|| {
            reset_child_signals();
            Ok(())
        });
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let early = INTERACTIVE_SIGNAL.load(Ordering::SeqCst);
            drop(signal_guard);
            if early != 0 {
                return (InteractiveOutcome::Interrupted(early), None);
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
    let done_pipe = create_nonblocking_cloexec_pipe();

    let (wait_res, forwarded_sig, write_err) = match done_pipe {
        Ok((done_r, done_w)) => {
            let sig_r = signal_guard.read_fd;
            let (forwarded, write_err) = std::thread::scope(|scope| {
                let writer = scope.spawn(move || {
                    stdin_pipe
                        .and_then(|mut stdin| {
                            use std::io::Write;
                            stdin.write_all(stdin_data).err()
                        })
                        .filter(|e| e.kind() != io::ErrorKind::BrokenPipe)
                });
                let watcher = scope.spawn(move || {
                    let mut sig = INTERACTIVE_SIGNAL.load(Ordering::SeqCst);
                    if sig == 0 {
                        loop {
                            let mut pfds = [
                                libc::pollfd {
                                    fd: sig_r,
                                    events: libc::POLLIN,
                                    revents: 0,
                                },
                                libc::pollfd {
                                    fd: done_r,
                                    events: libc::POLLIN,
                                    revents: 0,
                                },
                            ];
                            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
                            if rc < 0 {
                                if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                                    sig = INTERACTIVE_SIGNAL.load(Ordering::SeqCst);
                                    if sig != 0 {
                                        break;
                                    }
                                    continue;
                                }
                                return None;
                            }
                            if pfds[1].revents != 0 {
                                return None;
                            }
                            sig = INTERACTIVE_SIGNAL.load(Ordering::SeqCst);
                            if sig != 0 {
                                break;
                            }
                            if pfds[0].revents != 0 {
                                let mut buf = [0u8; 32];
                                unsafe {
                                    libc::read(sig_r, buf.as_mut_ptr().cast(), buf.len());
                                }
                                sig = INTERACTIVE_SIGNAL.load(Ordering::SeqCst);
                                if sig != 0 {
                                    break;
                                }
                            }
                        }
                    }
                    unsafe {
                        libc::kill(child_pid, sig);
                    }
                    if !poll_done_or_timeout(done_r, Duration::from_secs(1)) {
                        unsafe {
                            libc::kill(child_pid, libc::SIGKILL);
                        }
                    }
                    Some(sig)
                });

                loop {
                    let mut siginfo: libc::siginfo_t = unsafe { std::mem::zeroed() };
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
                unsafe {
                    libc::close(done_w);
                }
                let forwarded = watcher.join().unwrap_or(None);
                let write_err = writer.join().unwrap_or(None);
                (forwarded, write_err)
            });
            unsafe {
                libc::close(done_r);
            }
            (child.wait(), forwarded, write_err)
        }
        Err(_) => {
            let write_err = stdin_pipe
                .and_then(|mut stdin| {
                    use std::io::Write;
                    stdin.write_all(stdin_data).err()
                })
                .filter(|e| e.kind() != io::ErrorKind::BrokenPipe);
            (child.wait(), None, write_err)
        }
    };

    let final_sig = forwarded_sig.or_else(|| {
        let s = INTERACTIVE_SIGNAL.load(Ordering::SeqCst);
        (s != 0).then_some(s)
    });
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

    let early_sig = INTERACTIVE_SIGNAL.load(Ordering::SeqCst);
    if early_sig != 0 {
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

    let mut cmd = Command::new(&args[0]);
    cmd.args(&args[1..]);
    if let Some(d) = dir {
        cmd.current_dir(d);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let inherit_fds: Vec<i32> = inherited_files.iter().map(|f| f.as_raw_fd()).collect();
    attach_direct_execve(&mut cmd, &prepared, true, false, &inherit_fds);

    let spawn_res = cmd.spawn();
    drop(prepared);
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
        unsafe {
            let flags = libc::fcntl(s.as_raw_fd(), libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(s.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
        }
    }

    let done_pipe = create_nonblocking_cloexec_pipe();
    let (wait_res, forwarded_sig, timed_out_wait_delay) = match done_pipe {
        Ok((done_r, done_w)) => {
            let sig_r = signal_guard.read_fd;
            let (forwarded, wait_delay_hit) = std::thread::scope(|scope| {
                // Thread 1: wait for `child_pid` without reaping (`WNOWAIT`),
                // then close `done_w` so both `watcher` and stdout drain see EOF.
                let reaper_waiter = scope.spawn(move || {
                    loop {
                        let mut siginfo: libc::siginfo_t = unsafe { std::mem::zeroed() };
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
                    unsafe {
                        libc::close(done_w);
                    }
                });

                // Thread 2: watch for parent SIGINT/SIGTERM and forward to
                // `-child_pid` with 1s grace period before SIGKILL.
                let watcher = scope.spawn(move || {
                    let mut sig = INTERACTIVE_SIGNAL.load(Ordering::SeqCst);
                    if sig == 0 {
                        loop {
                            let mut pfds = [
                                libc::pollfd {
                                    fd: sig_r,
                                    events: libc::POLLIN,
                                    revents: 0,
                                },
                                libc::pollfd {
                                    fd: done_r,
                                    events: libc::POLLIN,
                                    revents: 0,
                                },
                            ];
                            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
                            if rc < 0 {
                                if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                                    sig = INTERACTIVE_SIGNAL.load(Ordering::SeqCst);
                                    if sig != 0 {
                                        break;
                                    }
                                    continue;
                                }
                                return None;
                            }
                            if pfds[1].revents != 0 {
                                return None;
                            }
                            sig = INTERACTIVE_SIGNAL.load(Ordering::SeqCst);
                            if sig != 0 {
                                break;
                            }
                            if pfds[0].revents != 0 {
                                let mut buf = [0u8; 32];
                                unsafe {
                                    libc::read(sig_r, buf.as_mut_ptr().cast(), buf.len());
                                }
                                sig = INTERACTIVE_SIGNAL.load(Ordering::SeqCst);
                                if sig != 0 {
                                    break;
                                }
                            }
                        }
                    }
                    unsafe {
                        libc::kill(-child_pid, sig);
                    }
                    let _ = poll_done_or_timeout(done_r, Duration::from_secs(1));
                    // Always follow up with SIGKILL on the process group so no
                    // orphaned tools survive cancellation (matching Go process.go).
                    unsafe {
                        libc::kill(-child_pid, libc::SIGKILL);
                    }
                    Some(sig)
                });

                // Main thread: stream child stdout with 2s WaitDelay after child exit.
                let mut wait_delay_hit = false;
                if let Some(stdout_file) = stdout {
                    let stdout_fd = stdout_file.as_raw_fd();
                    let mut buf = [0u8; 8192];
                    let mut exit_deadline: Option<Instant> = None;
                    loop {
                        let mut eof = false;
                        loop {
                            let n = unsafe {
                                libc::read(stdout_fd, buf.as_mut_ptr().cast(), buf.len())
                            };
                            if n > 0 {
                                on_stdout(&buf[..n as usize]);
                                continue;
                            }
                            if n == 0 {
                                eof = true;
                                break;
                            }
                            let raw = io::Error::last_os_error().raw_os_error().unwrap_or(0);
                            if raw == libc::EINTR {
                                continue;
                            }
                            if raw == libc::EAGAIN || raw == libc::EWOULDBLOCK {
                                break;
                            }
                            eof = true;
                            break;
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
                                fd: done_r,
                                events: libc::POLLIN,
                                revents: 0,
                            },
                        ];
                        let nfds = if exit_deadline.is_some() { 1 } else { 2 };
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
            unsafe {
                libc::close(done_r);
            }
            (child.wait(), forwarded, wait_delay_hit)
        }
        Err(_) => {
            if let Some(mut stdout_file) = stdout {
                use std::io::Read;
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

    let final_sig = forwarded_sig.or_else(|| {
        let s = INTERACTIVE_SIGNAL.load(Ordering::SeqCst);
        (s != 0).then_some(s)
    });
    drop(signal_guard);

    if let Some(sig) = final_sig {
        return GroupPipedOutcome::Interrupted(sig);
    }

    if child_pid > 1 {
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
