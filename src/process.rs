use std::borrow::Cow;
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read as _, Write as _};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use crate::sys::{self, DirectExecConfig, InteractiveSignalGuard, PreparedExec};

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

fn is_executable_regular_file(path: &Path) -> Result<bool, bool> {
    let Ok(meta) = fs::metadata(path) else {
        return Ok(false);
    };
    if !meta.is_file() {
        return Ok(false);
    }
    if meta.permissions().mode() & 0o111 != 0 && sys::is_executable_access(path) {
        Ok(true)
    } else {
        Err(true)
    }
}

fn resolve_executable_path(
    program: impl AsRef<OsStr>,
    path_env: Option<&OsString>,
) -> Result<PathBuf, io::Error> {
    let program = program.as_ref();
    let prog_bytes = program.as_bytes();
    if prog_bytes.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "empty external command",
        ));
    }
    if prog_bytes.contains(&b'/') {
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
        let seg_path = Path::new(OsStr::from_bytes(segment));
        if segment.is_empty() || !seg_path.is_absolute() {
            continue;
        }
        let full = seg_path.join(program);
        match is_executable_regular_file(&full) {
            Ok(true) => return Ok(full),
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

fn prepare_exec<S: AsRef<OsStr>>(
    args: &[S],
    base_env: Option<&[(String, String)]>,
    extra_env: &[(String, String)],
) -> Result<PreparedExec, io::Error> {
    if args.is_empty() || args[0].as_ref().is_empty() {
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

    let resolved_prog = resolve_executable_path(&args[0], path_env.as_ref())?;
    let exec_path = CString::new(resolved_prog.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "executable path contains NUL"))?;

    let mut argv_cs = Vec::with_capacity(args.len());
    for arg in args {
        argv_cs.push(
            CString::new(arg.as_ref().as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "argument contains NUL")
            })?,
        );
    }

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

    Ok(PreparedExec::new(exec_path, argv_cs, env_cs))
}

