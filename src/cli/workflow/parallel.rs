use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

use crate::discovery::{DiscoveryEnv, OpenHooks, OpenedRepository, open_fail_closed};
use crate::process::signal_name;
use crate::safe_fs::open_regular_truncate;
use crate::state::{ensure_state_dir, repo_state_dir};
use crate::store::{BRANCH as STORE_BRANCH, TaskStore, format_id, resolve_task_destination};
use crate::sys;
use crate::terminal::{self, Presentation, ProgramStatus};
use crate::transactions::{SignatureEnv, branch_signatures};

use super::detached::{DetachedStartError, start_detached_worker};
use super::launch::{LaunchEnv, LaunchOptions};
use super::paths::PathFormatter;
use super::sessions::{PiSessionDirs, read_task_session};
use super::watch::{StatusWriter, WatchError, WatchSignalGuard, WatchWaitEvent, run_watch_engine};

pub const PARALLEL_TERMINATE_GRACE: Duration = Duration::from_secs(5);

pub fn run_log_path(state_dir: &Path, number: usize) -> PathBuf {
    state_dir.join(format!("run-{number}.log"))
}

pub(crate) fn find_executable_in_path(
    name: &str,
    path_env: Option<&OsStr>,
    _cwd: &Path,
) -> Option<PathBuf> {
    let path_env = path_env?;
    for dir in std::env::split_paths(path_env) {
        if dir.as_os_str().is_empty() || !dir.is_absolute() {
            continue;
        }
        let candidate = dir.join(name);
        if let Ok(meta) = fs::metadata(&candidate) {
            if meta.is_file()
                && (meta.permissions().mode() & 0o111 != 0)
                && sys::is_executable_access(&candidate)
            {
                return Some(candidate);
            }
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParallelError {
    Interrupted(i32),
    Exit { code: i32, message: String },
}

pub type ParallelWorkerCmdBuilder<'a> = &'a dyn Fn(usize, &Path) -> Result<Command, String>;

/// Configuration for `launch_parallel_runs_with_stdout_status`.
pub struct ParallelRunOptions<'a> {
    pub model: Option<&'a str>,
    pub prompt: Option<&'a str>,
    pub no_merge: bool,
    pub pi_dirs: PiSessionDirs<'a>,
    /// Interactive terminal watch view enabled (stdin & stdout are TTY and TERM != "dumb").
    pub interactive_watch: bool,
    /// Output presentation (based on stdout TTY / NO_COLOR / TERM / columns).
    pub presentation: Presentation,
    /// Grace period after forwarding SIGINT/SIGTERM to worker process groups before SIGKILL.
    pub terminate_grace: Duration,
    /// Install process-wide SIGINT/SIGTERM/SIGWINCH handlers (true in production CLI).
    pub install_signals: bool,
    /// Optional override building each worker's `Command` (before stdio redirection to
    /// `run-<N>.log` and `setsid()`). When `None`, spawns `<current_exe> run <N> ...`.
    pub build_worker_cmd: Option<ParallelWorkerCmdBuilder<'a>>,
    /// Check that `pi` is present on `PATH` before spawning workers.
    pub check_pi_on_path: bool,
}

impl Default for ParallelRunOptions<'_> {
    fn default() -> Self {
        Self {
            model: None,
            prompt: None,
            no_merge: false,
            pi_dirs: PiSessionDirs::default(),
            interactive_watch: false,
            presentation: Presentation::default(),
            terminate_grace: PARALLEL_TERMINATE_GRACE,
            install_signals: true,
            build_worker_cmd: None,
            check_pi_on_path: true,
        }
    }
}

struct WorkerState {
    /// Set under `state` after `waitid(P_PID, pid, ..., WEXITED | WNOWAIT)`
    /// returns and strictly before `child.wait()` reaps `pid`. Once `true`,
    /// `terminate` must never signal `-pgid`.
    exited: bool,
    /// Set under `state` once `child.wait()` has reaped `pid` and populated
    /// `exit_result`.
    reaped: bool,
    exit_result: Option<Result<(), (i32, String)>>,
}

struct ManagedWorker {
    pid: u32,
    log_path: PathBuf,
    state: Mutex<WorkerState>,
    cvar: Condvar,
}

impl ManagedWorker {
    fn new(pid: u32, log_path: PathBuf) -> Self {
        Self {
            pid,
            log_path,
            state: Mutex::new(WorkerState {
                exited: false,
                reaped: false,
                exit_result: None,
            }),
            cvar: Condvar::new(),
        }
    }

    fn terminate(&self, sig: i32, grace: Duration) {
        let forward_sig = if sig == libc::SIGINT || sig == libc::SIGTERM {
            sig
        } else {
            libc::SIGTERM
        };
        let pid = self.pid;
        let mut guard = self.state.lock().unwrap();
        if !guard.exited && pid > 1 {
            sys::signal_process_group(pid, forward_sig);
            let deadline = Instant::now() + grace;
            while !guard.exited {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let (g, _) = self.cvar.wait_timeout(guard, deadline - now).unwrap();
                guard = g;
            }
            if !guard.exited {
                // Kill the session leader before the rest of its process group
                // so a leader waiting on a background child cannot observe the
                // child dying from SIGKILL and exit 0 before SIGKILL reaches
                // the leader. `guard` prevents `spawn_worker_monitor` from
                // calling `child.wait()`, so `pid` stays unreaped across both
                // calls.
                sys::signal_pid(pid, libc::SIGKILL);
                sys::signal_process_group(pid, libc::SIGKILL);
            }
        }
        while !guard.reaped {
            guard = self.cvar.wait(guard).unwrap();
        }
    }

    fn take_result(&self) -> Result<(), (i32, String)> {
        let guard = self
            .state
            .lock()
            .map_err(|_| (1, "worker state mutex poisoned".to_string()))?;
        guard
            .exit_result
            .clone()
            .unwrap_or_else(|| Err((1, "worker did not report exit status".to_string())))
    }
}

fn terminate_all_workers(workers: &[Arc<ManagedWorker>], sig: i32, grace: Duration) {
    std::thread::scope(|s| {
        for worker in workers {
            s.spawn(move || {
                worker.terminate(sig, grace);
            });
        }
    });
}

fn spawn_worker_monitor(
    mut child: Child,
    worker: Arc<ManagedWorker>,
    remaining: Option<Arc<AtomicUsize>>,
    done_writer: Option<Arc<Mutex<Option<io::PipeWriter>>>>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let pid = child.id();
        // Wait for the worker to exit WITHOUT reaping it (`WNOWAIT`) so its
        // PID cannot be recycled while `ManagedWorker::terminate` may still
        // signal `-pgid`.
        sys::wait_child_nowait(pid);
        {
            let mut guard = worker.state.lock().unwrap();
            guard.exited = true;
            worker.cvar.notify_all();
        }
        let res = match child.wait() {
            Ok(st) if st.success() => Ok(()),
            Ok(st) => {
                let (code, msg) = if let Some(sig) = st.signal() {
                    (128 + sig, format!("terminated by signal {sig}"))
                } else {
                    let c = st.code().unwrap_or(1);
                    (c, format!("exit status {c}"))
                };
                Err((code, msg))
            }
            Err(e) => Err((1, format!("wait failed: {e}"))),
        };
        {
            let mut guard = worker.state.lock().unwrap();
            guard.exit_result = Some(res);
            guard.reaped = true;
            worker.cvar.notify_all();
        }
        if let Some(rem) = remaining {
            if rem.fetch_sub(1, Ordering::AcqRel) == 1 {
                if let Some(writer) = done_writer {
                    let _ = writer.lock().unwrap().take();
                }
            }
        }
    })
}

fn poll_done_fd(done_fd: BorrowedFd<'_>, dur: Option<Duration>) -> WatchWaitEvent {
    if sys::poll_fd_ready(done_fd, dur) {
        WatchWaitEvent::Done
    } else {
        WatchWaitEvent::Timeout
    }
}

pub(super) fn apply_worker_env(
    cmd: &mut Command,
    env: &DiscoveryEnv,
    sig_env: &SignatureEnv,
    pi_dirs: PiSessionDirs<'_>,
) {
    if let Some(ref home) = env.home {
        cmd.env("HOME", home);
    }
    if let Some(ref xdg) = env.xdg_config_home {
        cmd.env("XDG_CONFIG_HOME", xdg);
    }
    if env.git_config_nosystem {
        cmd.env("GIT_CONFIG_NOSYSTEM", "1");
    }
    if let Some(ref global) = env.git_config_global {
        cmd.env("GIT_CONFIG_GLOBAL", global);
    }
    if let Some(ref system) = env.git_config_system {
        cmd.env("GIT_CONFIG_SYSTEM", system);
    }
    if let Some(ref v) = sig_env.author_name {
        cmd.env("GIT_AUTHOR_NAME", v);
    }
    if let Some(ref v) = sig_env.author_email {
        cmd.env("GIT_AUTHOR_EMAIL", v);
    }
    if let Some(ref v) = sig_env.author_date {
        cmd.env("GIT_AUTHOR_DATE", v);
    }
    if let Some(ref v) = sig_env.committer_name {
        cmd.env("GIT_COMMITTER_NAME", v);
    }
    if let Some(ref v) = sig_env.committer_email {
        cmd.env("GIT_COMMITTER_EMAIL", v);
    }
    if let Some(ref v) = sig_env.committer_date {
        cmd.env("GIT_COMMITTER_DATE", v);
    }
    for (name, dir) in [
        ("PI_CODING_AGENT_DIR", pi_dirs.agent_dir),
        ("PI_CODING_AGENT_SESSION_DIR", pi_dirs.session_dir),
    ] {
        match dir {
            Some(dir) => cmd.env(name, dir),
            None => cmd.env_remove(name),
        };
    }
}

pub(super) fn prefix_task_error(id: &str, msg: &str) -> String {
    if msg.starts_with(id) {
        msg.to_owned()
    } else {
        format!("{id}: {msg}")
    }
}