#[derive(Debug, Clone)]
pub struct RunResult {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub err: Option<String>,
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
        };
    }
    let prepared = match prepare_exec(args, env, &[]) {
        Ok(p) => p,
        Err(e) => {
            return RunResult {
                code: 127,
                stdout: Vec::new(),
                stderr: Vec::new(),
                err: Some(e.to_string()),
            };
        }
    };
    let stdin = if stdin_data.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    };
    let spawn_res = sys::spawn_direct_execve(
        prepared,
        DirectExecConfig {
            dir,
            stdin,
            stdout: Stdio::piped(),
            stderr: Stdio::piped(),
            new_session,
            stdout_to_stderr: false,
            inherit_files: &[],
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
            }
        }
        Err(e) => RunResult {
            code: 1,
            stdout: Vec::new(),
            stderr: Vec::new(),
            err: Some(e.to_string()),
        },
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

    let prepared = match prepare_exec(args, None, extra_env) {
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

    let spawn_res = sys::spawn_direct_execve(
        prepared,
        DirectExecConfig {
            dir,
            stdin: Stdio::inherit(),
            stdout: Stdio::inherit(),
            stderr: Stdio::inherit(),
            new_session: false,
            stdout_to_stderr,
            inherit_files: &inherited_files,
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

    let child_pid = child.id();
    let done_pipe = io::pipe();

    let (wait_res, forwarded_sig) = match done_pipe {
        Ok((done_r, done_w)) => {
            let done_fd = done_r.as_fd();
            let signal_guard_ref = &signal_guard;
            let forwarded = std::thread::scope(|scope| {
                let watcher = scope.spawn(move || {
                    let sig = signal_guard_ref.wait_for_stop_or_done(done_fd)?;
                    // Forward the received signal to the child and escalate to
                    // SIGKILL after 1s if it has not exited. The outer thread
                    // waits via `wait_child_nowait` (`WNOWAIT`) and only calls
                    // `child.wait()` after `watcher` joins, so `child_pid`
                    // cannot be reaped or reused while `watcher` signals it.
                    sys::signal_pid(child_pid, sig);
                    if !sys::poll_fd_ready(done_fd, Some(Duration::from_secs(1))) {
                        sys::signal_pid(child_pid, libc::SIGKILL);
                    }
                    Some(sig)
                });

                // Wait for the child to exit WITHOUT reaping it (`WNOWAIT`) so
                // its PID cannot be reused while `watcher` may still call kill().
                sys::wait_child_nowait(child_pid);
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
/// Uses direct `execve` so invalid binaries fail with `ENOEXEC` rather than
/// silently falling back to `/bin/sh`.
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

    let mut argv: Vec<&OsStr> = Vec::with_capacity(1 + args.len());
    argv.push(program.as_os_str());
    argv.extend(args.iter().map(OsStr::new));

    let prepared = match prepare_exec(&argv, None, &[]) {
        Ok(p) => p,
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

    let spawn_res = sys::spawn_direct_execve(
        prepared,
        DirectExecConfig {
            dir: Some(dir),
            stdin: Stdio::piped(),
            stdout: Stdio::inherit(),
            stderr: Stdio::inherit(),
            new_session: false,
            stdout_to_stderr: false,
            inherit_files: &[],
        },
    );

    let mut child = match spawn_res {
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

    let child_pid = child.id();
    let stdin_pipe = child.stdin.take();
    let done_pipe = io::pipe();

    let (wait_res, forwarded_sig, write_err) = match done_pipe {
        Ok((done_r, done_w)) => {
            let done_fd = done_r.as_fd();
            let signal_guard_ref = &signal_guard;
            let (forwarded, write_err) = std::thread::scope(|scope| {
                let writer = scope.spawn(move || {
                    stdin_pipe
                        .and_then(|mut stdin| stdin.write_all(stdin_data).err())
                        .filter(|e| e.kind() != io::ErrorKind::BrokenPipe)
                });
                let watcher = scope.spawn(move || {
                    let sig = signal_guard_ref.wait_for_stop_or_done(done_fd)?;
                    sys::signal_pid(child_pid, sig);
                    if !sys::poll_fd_ready(done_fd, Some(Duration::from_secs(1))) {
                        sys::signal_pid(child_pid, libc::SIGKILL);
                    }
                    Some(sig)
                });

                sys::wait_child_nowait(child_pid);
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

    let prepared = match prepare_exec(args, None, extra_env) {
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

    let (stdout_read, stdout_write) = match io::pipe() {
        Ok(p) => p,
        Err(e) => {
            drop(inherited_files);
            drop(signal_guard);
            return GroupPipedOutcome::SpawnError {
                code: 127,
                message: format!("run {:?}: create stdout pipe: {e}", args[0]),
            };
        }
    };
    if let Err(e) = sys::set_nonblocking(&stdout_read, true) {
        drop(inherited_files);
        drop(signal_guard);
        return GroupPipedOutcome::SpawnError {
            code: 127,
            message: format!("run {:?}: configure stdout pipe: {e}", args[0]),
        };
    }

    let spawn_res = sys::spawn_direct_execve(
        prepared,
        DirectExecConfig {
            dir,
            stdin: Stdio::null(),
            stdout: Stdio::from(stdout_write),
            stderr: Stdio::inherit(),
            new_session: true,
            stdout_to_stderr: false,
            inherit_files: &inherited_files,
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

    let child_pid = child.id();
    let mut stdout_file = stdout_read;

    let done_pipe = io::pipe();
    let (wait_res, forwarded_sig, timed_out_wait_delay) = match done_pipe {
        Ok((done_r, done_w)) => {
            let done_fd = done_r.as_fd();
            let signal_guard_ref = &signal_guard;
            let (forwarded, wait_delay_hit) = std::thread::scope(|scope| {
                // Thread 1: wait for `child_pid` without reaping (`WNOWAIT`),
                // then drop `done_w` so both `watcher` and stdout drain see EOF.
                let reaper_waiter = scope.spawn(move || {
                    sys::wait_child_nowait(child_pid);
                    drop(done_w);
                });

                // Thread 2: watch for parent SIGINT/SIGTERM and forward to
                // `-child_pid` with 1s grace period before SIGKILL.
                let watcher = scope.spawn(move || {
                    let sig = signal_guard_ref.wait_for_stop_or_done(done_fd)?;
                    // The child was spawned with `new_session: true` (`setsid`),
                    // placing it in its own process group `pgid == child_pid`.
                    // `reaper_waiter` uses `wait_child_nowait` (`WNOWAIT`) and
                    // `child.wait()` only runs after `watcher` joins, so
                    // `child_pid` cannot be reaped or reused during signaling.
                    sys::signal_process_group(child_pid, sig);
                    let _ = sys::poll_fd_ready(done_fd, Some(Duration::from_secs(1)));
                    // Always follow up with SIGKILL on the process group so no
                    // orphaned tools survive cancellation (matching Go process.go).
                    sys::signal_process_group(child_pid, libc::SIGKILL);
                    Some(sig)
                });

                // Main thread: stream child stdout with 2s WaitDelay after child exit.
                let mut wait_delay_hit = false;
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
                    let poll_res = if let Some(dl) = exit_deadline {
                        let rem = dl.saturating_duration_since(Instant::now());
                        if rem.is_zero() {
                            wait_delay_hit = true;
                            break;
                        }
                        sys::poll_readable([stdout_file.as_fd()], Some(rem))
                            .map(|opt| opt.map(|[s]| [s, false]))
                    } else {
                        sys::poll_readable([stdout_file.as_fd(), done_fd], None)
                    };
                    match poll_res {
                        Ok(Some([_, done_ready])) => {
                            if done_ready && exit_deadline.is_none() {
                                exit_deadline = Some(Instant::now() + Duration::from_secs(2));
                            }
                        }
                        Ok(None) => {
                            wait_delay_hit = true;
                            break;
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                drop(stdout_file);

                let _ = reaper_waiter.join();
                let forwarded = watcher.join().unwrap_or(None);
                (forwarded, wait_delay_hit)
            });
            drop(done_r);
            (child.wait(), forwarded, wait_delay_hit)
        }
        Err(_) => {
            let mut buf = [0u8; 8192];
            loop {
                match stdout_file.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => on_stdout(&buf[..n]),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        match sys::poll_readable([stdout_file.as_fd()], None) {
                            Ok(_) => continue,
                            Err(pe) if pe.kind() == io::ErrorKind::Interrupted => continue,
                            Err(_) => break,
                        }
                    }
                    Err(_) => break,
                }
            }
            drop(stdout_file);
            (child.wait(), None, false)
        }
    };

    let final_sig = forwarded_sig.or_else(|| signal_guard.pending_stop_signal());
    drop(signal_guard);

    if let Some(sig) = final_sig {
        return GroupPipedOutcome::Interrupted(sig);
    }

    if sys::process_group_alive(child_pid) {
        return GroupPipedOutcome::GroupStillRunning;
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
mod tests {
    use super::*;

    #[test]
    fn split_words_handles_multiword_quotes_and_escapes() {
        assert_eq!(
            split_words("nvim -u 'my init.lua' \"a \\\"b\\\"\"").unwrap(),
            vec!["nvim", "-u", "my init.lua", "a \"b\""]
        );
        assert_eq!(
            split_words(" \t code \r\n --wait   file\\ name.md \t ").unwrap(),
            vec!["code", "--wait", "file name.md"]
        );
        // Single quotes preserve backslashes and double quotes literally.
        assert_eq!(
            split_words("ed 'a\\b\\n\"c\"'").unwrap(),
            vec!["ed", "a\\b\\n\"c\""]
        );
        // Double quotes unescape \" and \\, preserve other \x sequences, and keep single quotes.
        assert_eq!(
            split_words("ed \"a'b\" \"c\\\\d\" \"e\\nf\" \"g\\\"h\"").unwrap(),
            vec!["ed", "a'b", "c\\d", "e\\nf", "g\"h"]
        );
        // Unquoted escapes and adjacent quoted/unquoted segments concatenate into one word.
        assert_eq!(
            split_words("vi foo'bar'\"baz\" a\\'b\\\"c\\\\d").unwrap(),
            vec!["vi", "foobarbaz", "a'b\"c\\d"]
        );
        // Empty quoted non-program arguments are preserved.
        assert_eq!(
            split_words("nvim '' \"\" -c \"\"").unwrap(),
            vec!["nvim", "", "", "-c", ""]
        );
    }

    #[test]
    fn split_words_rejects_invalid_and_empty_commands() {
        assert_eq!(
            split_words("nvim \\").unwrap_err(),
            "editor command ends with an escape"
        );
        assert_eq!(
            split_words("nvim \"arg\\").unwrap_err(),
            "editor command ends with an escape"
        );
        assert_eq!(
            split_words("unterminated 'quote").unwrap_err(),
            "editor command has an unterminated quote"
        );
        assert_eq!(
            split_words("nvim \"unterminated").unwrap_err(),
            "editor command has an unterminated quote"
        );
        for empty in ["", "   \t\r\n ", "'' --flag", "\"\" --flag"] {
            assert_eq!(
                split_words(empty).unwrap_err(),
                "editor command must not be empty",
                "expected empty error for {empty:?}"
            );
        }
    }

    #[test]
    fn run_captured_direct_execve_rejects_enoexec_and_honors_custom_env() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let bad_script = tmp.path().join("no-shebang");
        crate::test_common::write_executable(&bad_script, "echo SHOULD_NOT_RUN\n");

        let res = run_captured(
            &[bad_script.to_string_lossy().into_owned()],
            Some(tmp.path()),
            None,
            None,
            false,
        );
        assert_eq!(res.code, 127);
        assert_eq!(
            res.err,
            Some(io::Error::from_raw_os_error(libc::ENOEXEC).to_string())
        );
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

    #[test]
    fn run_captured_streams_large_stdin_and_stdout_without_pipe_deadlock() {
        // 512 KiB comfortably exceeds the OS pipe buffer (64 KiB on Linux/macOS).
        let payload: Vec<u8> = (0..(512 * 1024)).map(|i| (i % 251) as u8).collect();
        let cat_args = vec!["/bin/cat".to_string()];
        let res = run_captured(&cat_args, None, None, Some(&payload), false);
        assert_eq!(res.code, 0, "cat failed: {:?}", res.err);
        assert_eq!(res.stdout, payload);
        assert!(res.stderr.is_empty());

        // Early-exiting child that ignores large stdin must not hang or fail.
        let early_args = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "exit 0".to_string(),
        ];
        let early = run_captured(&early_args, None, None, Some(&payload), false);
        assert_eq!(early.code, 0, "early exit failed: {:?}", early.err);
    }

    #[test]
    fn run_piped_stdin_interactive_direct_execve_rejects_enoexec_and_pipes_stdin() {
        let _lock = crate::sys::SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        let tmp = tempfile::TempDir::new().expect("tempdir");

        // 1. Executable script lacking a `#!` shebang must fail with ENOEXEC
        //    rather than falling back to `/bin/sh`.
        let bad_script = tmp.path().join("no-shebang");
        let bad_marker = tmp.path().join("bad-ran");
        crate::test_common::write_executable(&bad_script, "echo SHOULD_NOT_RUN > \"$1\"\n");

        let (outcome, write_err) = run_piped_stdin_interactive(
            &bad_script,
            &[bad_marker.to_str().unwrap()],
            tmp.path(),
            b"ignored stdin\n",
        );
        assert_eq!(
            outcome,
            InteractiveOutcome::SpawnError {
                code: 127,
                message: io::Error::from_raw_os_error(libc::ENOEXEC).to_string(),
            }
        );
        assert!(write_err.is_none());
        assert!(
            !bad_marker.exists(),
            "ENOEXEC must not fall back to /bin/sh"
        );

        // 2. Valid executable receives piped stdin, arguments, and working dir.
        let good_script = tmp.path().join("valid-script");
        let captured_stdin = tmp.path().join("captured-stdin");
        let captured_meta = tmp.path().join("captured-meta");
        crate::test_common::write_executable(
            &good_script,
            "#!/bin/sh\ncat > \"$1\"\nprintf '%s:%s' \"$3\" \"$(pwd -P)\" > \"$2\"\n",
        );
        let payload = b"hello via piped stdin\nline 2\n";
        let (outcome, write_err) = run_piped_stdin_interactive(
            &good_script,
            &[
                captured_stdin.to_str().unwrap(),
                captured_meta.to_str().unwrap(),
                "arg-ok",
            ],
            tmp.path(),
            payload,
        );
        assert_eq!(outcome, InteractiveOutcome::Exited(0));
        assert!(write_err.is_none());
        assert_eq!(fs::read(&captured_stdin).expect("read stdin"), payload);
        let canonical = fs::canonicalize(tmp.path()).expect("canonicalize");
        assert_eq!(
            fs::read_to_string(&captured_meta).expect("read meta"),
            format!("arg-ok:{}", canonical.display())
        );

        // 3. Early-exiting child ignoring large stdin treats broken pipe as benign.
        let early_script = tmp.path().join("early-exit");
        crate::test_common::write_executable(&early_script, "#!/bin/sh\nexit 0\n");
        let large_payload: Vec<u8> = (0..(512 * 1024)).map(|i| (i % 251) as u8).collect();
        let (outcome, write_err) =
            run_piped_stdin_interactive(&early_script, &[], tmp.path(), &large_payload);
        assert_eq!(outcome, InteractiveOutcome::Exited(0));
        assert!(write_err.is_none());
    }

    #[test]
    fn resolve_executable_path_skips_empty_and_relative_path_entries() {
        let work_dir = tempfile::TempDir::new().expect("work_dir");
        let rel_bin = work_dir.path().join("bin");
        fs::create_dir(&rel_bin).expect("create rel bin");
        let abs_bin = tempfile::TempDir::new().expect("abs_bin");

        crate::test_common::write_executable(
            &work_dir.path().join("tool"),
            "#!/bin/sh\nprintf 'work-root'\n",
        );
        crate::test_common::write_executable(
            &rel_bin.join("tool"),
            "#!/bin/sh\nprintf 'work-rel-bin'\n",
        );
        crate::test_common::write_executable(
            &abs_bin.path().join("tool"),
            "#!/bin/sh\nprintf 'abs-bin'\n",
        );

        let non_exec = work_dir.path().join("nonexec");
        fs::write(&non_exec, "#!/bin/sh\n").expect("write nonexec");
        fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o644)).expect("chmod 644");

        // Empty and relative PATH entries never resolve executables from dir.
        for path_val in ["", ":", "::", ".", "./bin", "bin", ":.:./bin:bin:"] {
            let path_os = OsString::from(path_val);
            let err = resolve_executable_path("tool", Some(&path_os))
                .expect_err("empty/relative PATH must not resolve");
            assert_eq!(
                err.kind(),
                io::ErrorKind::NotFound,
                "PATH={path_val:?} should return NotFound, got {err:?}"
            );

            let env = vec![("PATH".to_string(), path_val.to_string())];
            let res = run_captured(
                &["tool".to_string()],
                Some(work_dir.path()),
                Some(&env),
                None,
                false,
            );
            assert_eq!(
                res.code, 127,
                "PATH={path_val:?} must not execute local binary from dir"
            );
            assert!(
                res.stdout.is_empty(),
                "PATH={path_val:?} unexpectedly executed: {:?}",
                String::from_utf8_lossy(&res.stdout)
            );
        }

        // Empty/relative entries must also not trigger EACCES for non-executable files in dir.
        let nonexec_path = OsString::from(":.:");
        let err = resolve_executable_path("nonexec", Some(&nonexec_path))
            .expect_err("nonexec in relative PATH must be skipped");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);

        // Leading, trailing, empty, and relative segments before an absolute PATH entry are skipped
        // so the absolute entry wins.
        let abs_dir = abs_bin.path().to_string_lossy();
        for path_val in [
            format!(":{abs_dir}"),
            format!("{abs_dir}:"),
            format!(":.:./bin:bin:{abs_dir}:"),
            format!("/nonexistent-dir-tasks-415::{abs_dir}"),
        ] {
            let path_os = OsString::from(&path_val);
            let resolved = resolve_executable_path("tool", Some(&path_os))
                .unwrap_or_else(|e| panic!("PATH={path_val:?} should resolve abs tool: {e}"));
            assert_eq!(resolved, abs_bin.path().join("tool"));

            let env = vec![("PATH".to_string(), path_val.clone())];
            let res = run_captured(
                &["tool".to_string()],
                Some(work_dir.path()),
                Some(&env),
                None,
                false,
            );
            assert_eq!(res.code, 0, "PATH={path_val:?} err={:?}", res.err);
            assert_eq!(
                String::from_utf8_lossy(&res.stdout),
                "abs-bin",
                "PATH={path_val:?} must execute absolute PATH binary, not dir-local binary"
            );
        }

        // Explicit slash-containing relative executable paths continue to work via the fast path.
        for (prog, expected) in [("./tool", "work-root"), ("bin/tool", "work-rel-bin")] {
            assert_eq!(
                resolve_executable_path(prog, None).expect("explicit relative path"),
                PathBuf::from(prog)
            );
            let empty_env = vec![("PATH".to_string(), String::new())];
            let res = run_captured(
                &[prog.to_string()],
                Some(work_dir.path()),
                Some(&empty_env),
                None,
                false,
            );
            assert_eq!(res.code, 0, "prog={prog:?} err={:?}", res.err);
            assert_eq!(String::from_utf8_lossy(&res.stdout), expected);
        }
    }
}