#[derive(Debug, Default)]
struct FinalParallelTask {
    title: String,
    status: String,
    reason: String,
}

fn inspect_final_parallel_tasks(
    cwd: &Path,
    env: &DiscoveryEnv,
    state_dir: &Path,
    numbers: &[usize],
) -> HashMap<usize, FinalParallelTask> {
    let mut results: HashMap<usize, FinalParallelTask> = HashMap::with_capacity(numbers.len());
    if let Ok(opened) = open_fail_closed(cwd, env, &OpenHooks::default()) {
        if let Ok(store) = TaskStore::open(&opened, env) {
            for &n in numbers {
                if let Ok(task) = store.read_any(n) {
                    results.insert(
                        n,
                        FinalParallelTask {
                            title: task.title,
                            status: task.status,
                            reason: String::new(),
                        },
                    );
                }
            }
        }
    }
    for &n in numbers {
        if let Ok(Some(record)) = read_task_session(state_dir, n) {
            if !record.reason.is_empty() {
                results.entry(n).or_default().reason = record.reason;
            }
        }
    }
    results
}

pub(super) fn prevalidate_parallel_launch(
    cwd: &Path,
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    store: &TaskStore<'_>,
    numbers: &[usize],
    sig_env: &SignatureEnv,
    check_pi_on_path: bool,
) -> Result<(String, PathBuf, HashMap<usize, String>), String> {
    let _ = branch_signatures(opened, env, STORE_BRANCH, sig_env)?;
    let mut titles = HashMap::with_capacity(numbers.len());
    for &n in numbers {
        let task = store.read_working(n)?;
        let _ = resolve_task_destination(&task, &store.config)?;
        titles.insert(n, task.title);
    }
    if check_pi_on_path
        && find_executable_in_path("pi", std::env::var_os("PATH").as_deref(), cwd).is_none()
    {
        return Err("pi executable not found on PATH".to_string());
    }
    let state_dir = repo_state_dir(&opened.common_dir);
    ensure_state_dir(&state_dir)?;
    Ok((store.config.prefix.clone(), state_dir, titles))
}

enum SpawnOutcome {
    Started(Child, PathBuf, Option<String>),
    Failed(i32, String),
    Interrupted(i32),
}

enum WorkerSlot {
    Started(Arc<ManagedWorker>, Option<String>),
    StartFailed(i32, String),
}

struct StartedParallelBatch<'a> {
    numbers: &'a [usize],
    spawn_outcomes: Vec<SpawnOutcome>,
    started_count: usize,
    done_read_fd: io::PipeReader,
    done_write_fd: io::PipeWriter,
}

struct ParallelSummaryInput<'a> {
    prefix: &'a str,
    numbers: &'a [usize],
    titles: &'a HashMap<usize, String>,
    final_states: &'a HashMap<usize, FinalParallelTask>,
    slots: &'a [WorkerSlot],
    watch_err: Option<String>,
    paths: &'a PathFormatter,
    presentation: Presentation,
}

fn abort_started_outcomes(spawn_outcomes: Vec<SpawnOutcome>, sig: i32, terminate_grace: Duration) {
    let mut started_workers = Vec::new();
    let mut handles = Vec::new();
    for outcome in spawn_outcomes {
        if let SpawnOutcome::Started(child, lp, _) = outcome {
            let worker = Arc::new(ManagedWorker::new(child.id(), lp));
            handles.push(spawn_worker_monitor(child, Arc::clone(&worker), None, None));
            started_workers.push(worker);
        }
    }
    terminate_all_workers(&started_workers, sig, terminate_grace);
    for h in handles {
        let _ = h.join();
    }
}

fn spawn_parallel_workers(
    cwd: &Path,
    env: &DiscoveryEnv,
    state_dir: &Path,
    numbers: &[usize],
    sig_env: &SignatureEnv,
    opts: &ParallelRunOptions<'_>,
    signals: Option<&WatchSignalGuard>,
) -> (Vec<SpawnOutcome>, Option<i32>) {
    let mut spawn_outcomes: Vec<SpawnOutcome> = Vec::with_capacity(numbers.len());
    let mut interrupted_sig: Option<i32> = None;

    if let Some(builder) = opts.build_worker_cmd {
        for &n in numbers {
            if let Some(sig) = signals.and_then(WatchSignalGuard::pending_stop_signal) {
                interrupted_sig = Some(sig);
                break;
            }
            let log_path = run_log_path(state_dir, n);
            let outcome = (|| -> Result<(Child, PathBuf), String> {
                let log_out = open_regular_truncate(&log_path, 0o600)
                    .map_err(|e| format!("open run log {}: {e}", log_path.display()))?;
                let log_err = log_out
                    .try_clone()
                    .map_err(|e| format!("clone run log {}: {e}", log_path.display()))?;
                let mut cmd = builder(n, &log_path)?;
                cmd.stdin(Stdio::null())
                    .stdout(Stdio::from(log_out))
                    .stderr(Stdio::from(log_err));
                sys::configure_new_session(&mut cmd);
                let child = cmd
                    .spawn()
                    .map_err(|e| format!("spawn parallel worker for task {n}: {e}"))?;
                Ok((child, log_path))
            })();
            match outcome {
                Ok((child, lp)) => spawn_outcomes.push(SpawnOutcome::Started(child, lp, None)),
                Err(e) => spawn_outcomes.push(SpawnOutcome::Failed(1, e)),
            }
        }
    } else {
        // Production path: spawn each worker concurrently via `__run-detached`
        // with readiness-pipe handoff, so `run-<N>.log` is never
        // opened/truncated before task lock acquisition.
        let launch_env = LaunchEnv { cwd, env, sig_env };
        let launch_opts = LaunchOptions {
            model: opts.model,
            prompt: opts.prompt,
            no_merge: opts.no_merge,
            pi_dirs: opts.pi_dirs,
            ..LaunchOptions::default()
        };
        std::thread::scope(|scope| {
            let handles: Vec<_> = numbers
                .iter()
                .map(|&n| {
                    scope.spawn(move || {
                        match start_detached_worker(launch_env, &[n], &launch_opts, false, signals)
                        {
                            Ok((launch, Some(child))) => {
                                let lp = if launch.log.is_empty() {
                                    run_log_path(state_dir, n)
                                } else {
                                    PathBuf::from(&launch.log)
                                };
                                let title = (!launch.title.is_empty()).then_some(launch.title);
                                SpawnOutcome::Started(child, lp, title)
                            }
                            Ok((_, None)) => SpawnOutcome::Failed(
                                1,
                                format!("parallel worker for task {n} detached unexpectedly"),
                            ),
                            Err(DetachedStartError::Interrupted(sig)) => {
                                SpawnOutcome::Interrupted(sig)
                            }
                            Err(DetachedStartError::Failed { code, message }) => {
                                SpawnOutcome::Failed(code, message)
                            }
                        }
                    })
                })
                .collect();
            for h in handles {
                spawn_outcomes.push(h.join().unwrap_or_else(|_| {
                    SpawnOutcome::Failed(1, "parallel worker startup thread panicked".to_string())
                }));
            }
        });
        for outcome in &spawn_outcomes {
            if let SpawnOutcome::Interrupted(sig) = outcome {
                interrupted_sig = Some(*sig);
                break;
            }
        }
    }

    if interrupted_sig.is_none() {
        interrupted_sig = signals.and_then(WatchSignalGuard::pending_stop_signal);
    }

    (spawn_outcomes, interrupted_sig)
}

fn wait_for_parallel_workers(
    cwd: &Path,
    env: &DiscoveryEnv,
    batch: StartedParallelBatch<'_>,
    opts: &ParallelRunOptions<'_>,
    signals: Option<&WatchSignalGuard>,
    out: &mut dyn Write,
) -> Result<(Vec<WorkerSlot>, Option<String>), i32> {
    let StartedParallelBatch {
        numbers,
        spawn_outcomes,
        started_count,
        done_read_fd,
        done_write_fd,
    } = batch;

    let remaining = Arc::new(AtomicUsize::new(started_count));
    let done_writer = Arc::new(Mutex::new(Some(done_write_fd)));
    let mut slots: Vec<WorkerSlot> = Vec::with_capacity(numbers.len());
    let mut started_workers: Vec<Arc<ManagedWorker>> = Vec::with_capacity(started_count);
    let mut monitor_handles: Vec<std::thread::JoinHandle<()>> = Vec::with_capacity(started_count);
    let mut launched_scope: HashSet<usize> = HashSet::with_capacity(started_count);

    for (i, outcome) in spawn_outcomes.into_iter().enumerate() {
        match outcome {
            SpawnOutcome::Started(child, lp, launch_title) => {
                let worker = Arc::new(ManagedWorker::new(child.id(), lp));
                monitor_handles.push(spawn_worker_monitor(
                    child,
                    Arc::clone(&worker),
                    Some(Arc::clone(&remaining)),
                    Some(Arc::clone(&done_writer)),
                ));
                started_workers.push(Arc::clone(&worker));
                launched_scope.insert(numbers[i]);
                slots.push(WorkerSlot::Started(worker, launch_title));
            }
            SpawnOutcome::Failed(code, msg) => {
                slots.push(WorkerSlot::StartFailed(code, msg));
            }
            SpawnOutcome::Interrupted(sig) => {
                slots.push(WorkerSlot::StartFailed(
                    128 + sig,
                    format!("interrupted by {}", signal_name(sig)),
                ));
            }
        }
    }
    drop(done_writer);

    let mut watch_err: Option<String> = None;
    let mut interrupted_sig: Option<i32> = None;

    if opts.interactive_watch && remaining.load(Ordering::Acquire) > 0 {
        let cols_fallback = opts.presentation.columns;
        let done_fd = done_read_fd.as_fd();
        match run_watch_engine(
            cwd,
            env,
            out,
            opts.presentation,
            StatusWriter::None,
            Some(launched_scope),
            SystemTime::now,
            || {
                let cols = terminal::columns_fd(io::stdout().as_fd());
                if cols > 0 { cols } else { cols_fallback }
            },
            |dur| match signals {
                Some(guard) => guard.wait_with_done(Some(dur), Some(done_fd)),
                None => poll_done_fd(done_fd, Some(dur)),
            },
        ) {
            Ok(()) => {}
            Err(WatchError::Interrupted(sig)) => {
                interrupted_sig = Some(sig);
            }
            Err(WatchError::Message(e)) => {
                watch_err = Some(e);
            }
        }
    }

    // Always wait until every worker exits or a stop signal arrives, even if
    // non-interactive or if watch exited early due to BrokenPipe / error.
    if interrupted_sig.is_none() && remaining.load(Ordering::Acquire) > 0 {
        let done_fd = done_read_fd.as_fd();
        loop {
            let ev = match signals {
                Some(guard) => guard.wait_with_done(None, Some(done_fd)),
                None => poll_done_fd(done_fd, None),
            };
            match ev {
                WatchWaitEvent::Done => break,
                WatchWaitEvent::Interrupted(sig) => {
                    interrupted_sig = Some(sig);
                    break;
                }
                WatchWaitEvent::Resized | WatchWaitEvent::Timeout => {
                    if remaining.load(Ordering::Acquire) == 0 {
                        break;
                    }
                }
            }
        }
    }

    if interrupted_sig.is_none() {
        interrupted_sig = signals.and_then(WatchSignalGuard::pending_stop_signal);
    }

    if let Some(sig) = interrupted_sig {
        terminate_all_workers(&started_workers, sig, opts.terminate_grace);
        for h in monitor_handles {
            let _ = h.join();
        }
        return Err(sig);
    }

    for h in monitor_handles {
        let _ = h.join();
    }

    Ok((slots, watch_err))
}

fn render_parallel_summary(
    input: ParallelSummaryInput<'_>,
    out: &mut dyn Write,
) -> Result<(), ParallelError> {
    let ParallelSummaryInput {
        prefix,
        numbers,
        titles,
        final_states,
        slots,
        watch_err,
        paths,
        presentation: p,
    } = input;
    let mut batch_errs: Vec<String> = Vec::new();
    let mut first_exit_code: Option<i32> = None;

    if let Some(e) = watch_err {
        batch_errs.push(e);
    }

    for (i, &n) in numbers.iter().enumerate() {
        let id = format_id(prefix, n);
        let final_entry = final_states.get(&n);
        let launch_title = match &slots[i] {
            WorkerSlot::Started(_, t) => t.as_deref(),
            WorkerSlot::StartFailed(_, _) => None,
        };
        let title = launch_title
            .or_else(|| {
                final_entry
                    .filter(|f| !f.title.is_empty())
                    .map(|f| f.title.as_str())
            })
            .or_else(|| titles.get(&n).map(String::as_str))
            .unwrap_or("");
        let final_status = final_entry.map(|f| f.status.as_str()).unwrap_or("");
        let final_reason = final_entry.map(|f| f.reason.as_str()).unwrap_or("");

        match &slots[i] {
            WorkerSlot::StartFailed(code, err_msg) => {
                if first_exit_code.is_none() && *code != 0 {
                    first_exit_code = Some(*code);
                }
                let _ = writeln!(
                    out,
                    "{}  {}  {}",
                    p.paint(&id, "4"),
                    p.paint("failed", "31"),
                    p.paint(title, "3"),
                );
                let _ = writeln!(out, "  {}", p.text(err_msg));
                batch_errs.push(prefix_task_error(&id, err_msg));
            }
            WorkerSlot::Started(worker, _) => {
                let wait_res = worker.take_result();
                let log_str = paths.format_path(&worker.log_path);
                if wait_res.is_err() || final_status == "blocked" {
                    let (display_status, outcome_word) = if final_status == "blocked" {
                        (p.status("blocked"), "blocked")
                    } else {
                        (p.paint("failed", "31"), "failed")
                    };
                    let _ = writeln!(
                        out,
                        "{}  {}  {}",
                        p.paint(&id, "4"),
                        display_status,
                        p.paint(title, "3"),
                    );
                    if !log_str.is_empty() {
                        let _ = writeln!(out, "  Log: {}", p.inline(&log_str));
                    }
                    if !final_reason.is_empty() {
                        for (idx, line) in p.text(final_reason).split('\n').enumerate() {
                            if idx == 0 {
                                let _ = writeln!(out, "  {line}");
                            } else {
                                let _ = writeln!(out, "{line}");
                            }
                        }
                    }
                    match wait_res {
                        Err((code, msg)) => {
                            if first_exit_code.is_none() && code != 0 {
                                first_exit_code = Some(code);
                            }
                            if !log_str.is_empty() {
                                batch_errs
                                    .push(format!("{id} {outcome_word} (log: {log_str}): {msg}"));
                            } else {
                                batch_errs.push(format!("{id} {outcome_word}: {msg}"));
                            }
                        }
                        Ok(()) => {
                            if !log_str.is_empty() {
                                batch_errs.push(format!("{id} needs attention (log: {log_str})"));
                            } else {
                                batch_errs.push(format!("{id} needs attention"));
                            }
                        }
                    }
                } else {
                    let display_status = match final_status {
                        "merged" | "done" | "closed" => final_status,
                        _ => "done",
                    };
                    let _ = writeln!(
                        out,
                        "{}  {}  {}",
                        p.paint(&id, "4"),
                        p.status(display_status),
                        p.paint(title, "3"),
                    );
                }
            }
        }
    }
    let _ = out.flush();

    if batch_errs.is_empty() {
        Ok(())
    } else {
        Err(ParallelError::Exit {
            code: first_exit_code.unwrap_or(1),
            message: batch_errs.join("\n"),
        })
    }
}

/// Run multiple task numbers concurrently in isolated worker processes with
/// stdout/stderr redirected to per-task `run-<N>.log` files under
/// `<common_dir>/tasks/`, emitting OSC 7501 status updates directly to `out`
/// (`ctx.stdout`).
///
/// Waits directly on `child.wait()` (never blocking on pipe EOF if a detached
/// grandchild inherits stdout/stderr), presents a scoped live watch view on an
/// interactive terminal, forwards `SIGINT`/`SIGTERM` to worker process groups
/// with a grace period before `SIGKILL`, and prints a concise per-task summary.
#[expect(
    clippy::too_many_arguments,
    reason = "public parallel launch entry point taking explicit repo, store, signature, options, and output sinks"
)]
pub fn launch_parallel_runs_with_stdout_status(
    cwd: &Path,
    env: &DiscoveryEnv,
    opened: &OpenedRepository,
    store: &TaskStore<'_>,
    numbers: &[usize],
    sig_env: &SignatureEnv,
    opts: ParallelRunOptions<'_>,
    out: &mut dyn Write,
    prog_status: Option<&mut ProgramStatus>,
) -> Result<(), ParallelError> {
    let mut status_writer = match prog_status {
        Some(ps) => StatusWriter::SameAsOut(ps),
        None => StatusWriter::None,
    };
    let (prefix, state_dir, titles) = prevalidate_parallel_launch(
        cwd,
        opened,
        env,
        store,
        numbers,
        sig_env,
        opts.check_pi_on_path,
    )
    .map_err(|message| ParallelError::Exit { code: 1, message })?;

    let signals = if opts.install_signals {
        Some(
            WatchSignalGuard::install()
                .map_err(|message| ParallelError::Exit { code: 1, message })?,
        )
    } else {
        None
    };

    status_writer.working(out);

    let (spawn_outcomes, interrupted_sig) = spawn_parallel_workers(
        cwd,
        env,
        &state_dir,
        numbers,
        sig_env,
        &opts,
        signals.as_ref(),
    );

    // If cancelled during startup, terminate any already-started workers and exit cleanly.
    if let Some(sig) = interrupted_sig {
        abort_started_outcomes(spawn_outcomes, sig, opts.terminate_grace);
        status_writer.finish(out, false, true);
        return Err(ParallelError::Interrupted(sig));
    }

    let started_count = spawn_outcomes
        .iter()
        .filter(|o| matches!(o, SpawnOutcome::Started(_, _, _)))
        .count();

    if started_count == 0 {
        let mut errs = Vec::new();
        let mut first_code: Option<i32> = None;
        for (i, outcome) in spawn_outcomes.into_iter().enumerate() {
            if let SpawnOutcome::Failed(code, msg) = outcome {
                if first_code.is_none() && code != 0 {
                    first_code = Some(code);
                }
                errs.push(prefix_task_error(&format_id(&prefix, numbers[i]), &msg));
            }
        }
        status_writer.finish(out, false, false);
        return Err(ParallelError::Exit {
            code: first_code.unwrap_or(1),
            message: errs.join("\n"),
        });
    }

    let (done_read_fd, done_write_fd) = match io::pipe() {
        Ok(pair) => pair,
        Err(e) => {
            abort_started_outcomes(spawn_outcomes, libc::SIGTERM, opts.terminate_grace);
            status_writer.finish(out, false, false);
            return Err(ParallelError::Exit {
                code: 1,
                message: format!("create parallel completion pipe: {e}"),
            });
        }
    };

    let (slots, watch_err) = match wait_for_parallel_workers(
        cwd,
        env,
        StartedParallelBatch {
            numbers,
            spawn_outcomes,
            started_count,
            done_read_fd,
            done_write_fd,
        },
        &opts,
        signals.as_ref(),
        out,
    ) {
        Ok(res) => res,
        Err(sig) => {
            status_writer.finish(out, false, true);
            return Err(ParallelError::Interrupted(sig));
        }
    };

    let final_states = inspect_final_parallel_tasks(cwd, env, &state_dir, numbers);
    let paths = PathFormatter::for_env(cwd, env);
    let summary_res = render_parallel_summary(
        ParallelSummaryInput {
            prefix: &prefix,
            numbers,
            titles: &titles,
            final_states: &final_states,
            slots: &slots,
            watch_err,
            paths: &paths,
            presentation: opts.presentation,
        },
        out,
    );

    match summary_res {
        Ok(()) => {
            status_writer.finish(out, true, false);
            Ok(())
        }
        Err(err) => {
            status_writer.finish(out, false, false);
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_common::{ProcessGroupGuard, read_pid_file, wait_until};
    use tempfile::TempDir;

    #[test]
    fn managed_worker_terminate_forwards_signal_and_escalates_to_sigkill_on_pgroup() {
        let tmp = TempDir::new().unwrap();
        let mut guard = ProcessGroupGuard::new();

        // 1. Graceful exit on SIGTERM without waiting for the full grace period.
        let ready1 = tmp.path().join("ready1");
        let got_term = tmp.path().join("got-term");
        let mut cmd1 = Command::new("/bin/sh");
        cmd1.args([
            "-c",
            &format!(
                "trap 'echo term > {:?}; exit 0' TERM; echo ready > {:?}; while :; do sleep 0.05; done",
                got_term, ready1
            ),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        sys::configure_new_session(&mut cmd1);
        let child1 = cmd1.spawn().unwrap();
        guard.push(child1.id() as libc::pid_t);
        let w1 = Arc::new(ManagedWorker::new(
            child1.id(),
            tmp.path().join("run-1.log"),
        ));
        let h1 = spawn_worker_monitor(child1, Arc::clone(&w1), None, None);
        wait_until(Duration::from_secs(5), "worker 1 to signal ready", || {
            ready1.exists()
        });
        let start = Instant::now();
        w1.terminate(libc::SIGTERM, Duration::from_secs(5));
        let elapsed = start.elapsed();
        h1.join().unwrap();
        assert!(
            elapsed < Duration::from_secs(3),
            "graceful worker took too long to terminate: {elapsed:?}"
        );
        assert!(
            got_term.exists(),
            "worker 1 should have received forwarded SIGTERM"
        );

        // 2. Worker trapping/ignoring SIGTERM with a child in its process group:
        // must escalate to SIGKILL after grace period and kill the whole process group.
        let ready2 = tmp.path().join("ready2");
        let child_pid_file = tmp.path().join("child.pid");
        let child_pid_tmp = tmp.path().join("child.pid.tmp");
        let mut cmd2 = Command::new("/bin/sh");
        cmd2.args([
            "-c",
            &format!(
                "trap '' TERM; sleep 60 </dev/null >/dev/null 2>&1 & printf '%s\\n' \"$!\" > {tmp:?} && mv {tmp:?} {pid:?}; echo ready > {ready:?}; while :; do wait; sleep 1; done",
                tmp = child_pid_tmp,
                pid = child_pid_file,
                ready = ready2,
            ),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        sys::configure_new_session(&mut cmd2);
        let child2 = cmd2.spawn().unwrap();
        guard.push(child2.id() as libc::pid_t);
        let w2 = Arc::new(ManagedWorker::new(
            child2.id(),
            tmp.path().join("run-2.log"),
        ));
        let h2 = spawn_worker_monitor(child2, Arc::clone(&w2), None, None);
        wait_until(Duration::from_secs(5), "worker 2 to signal ready", || {
            ready2.exists()
        });
        let grandchild_pid = read_pid_file(&child_pid_file);
        guard.push(grandchild_pid);
        let grace = Duration::from_millis(200);
        let start2 = Instant::now();
        w2.terminate(libc::SIGTERM, grace);
        let elapsed2 = start2.elapsed();
        h2.join().unwrap();
        assert!(
            elapsed2 >= Duration::from_millis(150) && elapsed2 < Duration::from_secs(3),
            "expected escalation around grace period ({grace:?}), took {elapsed2:?}"
        );
        assert_eq!(
            w2.take_result().unwrap_err().0,
            128 + libc::SIGKILL,
            "worker ignoring SIGTERM should be killed with SIGKILL"
        );
        // Verify grandchild in the worker process group is also dead.
        wait_until(
            Duration::from_secs(2),
            &format!("grandchild pid {grandchild_pid} to exit after process-group SIGKILL"),
            || !crate::test_common::pid_alive(grandchild_pid),
        );
    }

    #[test]
    fn managed_worker_terminate_never_signals_after_exited_before_reaped() {
        let tmp = TempDir::new().unwrap();
        let mut pg_guard = ProcessGroupGuard::new();
        let mut cmd = Command::new("/bin/sleep");
        cmd.arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        sys::configure_new_session(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let pid = child.id() as libc::pid_t;
        pg_guard.push(pid);
        let worker = Arc::new(ManagedWorker::new(child.id(), tmp.path().join("run.log")));

        // Simulate the window after `wait_child_nowait` sets `exited = true`
        // and before `child.wait()` completes and sets `reaped = true`.
        {
            let mut guard = worker.state.lock().unwrap();
            guard.exited = true;
        }
        let w_reaper = Arc::clone(&worker);
        let reaper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            let mut guard = w_reaper.state.lock().unwrap();
            guard.reaped = true;
            w_reaper.cvar.notify_all();
        });

        // Grace period (10ms) is shorter than the reap delay (40ms): if
        // `terminate` did not respect `exited`, it would send SIGTERM and
        // escalate to SIGKILL.
        let start = Instant::now();
        worker.terminate(libc::SIGTERM, Duration::from_millis(10));
        let elapsed = start.elapsed();
        reaper.join().unwrap();

        assert!(
            elapsed >= Duration::from_millis(25),
            "terminate should wait until reaped == true, returned after {elapsed:?}"
        );
        let still_alive = crate::test_common::pid_alive(pid);
        assert!(
            child.try_wait().unwrap().is_none() && still_alive,
            "terminate must not signal process group once exited is true"
        );

        // Clean up the live test child.
        let _ = crate::test_common::kill_process_group(pid, libc::SIGKILL);
        let _ = child.wait();
    }

    #[test]
    fn managed_worker_terminate_races_cleanly_with_fast_exiting_workers() {
        let tmp = TempDir::new().unwrap();
        for i in 0..8 {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", "exit 0"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            sys::configure_new_session(&mut cmd);
            let child = cmd.spawn().unwrap();
            let worker = Arc::new(ManagedWorker::new(
                child.id(),
                tmp.path().join(format!("run-{i}.log")),
            ));
            let handle = spawn_worker_monitor(child, Arc::clone(&worker), None, None);
            worker.terminate(libc::SIGTERM, Duration::from_millis(50));
            handle.join().unwrap();
            {
                let guard = worker.state.lock().unwrap();
                assert!(guard.exited && guard.reaped);
            }
            match worker.take_result() {
                Ok(()) => {}
                Err((code, _)) => {
                    assert!(
                        code == 128 + libc::SIGTERM || code == 128 + libc::SIGKILL,
                        "unexpected worker exit code {code} on iteration {i}"
                    );
                }
            }
        }
    }

    #[test]
    fn find_executable_in_path_skips_inaccessible_executable_bits() {
        if crate::test_common::skip_if_root(
            "find_executable_in_path_skips_inaccessible_executable_bits",
        ) {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let dir_masked = tmp.path().join("bin-masked");
        let dir_valid = tmp.path().join("bin-valid");
        fs::create_dir(&dir_masked).unwrap();
        fs::create_dir(&dir_valid).unwrap();

        // A regular file with mode 0o601 has `mode & 0o111 != 0` (other execute bit),
        // yet for the non-root owner `access(X_OK)` fails with EACCES.
        let masked_pi = dir_masked.join("pi");
        fs::write(&masked_pi, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&masked_pi, fs::Permissions::from_mode(0o601)).unwrap();

        let valid_pi = dir_valid.join("pi");
        crate::test_common::write_executable(&valid_pi, "#!/bin/sh\nexit 0\n");

        let path_both = std::env::join_paths([&dir_masked, &dir_valid]).unwrap();
        let path_masked_only = std::env::join_paths([&dir_masked]).unwrap();

        assert_eq!(
            find_executable_in_path("pi", Some(&path_both), tmp.path()),
            Some(valid_pi),
            "inaccessible 0o601 file earlier in PATH must not mask valid executable later in PATH"
        );
        assert_eq!(
            find_executable_in_path("pi", Some(&path_masked_only), tmp.path()),
            None,
            "inaccessible 0o601 file must not be treated as executable"
        );
    }

    #[test]
    fn apply_worker_env_forwards_and_scrubs_pi_directories() {
        let env = DiscoveryEnv::default();
        let sig_env = SignatureEnv::default();
        let agent_dir = Path::new("/custom/pi-agent");
        let session_dir = Path::new("/custom/pi-sessions");
        for (dirs, expected_agent, expected_session) in [
            (
                PiSessionDirs {
                    agent_dir: Some(agent_dir),
                    session_dir: Some(session_dir),
                },
                Some(agent_dir.as_os_str()),
                Some(session_dir.as_os_str()),
            ),
            (PiSessionDirs::default(), None, None),
        ] {
            let mut cmd = Command::new("/bin/true");
            cmd.env("PI_CODING_AGENT_DIR", "/poison/agent");
            cmd.env("PI_CODING_AGENT_SESSION_DIR", "/poison/session");
            apply_worker_env(&mut cmd, &env, &sig_env, dirs);
            let envs: HashMap<&OsStr, Option<&OsStr>> = cmd.get_envs().collect();
            assert_eq!(
                envs.get(OsStr::new("PI_CODING_AGENT_DIR")),
                Some(&expected_agent)
            );
            assert_eq!(
                envs.get(OsStr::new("PI_CODING_AGENT_SESSION_DIR")),
                Some(&expected_session)
            );
        }
    }
}
