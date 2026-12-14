#![deny(unsafe_code)]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{Cursor, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

pub use crate::common::{
    PermissionsGuard, read_pid_file, skip_if_root, wait_until, write_executable,
};
use crate::common::{
    PtyOptions, PtySize, open_pty, pty_stdio_all, send_signal, set_nonblocking,
    with_isolated_git_home,
};
use tasks::cli::workflow::{
    ParallelError, ParallelRunOptions, StatusReport, WatchStateCollector, WorkflowError,
    build_status_report_with_errors, find_checkout, launch_parallel_runs_with_stdout_status,
    merge_task_with_presentation_and_cwd, read_task_session, run_cleanup,
};
use tasks::cli::{CliContext, run_cli};
use tasks::discovery::{DiscoveryEnv, OpenHooks, OpenedRepository, open_fail_closed};
use tasks::inspect::{ExpectedWorktreePaths, HeadInfo, remove_worktree_with_cwd};
use tasks::process::signal_name;
use tasks::state::repo_state_dir;
use tasks::store::{TaskStore, with_status};
use tasks::terminal::{Presentation, ProgramStatus};
use tasks::transactions::SignatureEnv;
use tempfile::TempDir;

pub const TASKS_BIN: &str = env!("CARGO_BIN_EXE_tasks");

const SCRUBBED_ENV_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_SYSTEM",
    "GIT_CEILING_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_AUTHOR_DATE",
    "GIT_COMMITTER_DATE",
    "GIT_TEMPLATE_DIR",
    "GIT_NAMESPACE",
    "GIT_GRAFT_FILE",
    "GIT_REPLACE_REF_BASE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_DEFAULT_HASH",
    "GIT_DEFAULT_REF_FORMAT",
    "VISUAL",
    "EDITOR",
    "TMUX",
    "NO_COLOR",
    "TASKS_TERMINAL_STATUS",
    "PI_CODING_AGENT_DIR",
    "PI_CODING_AGENT_SESSION_DIR",
];

/// Apply canonical ADR-0011 host-environment isolation to a subprocess command.
///
/// Unconditionally sets `HOME`, `XDG_CONFIG_HOME`, `GIT_CONFIG_NOSYSTEM=1`,
/// `GIT_CONFIG_GLOBAL=/dev/null`, `GIT_ATTR_NOSYSTEM=1`, and default test Git
/// author/committer identities, and strips host Git/terminal/launcher variables
/// before any test-specific overrides are applied.
fn scrub_isolated_env(cmd: &mut Command, home: &Path) {
    cmd.env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.invalid")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.invalid");
    for var in SCRUBBED_ENV_VARS {
        cmd.env_remove(var);
    }
}

/// Build an arbitrary command (such as `sh` or `bash` wrappers invoking
/// `tasks`) with canonical host-environment isolation.
pub fn isolated_cmd(program: impl AsRef<OsStr>, cwd: &Path, home: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.current_dir(cwd);
    scrub_isolated_env(&mut cmd, home);
    cmd
}

/// Build an isolated `git` command in `dir` using `home` for `HOME`/`XDG_CONFIG_HOME`.
pub fn git_cmd(dir: &Path, home: &Path) -> Command {
    isolated_cmd("git", dir, home)
}

/// Build an isolated `tasks` binary command in `cwd` using `home` for
/// `HOME`/`XDG_CONFIG_HOME`.
pub fn tasks_cmd(cwd: &Path, home: &Path) -> Command {
    isolated_cmd(TASKS_BIN, cwd, home)
}

/// Poll `child.try_wait()` until `child` exits, or kill, reap, and panic after
/// `timeout`.
pub fn wait_child_exit(child: &mut Child, timeout: Duration, desc: &str) -> ExitStatus {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("timed out after {timeout:?} waiting for {desc}");
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("try_wait failed while waiting for {desc}: {e}");
            }
        }
    }
}

/// RAII guard owning a spawned [`Child`] that gracefully terminates (`SIGTERM`)
/// and reaps the child (escalating to `SIGKILL` if it does not exit within a
/// grace window) if dropped without being waited on.
///
/// Sending `SIGTERM` first lets supervisor processes such as
/// `tasks run --parallel` terminate and reap their own `setsid()` worker
/// process groups before held locks or `TempDir` fixtures are dropped.
pub struct ChildGuard {
    child: Option<Child>,
    term_grace: Duration,
}

impl ChildGuard {
    pub fn new(child: Child) -> Self {
        Self {
            child: Some(child),
            term_grace: Duration::from_secs(7),
        }
    }

    #[cfg(test)]
    fn with_grace(child: Child, term_grace: Duration) -> Self {
        Self {
            child: Some(child),
            term_grace,
        }
    }

    pub fn pid(&self) -> libc::pid_t {
        self.child
            .as_ref()
            .expect("ChildGuard child already consumed")
            .id() as libc::pid_t
    }

    pub fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        self.child
            .as_mut()
            .expect("ChildGuard child already consumed")
            .try_wait()
    }

    pub fn wait(mut self) -> std::io::Result<ExitStatus> {
        self.child
            .take()
            .expect("ChildGuard child already consumed")
            .wait()
    }

    pub fn wait_with_output(mut self) -> std::io::Result<Output> {
        self.child
            .take()
            .expect("ChildGuard child already consumed")
            .wait_with_output()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        drop(child.stdin.take());
        drop(child.stdout.take());
        drop(child.stderr.take());
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        let _ = send_signal(child.id() as libc::pid_t, libc::SIGTERM);
        let deadline = Instant::now() + self.term_grace;
        loop {
            match child.try_wait() {
                Ok(Some(_)) | Err(_) => return,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        break;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Run the `tasks` binary with null stdin and piped stdout/stderr, returning
/// `(exit_code, stdout, stderr)`.
pub fn run_tasks_piped(
    cwd: &Path,
    home: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> (i32, String, String) {
    let mut cmd = tasks_cmd(cwd, home);
    cmd.args(args).stdin(Stdio::null());
    for &(k, v) in extra_env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn tasks");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// Open a PTY `(master, slave)` pair with explicit dimensions and `ONLCR`
/// setting.
fn open_pty_pair(rows: u16, cols: u16, disable_onlcr: bool) -> (File, File) {
    open_pty(PtyOptions {
        size: Some(PtySize { rows, cols }),
        disable_onlcr,
    })
}

/// Read all bytes from a PTY master until EOF or `EIO`, optionally normalizing
/// `\r\n` to `\n`.
fn drain_pty_master(mut master: File, normalize_crlf: bool) -> String {
    let mut out = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match master.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&chunk[..n]),
            Err(e) if e.raw_os_error() == Some(libc::EIO) => break,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => panic!("read pty master failed: {e}"),
        }
    }
    let text = String::from_utf8_lossy(&out).into_owned();
    if normalize_crlf {
        text.replace("\r\n", "\n")
    } else {
        text
    }
}

/// Stdio attachment layout for [`spawn_split_pty`].
#[derive(Clone, Copy, Debug)]
pub enum SplitPtyMode {
    /// `stdin = /dev/null`, `stdout = PTY`, `stderr = pipe`.
    Stdout,
    /// `stdin = stdout PTY`, `stdout = PTY`, `stderr = pipe`.
    StdinStdout,
    /// `stdin = /dev/null`, `stdout = pipe`, `stderr = PTY`.
    Stderr,
    /// `stdin = stderr PTY`, `stdout = pipe`, `stderr = PTY`.
    StdinStderr,
}

/// Handle to a running child process spawned with split PTY/pipe stdio.
///
/// Background reader threads drain both stdout and stderr concurrently (using
/// [`drain_pty_master`] for PTY streams) so the child cannot deadlock on a
/// full buffer while the caller inspects or signals it. Dropping the handle
/// before calling [`SplitPtyChild::wait`] terminates and reaps the child via
/// [`ChildGuard`] and joins both reader threads.
pub struct SplitPtyChild {
    child: Option<ChildGuard>,
    stdout_thread: Option<thread::JoinHandle<String>>,
    stderr_thread: Option<thread::JoinHandle<String>>,
}

impl SplitPtyChild {
    pub fn pid(&self) -> libc::pid_t {
        self.child
            .as_ref()
            .expect("SplitPtyChild child already consumed")
            .pid()
    }

    pub fn wait(mut self) -> (ExitStatus, String, String) {
        let status = self
            .child
            .take()
            .expect("SplitPtyChild child already consumed")
            .wait()
            .expect("wait split-pty child");
        let stdout = self
            .stdout_thread
            .take()
            .expect("SplitPtyChild stdout thread already joined")
            .join()
            .expect("join stdout thread");
        let stderr = self
            .stderr_thread
            .take()
            .expect("SplitPtyChild stderr thread already joined")
            .join()
            .expect("join stderr thread");
        (status, stdout, stderr)
    }

    pub fn wait_code(self) -> (i32, String, String) {
        let (status, stdout, stderr) = self.wait();
        (status.code().unwrap_or(-1), stdout, stderr)
    }
}

impl Drop for SplitPtyChild {
    fn drop(&mut self) {
        // Terminate and reap the child before joining reader threads so its
        // PTY slave / pipe write ends close and the drain threads see EOF/EIO.
        drop(self.child.take());
        if let Some(handle) = self.stdout_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }
}

fn spawn_pipe_reader(mut pipe: impl Read + Send + 'static) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    })
}

/// Spawn `cmd` with split PTY/pipe stdio according to `mode`, starting
/// background drain threads for both stdout and stderr immediately.
///
/// The parent's slave PTY descriptors are dropped immediately after `spawn()`
/// so [`drain_pty_master`] observes EOF/`EIO` promptly when the child exits.
pub fn spawn_split_pty(
    mut cmd: Command,
    mode: SplitPtyMode,
    rows: u16,
    cols: u16,
    disable_onlcr: bool,
) -> SplitPtyChild {
    let normalize = !disable_onlcr;
    let (stdout_master, stderr_master) = match mode {
        SplitPtyMode::Stdout => {
            let (master, slave) = open_pty_pair(rows, cols, disable_onlcr);
            cmd.stdin(Stdio::null())
                .stdout(Stdio::from(slave))
                .stderr(Stdio::piped());
            (Some(master), None)
        }
        SplitPtyMode::StdinStdout => {
            let (master, slave_out) = open_pty_pair(rows, cols, disable_onlcr);
            let slave_in = slave_out.try_clone().expect("clone pty slave for stdin");
            cmd.stdin(Stdio::from(slave_in))
                .stdout(Stdio::from(slave_out))
                .stderr(Stdio::piped());
            (Some(master), None)
        }
        SplitPtyMode::Stderr => {
            let (master, slave) = open_pty_pair(rows, cols, disable_onlcr);
            cmd.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::from(slave));
            (None, Some(master))
        }
        SplitPtyMode::StdinStderr => {
            let (master, slave_in) = open_pty_pair(rows, cols, disable_onlcr);
            let slave_err = slave_in.try_clone().expect("clone pty slave for stderr");
            cmd.stdin(Stdio::from(slave_in))
                .stdout(Stdio::piped())
                .stderr(Stdio::from(slave_err));
            (None, Some(master))
        }
    };

    let mut raw_child = cmd.spawn().expect("spawn split-pty child");
    drop(cmd);

    let raw_stdout = raw_child.stdout.take();
    let raw_stderr = raw_child.stderr.take();
    let child = ChildGuard::new(raw_child);

    let stdout_thread = match stdout_master {
        Some(master) => thread::spawn(move || drain_pty_master(master, normalize)),
        None => spawn_pipe_reader(raw_stdout.expect("stdout pipe")),
    };
    let stderr_thread = match stderr_master {
        Some(master) => thread::spawn(move || drain_pty_master(master, normalize)),
        None => spawn_pipe_reader(raw_stderr.expect("stderr pipe")),
    };

    SplitPtyChild {
        child: Some(child),
        stdout_thread: Some(stdout_thread),
        stderr_thread: Some(stderr_thread),
    }
}

/// Configuration for running the `tasks` binary attached to a PTY.
#[derive(Clone, Copy)]
pub struct PtyRunConfig<'a> {
    pub rows: u16,
    pub cols: u16,
    pub disable_onlcr: bool,
    pub term: Option<&'a str>,
    pub extra_env: &'a [(&'a str, &'a str)],
    pub remove_env: &'a [&'a str],
}

impl Default for PtyRunConfig<'_> {
    fn default() -> Self {
        Self {
            rows: 24,
            cols: 120,
            disable_onlcr: true,
            term: Some("xterm-256color"),
            extra_env: &[],
            remove_env: &[],
        }
    }
}

impl<'a> PtyRunConfig<'a> {
    pub fn with_env(extra_env: &'a [(&'a str, &'a str)]) -> Self {
        Self {
            extra_env,
            ..Self::default()
        }
    }

    /// 40x120 PTY with `ONLCR` preserved (normalized on read) and no forced
    /// `TERM`, matching interactive editor and `glow` tests.
    pub fn interactive(extra_env: &'a [(&'a str, &'a str)]) -> Self {
        Self {
            rows: 40,
            cols: 120,
            disable_onlcr: false,
            term: None,
            extra_env,
            remove_env: &[],
        }
    }

    pub fn with_rows(mut self, rows: u16) -> Self {
        self.rows = rows;
        self
    }

    pub fn with_cols(mut self, cols: u16) -> Self {
        self.cols = cols;
        self
    }

    pub fn with_disable_onlcr(mut self, disable_onlcr: bool) -> Self {
        self.disable_onlcr = disable_onlcr;
        self
    }

    pub fn with_term(mut self, term: Option<&'a str>) -> Self {
        self.term = term;
        self
    }

    pub fn with_remove_env(mut self, remove_env: &'a [&'a str]) -> Self {
        self.remove_env = remove_env;
        self
    }
}

fn build_pty_tasks_cmd(cwd: &Path, home: &Path, args: &[&str], cfg: PtyRunConfig<'_>) -> Command {
    let mut cmd = tasks_cmd(cwd, home);
    cmd.args(args);
    if let Some(term) = cfg.term {
        cmd.env("TERM", term);
    }
    for &var in cfg.remove_env {
        cmd.env_remove(var);
    }
    for &(k, v) in cfg.extra_env {
        cmd.env(k, v);
    }
    cmd
}

/// Run `tasks` with stdin, stdout, and stderr all attached to one PTY,
/// returning `(exit_code, combined_output)`.
pub fn run_tasks_pty_combined(
    cwd: &Path,
    home: &Path,
    args: &[&str],
    cfg: PtyRunConfig<'_>,
) -> (i32, String) {
    let (master, slave) = open_pty_pair(cfg.rows, cfg.cols, cfg.disable_onlcr);
    let (slave_in, slave_out, slave_err) = pty_stdio_all(slave);
    let mut cmd = build_pty_tasks_cmd(cwd, home, args, cfg);
    cmd.stdin(slave_in).stdout(slave_out).stderr(slave_err);
    let child = ChildGuard::new(cmd.spawn().expect("spawn tasks in pty"));
    drop(cmd);

    let reader = thread::spawn(move || drain_pty_master(master, false));
    let status = child.wait().expect("wait tasks in pty");
    (status.code().unwrap_or(-1), reader.join().unwrap())
}

fn write_all_nonblocking(file: &mut File, mut data: &[u8], deadline: Instant, desc: &str) {
    while !data.is_empty() {
        match file.write(data) {
            Ok(0) => panic!("write zero bytes to {desc}"),
            Ok(n) => data = &data[n..],
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "timed out writing to {desc}");
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("write to {desc} failed: {e}"),
        }
    }
}

fn run_cmd_pty_prompt(
    mut cmd: Command,
    rows: u16,
    cols: u16,
    disable_onlcr: bool,
    expect: &[u8],
    reply: &[u8],
    timeout: Duration,
) -> (i32, String) {
    assert!(
        !expect.is_empty(),
        "run_cmd_pty_prompt requires non-empty expect bytes"
    );
    let (mut master, slave) = open_pty_pair(rows, cols, disable_onlcr);
    let (slave_in, slave_out, slave_err) = pty_stdio_all(slave);
    cmd.stdin(slave_in).stdout(slave_out).stderr(slave_err);
    let mut child = ChildGuard::new(cmd.spawn().expect("spawn tasks in pty"));
    drop(cmd);

    set_nonblocking(&master);
    let deadline = Instant::now() + timeout;
    let mut output = Vec::new();
    let mut buf = [0u8; 4096];
    let mut replied = false;
    loop {
        match master.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                output.extend_from_slice(&buf[..n]);
                if !replied && output.windows(expect.len()).any(|w| w == expect) {
                    write_all_nonblocking(&mut master, reply, deadline, "PTY reply");
                    replied = true;
                }
            }
            Err(e) if e.raw_os_error() == Some(libc::EIO) => break,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    let out_str = String::from_utf8_lossy(&output);
                    panic!(
                        "timed out after {timeout:?} waiting for PTY prompt/exit (replied={replied}); output={out_str:?}"
                    );
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("read PTY master failed: {e}"),
        }
    }
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let out_str = String::from_utf8_lossy(&output);
                    panic!(
                        "timed out after {timeout:?} waiting for PTY prompt child to exit (replied={replied}); output={out_str:?}"
                    );
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("try_wait PTY prompt child failed: {e}"),
        }
    };
    let out_str = String::from_utf8_lossy(&output).into_owned();
    assert!(
        replied,
        "PTY child exited before emitting expected prompt; output={out_str:?}"
    );
    (status.code().unwrap_or(1), out_str)
}

/// Run `tasks` with all stdio on a PTY, sending `reply` as soon as `expect`
/// bytes arrive and asserting the prompt appeared before exit under a bounded
/// non-blocking timeout.
pub fn run_tasks_pty_prompt(
    cwd: &Path,
    home: &Path,
    args: &[&str],
    cfg: PtyRunConfig<'_>,
    expect: &[u8],
    reply: &[u8],
) -> (i32, String) {
    let cmd = build_pty_tasks_cmd(cwd, home, args, cfg);
    run_cmd_pty_prompt(
        cmd,
        cfg.rows,
        cfg.cols,
        cfg.disable_onlcr,
        expect,
        reply,
        Duration::from_secs(10),
    )
}

/// Stdio attachment layout for [`run_cmd_pty_until`].
#[derive(Clone, Copy, Debug)]
pub enum PtyStdioMode {
    /// Attach stdin, stdout, and stderr to the same PTY slave.
    Combined,
    /// Attach stdin and stdout to the PTY slave and capture stderr via a pipe.
    StdinStdoutPipedStderr,
}

/// Configuration for [`run_cmd_pty_until`].
#[derive(Clone, Copy, Debug)]
pub struct PtyUntilOptions {
    pub rows: u16,
    pub cols: u16,
    pub disable_onlcr: bool,
    pub stdio: PtyStdioMode,
    pub timeout: Duration,
}

/// Captured output and exit status from [`run_cmd_pty_until`].
#[derive(Debug)]
pub struct PtyRunOutput {
    pub status: ExitStatus,
    pub pty_output: String,
    pub stderr: String,
}

struct PtyUntilGuard {
    child: Option<ChildGuard>,
    stop: Arc<AtomicBool>,
    reader: Option<thread::JoinHandle<Vec<u8>>>,
    stderr_reader: Option<thread::JoinHandle<String>>,
}

impl PtyUntilGuard {
    fn child_mut(&mut self) -> &mut ChildGuard {
        self.child.as_mut().expect("PTY child already consumed")
    }

    fn pid(&self) -> libc::pid_t {
        self.child
            .as_ref()
            .expect("PTY child already consumed")
            .pid()
    }

    fn abort_and_collect(&mut self) -> (Option<ExitStatus>, String, String) {
        let status = self
            .child
            .as_mut()
            .and_then(|c| c.try_wait().ok().flatten());
        drop(self.child.take());
        self.stop.store(true, Ordering::Release);
        let pty_bytes = self
            .reader
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        let stderr = self
            .stderr_reader
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        (
            status,
            String::from_utf8_lossy(&pty_bytes).into_owned(),
            stderr,
        )
    }
}

impl Drop for PtyUntilGuard {
    fn drop(&mut self) {
        drop(self.child.take());
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_reader.take() {
            let _ = handle.join();
        }
    }
}

/// Spawn `cmd` attached to a PTY, wait up to `opts.timeout` for `sentinel`
/// bytes under non-blocking I/O, run `on_sentinel(child_pid)` (e.g. to send
/// `SIGINT` or inspect worker state first), and drain the PTY master to
/// EOF/`EIO` (retrying `EINTR`) after the child exits.
///
/// The child is guarded by [`ChildGuard`] so any timeout or panic inside
/// `on_sentinel` terminates and reaps the child and joins background reader
/// threads cleanly.
pub fn run_cmd_pty_until(
    mut cmd: Command,
    opts: PtyUntilOptions,
    sentinel: &[u8],
    on_sentinel: impl FnOnce(libc::pid_t),
) -> PtyRunOutput {
    assert!(
        !sentinel.is_empty(),
        "run_cmd_pty_until requires a non-empty sentinel"
    );
    let (mut master, slave) = open_pty_pair(opts.rows, opts.cols, opts.disable_onlcr);
    match opts.stdio {
        PtyStdioMode::Combined => {
            let (slave_in, slave_out, slave_err) = pty_stdio_all(slave);
            cmd.stdin(slave_in).stdout(slave_out).stderr(slave_err);
        }
        PtyStdioMode::StdinStdoutPipedStderr => {
            let slave_out = slave.try_clone().expect("clone pty slave for stdout");
            cmd.stdin(Stdio::from(slave))
                .stdout(Stdio::from(slave_out))
                .stderr(Stdio::piped());
        }
    }

    let mut raw_child = cmd.spawn().expect("spawn PTY child");
    drop(cmd);
    let stderr_reader = raw_child.stderr.take().map(spawn_pipe_reader);
    let child = ChildGuard::new(raw_child);

    set_nonblocking(&master);
    let (sentinel_tx, sentinel_rx) = mpsc::sync_channel::<()>(1);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_reader = Arc::clone(&stop);
    let sentinel_bytes = sentinel.to_vec();
    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let mut saw_sentinel = false;
        loop {
            match master.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    if !saw_sentinel
                        && buf
                            .windows(sentinel_bytes.len())
                            .any(|w| w == sentinel_bytes.as_slice())
                    {
                        saw_sentinel = true;
                        let _ = sentinel_tx.send(());
                    }
                }
                Err(e) if e.raw_os_error() == Some(libc::EIO) => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if stop_reader.load(Ordering::Acquire) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("read PTY master failed: {e}"),
            }
        }
        buf
    });

    let mut state = PtyUntilGuard {
        child: Some(child),
        stop,
        reader: Some(reader),
        stderr_reader,
    };

    match sentinel_rx.recv_timeout(opts.timeout) {
        Ok(()) => {}
        Err(mpsc::RecvTimeoutError::Timeout) => {
            let (_, pty_out, stderr) = state.abort_and_collect();
            panic!(
                "timed out after {:?} waiting for PTY sentinel {:?}; pty_output={pty_out:?}, stderr={stderr:?}",
                opts.timeout,
                String::from_utf8_lossy(sentinel),
            );
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            let exit_deadline = Instant::now() + opts.timeout;
            let mut status = None;
            while Instant::now() < exit_deadline {
                if let Ok(Some(s)) = state.child_mut().try_wait() {
                    status = Some(s);
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            let (fallback_status, pty_out, stderr) = state.abort_and_collect();
            let status = status.or(fallback_status);
            panic!(
                "PTY child exited ({status:?}) before emitting sentinel {:?}; pty_output={pty_out:?}, stderr={stderr:?}",
                String::from_utf8_lossy(sentinel),
            );
        }
    }

    let pid = state.pid();
    on_sentinel(pid);

    let exit_deadline = Instant::now() + opts.timeout;
    let status = loop {
        match state.child_mut().try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= exit_deadline {
                    let (_, pty_out, stderr) = state.abort_and_collect();
                    panic!(
                        "timed out after {:?} waiting for PTY child to exit after sentinel {:?}; pty_output={pty_out:?}, stderr={stderr:?}",
                        opts.timeout,
                        String::from_utf8_lossy(sentinel),
                    );
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                let (_, pty_out, stderr) = state.abort_and_collect();
                panic!(
                    "try_wait failed for PTY child after sentinel {:?}: {e}; pty_output={pty_out:?}, stderr={stderr:?}",
                    String::from_utf8_lossy(sentinel),
                );
            }
        }
    };

    // Child is already reaped; disarm ChildGuard and drain streams to EOF/EIO.
    drop(state.child.take());
    let pty_bytes = state
        .reader
        .take()
        .expect("PTY reader thread already joined")
        .join()
        .expect("join PTY reader thread");
    let stderr = state
        .stderr_reader
        .take()
        .map(|h| h.join().expect("join PTY stderr thread"))
        .unwrap_or_default();

    PtyRunOutput {
        status,
        pty_output: String::from_utf8_lossy(&pty_bytes).into_owned(),
        stderr,
    }
}

/// Run `tasks` with all stdio on a PTY until `sentinel` appears in output,
/// then send `SIGINT` and drain remaining output until exit.
pub fn run_tasks_pty_until(
    cwd: &Path,
    home: &Path,
    args: &[&str],
    cfg: PtyRunConfig<'_>,
    sentinel: &str,
) -> String {
    let cmd = build_pty_tasks_cmd(cwd, home, args, cfg);
    run_cmd_pty_until(
        cmd,
        PtyUntilOptions {
            rows: cfg.rows,
            cols: cfg.cols,
            disable_onlcr: cfg.disable_onlcr,
            stdio: PtyStdioMode::Combined,
            timeout: Duration::from_secs(5),
        },
        sentinel.as_bytes(),
        |pid| {
            let _ = send_signal(pid, libc::SIGINT);
        },
    )
    .pty_output
}

/// Run `tasks` with stdin null, stdout attached to a PTY, and stderr piped,
/// returning `(status, stdout, stderr)`.
fn run_tasks_stdout_pty_status(
    cwd: &Path,
    home: &Path,
    args: &[&str],
    cfg: PtyRunConfig<'_>,
) -> (ExitStatus, String, String) {
    let cmd = build_pty_tasks_cmd(cwd, home, args, cfg);
    spawn_split_pty(
        cmd,
        SplitPtyMode::Stdout,
        cfg.rows,
        cfg.cols,
        cfg.disable_onlcr,
    )
    .wait()
}

/// Run `tasks` with stdin null, stdout attached to a PTY, and stderr piped,
/// returning `(exit_code, stdout, stderr)`.
pub fn run_tasks_stdout_pty(
    cwd: &Path,
    home: &Path,
    args: &[&str],
    cfg: PtyRunConfig<'_>,
) -> (i32, String, String) {
    let (status, stdout, stderr) = run_tasks_stdout_pty_status(cwd, home, args, cfg);
    (status.code().unwrap_or(-1), stdout, stderr)
}

/// Run `tasks` with stdin and stderr attached to a PTY and stdout piped
/// (matching `path=$(tasks create|edit|close|comment ...)`).
pub fn run_tasks_ui_pty(
    cwd: &Path,
    home: &Path,
    args: &[&str],
    cfg: PtyRunConfig<'_>,
) -> (i32, String, String) {
    let cmd = build_pty_tasks_cmd(cwd, home, args, cfg);
    spawn_split_pty(
        cmd,
        SplitPtyMode::StdinStderr,
        cfg.rows,
        cfg.cols,
        cfg.disable_onlcr,
    )
    .wait_code()
}

fn run_ssh_keygen(args: &[&OsStr]) {
    let out = Command::new("ssh-keygen")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("ssh-keygen is required for SSH signing integration tests");
    assert!(
        out.status.success(),
        "ssh-keygen failed ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Generate a fresh Ed25519 SSH keypair in `dir` via `ssh-keygen`, returning
/// `(private_key_path, public_key_path, public_key_contents)`.
///
/// Fails loudly if `ssh-keygen` is unavailable or returns non-zero so SSH
/// signing integration tests never silently pass without running.
pub fn generate_ssh_ed25519_keypair(dir: &Path) -> (PathBuf, PathBuf, String) {
    let key_path = dir.join("id_ed25519");
    run_ssh_keygen(&[
        OsStr::new("-q"),
        OsStr::new("-t"),
        OsStr::new("ed25519"),
        OsStr::new("-N"),
        OsStr::new(""),
        OsStr::new("-f"),
        key_path.as_os_str(),
    ]);
    let pub_key_path = dir.join("id_ed25519.pub");
    let pub_key = fs::read_to_string(&pub_key_path).expect("read generated SSH public key");
    (key_path, pub_key_path, pub_key)
}

/// Sign `payload` in the `"git"` SSH signature namespace using `key_path` via
/// `ssh-keygen -Y sign`, returning the raw `.sig` bytes.
pub fn ssh_sign_git_payload(key_path: &Path, payload: &[u8]) -> Vec<u8> {
    let tmp = TempDir::new().expect("create temp dir for SSH signing");
    let payload_file = tmp.path().join("payload");
    fs::write(&payload_file, payload).expect("write SSH signing payload");
    run_ssh_keygen(&[
        OsStr::new("-Y"),
        OsStr::new("sign"),
        OsStr::new("-n"),
        OsStr::new("git"),
        OsStr::new("-f"),
        key_path.as_os_str(),
        payload_file.as_os_str(),
    ]);
    fs::read(tmp.path().join("payload.sig")).expect("read SSH signature")
}

/// Single-quote `s` for safe interpolation into `/bin/sh` scripts.
fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Options for [`write_fake_openpgp_signer`].
#[derive(Clone, Copy, Default)]
pub struct FakeOpenPgpSignerOpts<'a> {
    /// If set, append `pwd -P` on each invocation to this file.
    pub pwd_log: Option<&'a Path>,
}

/// Write an executable fake OpenPGP signer script (`gpg.program`) to `path`.
///
/// The script drains stdin, emits a valid `[GNUPG:] SIG_CREATED` status line
/// on stderr, and writes a syntactically valid ASCII-armored PGP signature to
/// stdout.
pub fn write_fake_openpgp_signer(path: &Path, opts: FakeOpenPgpSignerOpts<'_>) {
    let mut script = String::from("#!/bin/sh\nset -e\n");
    if let Some(pwd_log) = opts.pwd_log {
        script.push_str(&format!(
            "pwd -P >> {}\n",
            shell_single_quote(&pwd_log.to_string_lossy())
        ));
    }
    script.push_str(
        "cat >/dev/null\n\
         printf '[GNUPG:] SIG_CREATED D 1 8 00 1717245000 AAAA\\n' >&2\n\
         printf -- '-----BEGIN PGP SIGNATURE-----\\n\\nQUJDRA==\\n-----END PGP SIGNATURE-----\\n'\n",
    );
    write_executable(path, &script);
}

/// Options for [`write_fake_ssh_signer`].
#[derive(Clone, Copy, Default)]
pub struct FakeSshSignerOpts<'a> {
    /// If set, append `pwd -P` on each invocation to this file.
    pub pwd_log: Option<&'a Path>,
    /// If set, append `dir=<octal> key=<octal> payload=<octal>` permissions of
    /// the temporary signing directory, `-f` key file, and payload file to
    /// this file.
    pub mode_log: Option<&'a Path>,
    /// If true, fail closed unless the `-f <key>` path exists as a regular
    /// file in the signer's working directory.
    pub require_key_file: bool,
}

/// Write an executable fake SSH signer script (`gpg.ssh.program` for
/// `ssh-keygen -Y sign`) to `path`.
///
/// Parses `-f <key>` and the trailing `<payload>` argument, optionally records
/// working directory / temp file modes or verifies the key path exists, and
/// writes a syntactically valid ASCII-armored SSH signature to
/// `"${payload}.sig"`.
pub fn write_fake_ssh_signer(path: &Path, opts: FakeSshSignerOpts<'_>) {
    let mut script = String::from("#!/bin/sh\nset -e\n");
    if let Some(pwd_log) = opts.pwd_log {
        script.push_str(&format!(
            "pwd -P >> {}\n",
            shell_single_quote(&pwd_log.to_string_lossy())
        ));
    }
    script.push_str(
        "key=\"\"\n\
         prev=\"\"\n\
         payload=\"\"\n\
         for a in \"$@\"; do\n\
             if [ \"$prev\" = \"-f\" ]; then\n\
                 key=\"$a\"\n\
             fi\n\
             prev=\"$a\"\n\
             payload=\"$a\"\n\
         done\n",
    );
    if opts.require_key_file {
        script.push_str(
            "if [ ! -f \"$key\" ]; then\n\
                 echo \"missing signing key $key in $(pwd -P)\" >&2\n\
                 exit 1\n\
             fi\n",
        );
    }
    if let Some(mode_log) = opts.mode_log {
        let quoted_log = shell_single_quote(&mode_log.to_string_lossy());
        script.push_str(&format!(
            "dir=$(dirname \"$payload\")\n\
             if stat -f '%Lp' \"$dir\" >/dev/null 2>&1; then\n\
                 printf 'dir=%s key=%s payload=%s\\n' \"$(stat -f '%Lp' \"$dir\")\" \"$(stat -f '%Lp' \"$key\")\" \"$(stat -f '%Lp' \"$payload\")\" >> {quoted_log}\n\
             else\n\
                 printf 'dir=%s key=%s payload=%s\\n' \"$(stat -c '%a' \"$dir\")\" \"$(stat -c '%a' \"$key\")\" \"$(stat -c '%a' \"$payload\")\" >> {quoted_log}\n\
             fi\n"
        ));
    }
    script.push_str(
        "printf -- '-----BEGIN SSH SIGNATURE-----\\n\\nQUJDRA==\\n-----END SSH SIGNATURE-----\\n' > \"${payload}.sig\"\n",
    );
    write_executable(path, &script);
}

/// Options for [`write_fake_ssh_verifier`].
#[derive(Clone, Copy, Default)]
pub struct FakeSshVerifierOpts<'a> {
    /// If set, append `pwd -P` on each invocation to this file.
    pub pwd_log: Option<&'a Path>,
    /// If set, append `"$*"` on each invocation to this file.
    pub args_log: Option<&'a Path>,
    /// If set, append `dir=<octal> file=<octal>` permissions of the `-s <sig>`
    /// temporary directory and file on each invocation to this file.
    pub mode_log: Option<&'a Path>,
    /// If set, fail closed unless this path exists as a regular file in the
    /// verifier's working directory.
    pub require_file: Option<&'a str>,
}

/// Write an executable fake SSH verifier script (`gpg.ssh.program` for
/// `ssh-keygen -Y find-principals` / `-Y verify`) to `path`.
pub fn write_fake_ssh_verifier(path: &Path, opts: FakeSshVerifierOpts<'_>) {
    let mut script = String::from("#!/bin/sh\nset -e\n");
    if let Some(pwd_log) = opts.pwd_log {
        script.push_str(&format!(
            "pwd -P >> {}\n",
            shell_single_quote(&pwd_log.to_string_lossy())
        ));
    }
    if let Some(args_log) = opts.args_log {
        script.push_str(&format!(
            "printf '%s\\n' \"$*\" >> {}\n",
            shell_single_quote(&args_log.to_string_lossy())
        ));
    }
    if let Some(required) = opts.require_file {
        let quoted = shell_single_quote(required);
        script.push_str(&format!(
            "if [ ! -f {quoted} ]; then\n\
                 printf 'missing required file %s in %s\\n' {quoted} \"$(pwd -P)\" >&2\n\
                 exit 1\n\
             fi\n"
        ));
    }
    if let Some(mode_log) = opts.mode_log {
        let quoted_log = shell_single_quote(&mode_log.to_string_lossy());
        script.push_str(&format!(
            "sig=\"\"\n\
             prev=\"\"\n\
             for a in \"$@\"; do\n\
                 if [ \"$prev\" = \"-s\" ]; then\n\
                     sig=\"$a\"\n\
                 fi\n\
                 prev=\"$a\"\n\
             done\n\
             if [ -n \"$sig\" ]; then\n\
                 dir=$(dirname \"$sig\")\n\
                 if stat -f '%Lp' \"$dir\" >/dev/null 2>&1; then\n\
                     printf 'dir=%s file=%s\\n' \"$(stat -f '%Lp' \"$dir\")\" \"$(stat -f '%Lp' \"$sig\")\" >> {quoted_log}\n\
                 else\n\
                     printf 'dir=%s file=%s\\n' \"$(stat -c '%a' \"$dir\")\" \"$(stat -c '%a' \"$sig\")\" >> {quoted_log}\n\
                 fi\n\
             fi\n"
        ));
    }
    script.push_str(
        "if [ \"$2\" = \"find-principals\" ]; then\n\
             echo 'alice@example.invalid'\n\
             exit 0\n\
         fi\n\
         cat >/dev/null\n\
         echo 'Good \"git\" signature for alice@example.invalid with ED25519 key SHA256:abc'\n",
    );
    write_executable(path, &script);
}

/// Run `git` in `dir` using the supplied isolated `home` and optional
/// test-specific environment overrides, returning stdout on success.
fn run_git_env_with_home(
    dir: &Path,
    home: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> String {
    let mut cmd = git_cmd(dir, home);
    cmd.args(args);
    for &(k, v) in extra_env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed in {}:\nstdout: {}\nstderr: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Run `git` in `dir` using the supplied isolated `home`, returning stdout.
pub fn run_git_with_home(dir: &Path, home: &Path, args: &[&str]) -> String {
    run_git_env_with_home(dir, home, args, &[])
}

/// Run `git` in `dir` with full host-environment isolation and optional
/// test-specific environment overrides, returning stdout on success.
///
/// Reuses the supplied `HOME` entry in `extra_env` when present, otherwise
/// uses the thread-local immutable empty temp home directory.
pub fn run_git_env(dir: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> String {
    if let Some((_, supplied_home)) = extra_env.iter().rev().find(|&&(k, _)| k == "HOME") {
        return run_git_env_with_home(dir, Path::new(supplied_home), args, extra_env);
    }
    with_isolated_git_home(|home| run_git_env_with_home(dir, home, args, extra_env))
}

/// Run `git` in `dir` with full host-environment isolation, returning stdout.
pub fn run_git(dir: &Path, args: &[&str]) -> String {
    run_git_env(dir, args, &[])
}

/// Run `git` in `dir` with piped stdin and full host-environment isolation,
/// returning stdout on success.
pub fn run_git_stdin(dir: &Path, args: &[&str], stdin_bytes: &[u8]) -> String {
    with_isolated_git_home(|home| {
        let mut child = git_cmd(dir, home)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn git");
        child
            .stdin
            .as_mut()
            .expect("git stdin pipe")
            .write_all(stdin_bytes)
            .expect("write git stdin");
        let out = child.wait_with_output().expect("wait git");
        assert!(
            out.status.success(),
            "git {args:?} failed in {}:\nstdout: {}\nstderr: {}",
            dir.display(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    })
}

/// Construct an isolated [`DiscoveryEnv`] rooted at `home`.
pub fn clean_env(home: &Path) -> DiscoveryEnv {
    DiscoveryEnv {
        home: Some(home.to_path_buf()),
        xdg_config_home: Some(home.join(".config")),
        git_config_nosystem: true,
        git_config_global: Some(PathBuf::from("/dev/null")),
        ..DiscoveryEnv::default()
    }
}

/// Construct an isolated [`DiscoveryEnv`] with no home directory.
pub fn clean_env_minimal() -> DiscoveryEnv {
    DiscoveryEnv {
        git_config_nosystem: true,
        git_config_global: Some(PathBuf::from("/dev/null")),
        ..DiscoveryEnv::default()
    }
}

/// Construct an isolated [`DiscoveryEnv`] populated with counted
/// `GIT_CONFIG_COUNT` / `GIT_CONFIG_KEY_*` / `GIT_CONFIG_VALUE_*` entries.
pub fn env_with_counted(pairs: &[(&str, &str)]) -> DiscoveryEnv {
    let mut env = clean_env_minimal();
    env.git_config_count = Some(pairs.len().to_string());
    env.git_config_entries = pairs
        .iter()
        .map(|(k, v)| (Some((*k).to_string()), Some((*v).to_string())))
        .collect();
    env
}

/// Initialize an empty Git repository (bare or non-bare) on branch `main`.
pub fn init_git_repo(dir: &Path, bare: bool) {
    fs::create_dir_all(dir).unwrap();
    if bare {
        run_git(dir, &["init", "--bare", "-b", "main"]);
    } else {
        run_git(dir, &["init", "-b", "main"]);
    }
}

/// Write `files` into `dir`, stage everything, commit with `msg`, and return
/// the resulting `HEAD` commit ID.
pub fn commit_files(dir: &Path, files: &[(&str, &str)], msg: &str) -> gix::ObjectId {
    for (rel, content) in files {
        let p = dir.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&p, content).unwrap();
    }
    run_git(dir, &["add", "-A"]);
    run_git(dir, &["commit", "--allow-empty", "-m", msg]);
    gix::ObjectId::from_hex(run_git(dir, &["rev-parse", "HEAD"]).trim().as_bytes()).unwrap()
}

/// Write a commit directly via `gix` plumbing without touching the worktree or
/// index (useful for seeding commits with filters or encodings).
pub fn commit_tree_plumbing(
    dir: &Path,
    parent: Option<gix::ObjectId>,
    files: &[(&str, &str)],
    msg: &str,
) -> gix::ObjectId {
    let repo = gix::open(dir).unwrap();
    let base_tree = match parent {
        Some(p) => repo.find_commit(p).unwrap().tree_id().unwrap().detach(),
        None => gix::ObjectId::empty_tree(repo.object_hash()),
    };
    let mut editor = repo.edit_tree(base_tree).unwrap();
    for (rel, content) in files {
        let blob_id = repo.write_blob(content.as_bytes()).unwrap().detach();
        editor
            .upsert(*rel, gix::objs::tree::EntryKind::Blob, blob_id)
            .unwrap();
    }
    let tree_id = editor.write().unwrap().detach();
    let parents: Vec<gix::ObjectId> = parent.into_iter().collect();
    let sig = gix::actor::Signature {
        name: "Test".into(),
        email: "test@example.invalid".into(),
        time: gix::date::Time::new(1_700_000_000, 0),
    };
    let commit = gix::objs::Commit {
        tree: tree_id,
        parents: parents.into(),
        author: sig.clone(),
        committer: sig,
        encoding: None,
        message: msg.into(),
        extra_headers: Vec::new(),
    };
    repo.write_object(commit).unwrap().detach()
}

/// Open a repository at `dir` with [`clean_env_minimal`] and default hooks.
pub fn open_default(dir: &Path) -> OpenedRepository {
    open_fail_closed(dir, &clean_env_minimal(), &OpenHooks::default()).unwrap()
}

/// Snapshot of path metadata/content for proving zero mutations and zero object
/// freshening on refused operations.
#[derive(Debug, PartialEq, Eq)]
pub struct EntryMeta {
    pub kind: u8,
    pub size: u64,
    pub mtime_s: i64,
    pub mtime_ns: i64,
    pub bytes: Vec<u8>,
}

/// Recursively snapshot every directory, symlink, and regular file under `roots`.
pub fn snapshot_tree(roots: &[&Path]) -> BTreeMap<PathBuf, EntryMeta> {
    let mut map = BTreeMap::new();
    for root in roots {
        walk_snapshot(root, &mut map);
    }
    map
}

fn walk_snapshot(cur: &Path, map: &mut BTreeMap<PathBuf, EntryMeta>) {
    let Ok(rd) = fs::read_dir(cur) else { return };
    for entry in rd.flatten() {
        let p = entry.path();
        let meta = fs::symlink_metadata(&p).unwrap();
        let ft = meta.file_type();
        if ft.is_dir() {
            map.insert(
                p.clone(),
                EntryMeta {
                    kind: 1,
                    size: 0,
                    mtime_s: 0,
                    mtime_ns: 0,
                    bytes: Vec::new(),
                },
            );
            walk_snapshot(&p, map);
        } else if ft.is_symlink() {
            let link = fs::read_link(&p).unwrap();
            map.insert(
                p.clone(),
                EntryMeta {
                    kind: 2,
                    size: meta.len(),
                    mtime_s: meta.mtime(),
                    mtime_ns: meta.mtime_nsec(),
                    bytes: link.to_string_lossy().as_bytes().to_vec(),
                },
            );
        } else if ft.is_file() {
            let bytes = fs::read(&p).unwrap();
            map.insert(
                p.clone(),
                EntryMeta {
                    kind: 3,
                    size: meta.len(),
                    mtime_s: meta.mtime(),
                    mtime_ns: meta.mtime_nsec(),
                    bytes,
                },
            );
        }
    }
}

/// Commit a minimal active task Markdown record directly into the repository's
/// `TaskStore`.
pub fn create_task_record(
    repo_dir: &Path,
    env: &DiscoveryEnv,
    prefix: &str,
    number: usize,
    title: &str,
    topic: Option<&str>,
) {
    let opened = open_fail_closed(repo_dir, env, &OpenHooks::default()).unwrap();
    let mut store = TaskStore::open(&opened, env).unwrap();
    let id = format!("{prefix}-{number}");
    let topic_line = match topic {
        Some(t) => format!("Topic: {t}\n"),
        None => String::new(),
    };
    let content =
        format!("# {id}: {title}\n\nStatus: active\n{topic_line}\n## Description\n\nBody.\n");
    let filename = format!("{id} {title}.md");
    store
        .commit_changes(
            &[(&filename, content.as_bytes())],
            &[],
            &format!("create {id}"),
            &test_sig_env(),
        )
        .unwrap();
}

/// Commit a status update for an existing task directly into the repository's
/// `TaskStore`.
pub fn set_task_status(repo_dir: &Path, home: &Path, number: usize, status: &str) {
    let env = clean_env(home);
    let opened = open_fail_closed(repo_dir, &env, &OpenHooks::default()).unwrap();
    let mut store = TaskStore::open(&opened, &env).unwrap();
    let task = store.read(number).unwrap();
    let updated = with_status(&task.content, status).unwrap();
    let rel = store.relative_path(&task);
    store
        .commit_changes(
            &[(&rel, updated.as_bytes())],
            &[],
            &format!("chore: set status {status}"),
            &test_sig_env(),
        )
        .unwrap();
}

/// Construct a deterministic test [`SignatureEnv`] with fallback timestamp
/// `1_700_000_000`.
pub fn test_sig_env() -> SignatureEnv {
    sig_env_at(1_700_000_000)
}

/// Construct a deterministic test [`SignatureEnv`] with a custom fallback
/// timestamp.
pub fn sig_env_at(unix_secs: i64) -> SignatureEnv {
    SignatureEnv {
        author_name: Some("Tester".to_string()),
        author_email: Some("tester@example.invalid".to_string()),
        author_date: None,
        committer_name: Some("Tester".to_string()),
        committer_email: Some("tester@example.invalid".to_string()),
        committer_date: None,
        fallback_unix_secs: unix_secs,
    }
}

/// Construct a deterministic test [`SignatureEnv`] with explicit UTC author
/// and committer dates.
fn dated_sig_env(unix_secs: i64) -> SignatureEnv {
    let date = format!("{unix_secs} +0000");
    SignatureEnv {
        author_name: Some("Tester".to_string()),
        author_email: Some("tester@example.invalid".to_string()),
        author_date: Some(date.clone()),
        committer_name: Some("Tester".to_string()),
        committer_email: Some("tester@example.invalid".to_string()),
        committer_date: Some(date),
        fallback_unix_secs: unix_secs,
    }
}

/// Options for in-process CLI invocation via [`invoke_cli_with`].
#[derive(Clone, Copy)]
pub struct CliOpts<'a> {
    pub home: Option<&'a Path>,
    pub xdg: Option<&'a Path>,
    pub sig_env_unix_secs: i64,
    pub explicit_dates: bool,
    pub stdin_is_tty: bool,
    pub stdout_is_tty: bool,
    pub stderr_is_tty: bool,
    pub stdout_columns: usize,
    pub stderr_columns: usize,
    pub tmux: Option<&'a str>,
    pub term: Option<&'a str>,
    pub no_color: Option<&'a str>,
    pub terminal_status_env: Option<&'a str>,
    pub stdin_data: Option<&'a [u8]>,
}

impl<'a> CliOpts<'a> {
    pub fn piped(home: &'a Path) -> Self {
        Self {
            home: Some(home),
            xdg: None,
            sig_env_unix_secs: 1_700_000_000,
            explicit_dates: false,
            stdin_is_tty: false,
            stdout_is_tty: false,
            stderr_is_tty: false,
            stdout_columns: 0,
            stderr_columns: 0,
            tmux: None,
            term: Some("xterm-256color"),
            no_color: None,
            terminal_status_env: None,
            stdin_data: Some(b""),
        }
    }

    pub fn styled_tty(home: &'a Path, cols: usize) -> Self {
        Self {
            stdin_is_tty: true,
            stdout_is_tty: true,
            stderr_is_tty: true,
            stdout_columns: cols,
            stderr_columns: cols,
            ..Self::piped(home)
        }
    }
}

/// Invoke `tasks::cli::run_cli` in-process with isolated environment and
/// customizable [`CliOpts`].
pub fn invoke_cli_with(cwd: &Path, args: &[&str], opts: CliOpts<'_>) -> (i32, String, String) {
    let argv: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    let mut stdin_cursor = opts.stdin_data.map(Cursor::new);
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let env = match opts.home {
        Some(home) => clean_env(home),
        None => clean_env_minimal(),
    };
    let sig_env = if opts.explicit_dates {
        dated_sig_env(opts.sig_env_unix_secs)
    } else {
        sig_env_at(opts.sig_env_unix_secs)
    };
    let mut ctx = CliContext {
        cwd: cwd.to_path_buf(),
        env,
        sig_env,
        xdg_config_home: opts.xdg.map(Path::to_path_buf),
        pi_coding_agent_dir: None,
        pi_coding_agent_session_dir: None,
        stdin_is_tty: opts.stdin_is_tty,
        stdout_is_tty: opts.stdout_is_tty,
        stderr_is_tty: opts.stderr_is_tty,
        stdout_columns: opts.stdout_columns,
        stderr_columns: opts.stderr_columns,
        tmux: opts.tmux.map(str::to_owned),
        term: opts.term.map(str::to_owned),
        no_color: opts.no_color.map(str::to_owned),
        terminal_status_env: opts.terminal_status_env.map(str::to_owned),
        stdin: stdin_cursor.as_mut().map(|c| c as &mut dyn Read),
        stdout: &mut stdout,
        stderr: &mut stderr,
        detached_ready_file: None,
    };
    let code = run_cli(&argv, &mut ctx);
    (
        code,
        String::from_utf8_lossy(&stdout).into_owned(),
        String::from_utf8_lossy(&stderr).into_owned(),
    )
}

/// Invoke `tasks::cli::run_cli` in-process in non-TTY piped mode.
pub fn invoke_cli(cwd: &Path, home: &Path, args: &[&str]) -> (i32, String, String) {
    invoke_cli_with(cwd, args, CliOpts::piped(home))
}

/// Create a task via in-process `tasks create <title> --body <body>`,
/// asserting success and returning the created task path.
pub fn create_task(repo_dir: &Path, home: &Path, title: &str, body: &str) -> PathBuf {
    let (code, out, err) = invoke_cli(repo_dir, home, &["create", title, "--body", body]);
    assert_eq!(code, 0, "tasks create {title:?} failed: {err}");
    PathBuf::from(out.trim())
}

/// Invoke `tasks::cli::run_cli` in-process in non-TTY piped mode with stdin data.
pub fn invoke_cli_stdin(
    cwd: &Path,
    home: &Path,
    args: &[&str],
    stdin_data: &[u8],
) -> (i32, String, String) {
    invoke_cli_with(
        cwd,
        args,
        CliOpts {
            stdin_data: Some(stdin_data),
            ..CliOpts::piped(home)
        },
    )
}

/// Initialize a fresh Git repository on `main` with an initial commit,
/// returning `(canonical_repo_dir, canonical_home)`.
pub fn init_basic_repo(tmp: &TempDir) -> (PathBuf, PathBuf) {
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let repo_dir = tmp.path().join("repo");
    fs::create_dir_all(&repo_dir).unwrap();
    run_git_with_home(&repo_dir, &home, &["init", "-b", "main"]);
    fs::OpenOptions::new()
        .append(true)
        .open(repo_dir.join(".git/config"))
        .unwrap()
        .write_all(b"[user]\n\tname = Tester\n\temail = tester@example.invalid\n")
        .unwrap();
    fs::write(repo_dir.join("README.md"), "# Demo\n").unwrap();
    run_git_with_home(&repo_dir, &home, &["add", "README.md"]);
    run_git_with_home(&repo_dir, &home, &["commit", "-m", "initial"]);

    (
        fs::canonicalize(&repo_dir).unwrap(),
        fs::canonicalize(&home).unwrap(),
    )
}

/// Initialize a fresh Git repository on `main` with an initial commit and an
/// initialized `TaskStore`, returning `(canonical_repo_dir, canonical_home)`.
pub fn init_tasks_repo_with(
    tmp: &TempDir,
    prefix: &str,
    default_branch: Option<&str>,
    checkout_tasks: bool,
) -> (PathBuf, PathBuf) {
    let (repo_dir, home) = init_basic_repo(tmp);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    TaskStore::init(
        &opened,
        &env,
        prefix,
        default_branch,
        &test_sig_env(),
        checkout_tasks,
    )
    .unwrap();
    (repo_dir, home)
}

/// Initialize a fresh Git repository with a checked-out `tasks/` store.
pub fn init_tasks_repo(tmp: &TempDir, prefix: &str) -> (PathBuf, PathBuf) {
    init_tasks_repo_with(tmp, prefix, None, true)
}

/// Create branch `branch` at `base` and check it out in a linked worktree at
/// `<canonical(tmp)>/<name>`, returning the worktree path.
pub fn add_task_worktree(
    repo: &Path,
    tmp: &TempDir,
    name: &str,
    branch: &str,
    base: &str,
) -> PathBuf {
    let wt = fs::canonicalize(tmp.path()).unwrap().join(name);
    run_git(
        repo,
        &["worktree", "add", "-b", branch, wt.to_str().unwrap(), base],
    );
    wt
}

/// Write an executable Git hook script `name` into `hooks_dir`, creating
/// `hooks_dir` if needed, and return its path.
pub fn write_hook(hooks_dir: &Path, name: &str, body: &str) -> PathBuf {
    fs::create_dir_all(hooks_dir).unwrap();
    let p = hooks_dir.join(name);
    write_executable(&p, body);
    p
}

/// Parse all `PID: <pid>` lines emitted by background `tasks run` output.
pub fn parse_bg_pids(stdout: &str) -> Vec<libc::pid_t> {
    stdout
        .lines()
        .filter_map(|line| line.strip_prefix("PID: "))
        .map(|raw| {
            raw.trim()
                .parse::<libc::pid_t>()
                .unwrap_or_else(|e| panic!("invalid PID line in {stdout:?}: {e}"))
        })
        .collect()
}

/// Parse the first `PID: <pid>` line emitted by background `tasks run` output.
pub fn parse_bg_pid(stdout: &str) -> libc::pid_t {
    let pids = parse_bg_pids(stdout);
    assert!(
        !pids.is_empty(),
        "missing 'PID: <num>' line in stdout: {stdout:?}"
    );
    pids[0]
}

/// Prepend `dir` to the inherited `PATH` environment variable without
/// hardcoding host-specific binary directories.
pub fn prepend_path(dir: &Path) -> String {
    match std::env::var("PATH") {
        Ok(orig) if !orig.is_empty() => format!("{}:{orig}", dir.display()),
        _ => dir.display().to_string(),
    }
}

/// Probe whether the filesystem backing `dir` treats ASCII filenames
/// case-insensitively (e.g. default macOS APFS).
pub fn is_case_insensitive_fs(dir: &Path) -> bool {
    let probe_dir = tempfile::Builder::new()
        .prefix(".case-probe-")
        .tempdir_in(dir)
        .expect("create case-sensitivity probe directory");
    let lower = probe_dir.path().join("probe-a");
    let upper = probe_dir.path().join("PROBE-A");
    fs::write(&lower, b"probe").expect("write case-sensitivity probe file");
    fs::symlink_metadata(&upper).is_ok()
}

/// Bare repository + sibling linked worktrees layout:
///   `<container>/.git` (bare repository, `core.bare = true`, default branch `main`)
///   `<container>/main` (linked implementation worktree on `main` with initial commit)
pub struct BareRepoWorktreesLayout {
    pub home: PathBuf,
    pub container: PathBuf,
    pub bare_git: PathBuf,
    pub main_wt: PathBuf,
}

impl BareRepoWorktreesLayout {
    /// Create a bare repository + worktrees layout under `tmp` using
    /// `git worktree add --orphan -b main` (avoiding a throwaway seed repo).
    ///
    /// Configures shared `[user]` identity (`Tester <tester@example.invalid>`)
    /// in `<container>/.git/config` and commits an initial `README.md` on
    /// `main`.
    pub fn new(tmp: &TempDir) -> Self {
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let container = tmp.path().join("bare-container");
        let bare_git = container.join(".git");
        fs::create_dir_all(&bare_git).unwrap();
        run_git_with_home(&bare_git, &home, &["init", "--bare", "-b", "main"]);
        fs::OpenOptions::new()
            .append(true)
            .open(bare_git.join("config"))
            .unwrap()
            .write_all(b"[user]\n\tname = Tester\n\temail = tester@example.invalid\n")
            .unwrap();

        let main_wt = container.join("main");
        run_git_with_home(
            &bare_git,
            &home,
            &[
                "worktree",
                "add",
                "--orphan",
                "-b",
                "main",
                main_wt.to_str().unwrap(),
            ],
        );
        fs::write(main_wt.join("README.md"), "# Bare Demo\n").unwrap();
        run_git_with_home(&main_wt, &home, &["add", "README.md"]);
        run_git_with_home(&main_wt, &home, &["commit", "-m", "initial"]);

        Self {
            home: fs::canonicalize(&home).unwrap(),
            container: fs::canonicalize(&container).unwrap(),
            bare_git: fs::canonicalize(&bare_git).unwrap(),
            main_wt: fs::canonicalize(&main_wt).unwrap(),
        }
    }

    /// Create a bare repository + worktrees layout and initialize its
    /// `TaskStore`.
    pub fn init_tasks(
        tmp: &TempDir,
        prefix: &str,
        default_branch: Option<&str>,
        checkout_tasks: bool,
    ) -> Self {
        let layout = Self::new(tmp);
        let env = clean_env(&layout.home);
        let opened = open_fail_closed(&layout.main_wt, &env, &OpenHooks::default()).unwrap();
        TaskStore::init(
            &opened,
            &env,
            prefix,
            default_branch,
            &test_sig_env(),
            checkout_tasks,
        )
        .unwrap();
        layout
    }
}

/// Build a criss-cross merge history in-process using `gix` plumbing (zero
/// `git` subprocesses) and update `refs/heads/{dest_branch}` and
/// `refs/heads/{task_branch}` to `m_main` and `m_task`, returning
/// `(b_main, b_task, m_main, m_task)`.
///
/// `main_lca_newer` flips which LCA has the newer commit timestamp so `gix`'s
/// single-LCA `merge_base` picks `b_main` vs `b_task` across the two orderings.
///
/// Callers that need the working tree and index synced to `m_main` should reset
/// or check out `dest_branch` afterward.
pub fn build_criss_cross_history(
    repo_dir: &Path,
    dest_branch: &str,
    task_branch: &str,
    main_lca_newer: bool,
) -> (gix::ObjectId, gix::ObjectId, gix::ObjectId, gix::ObjectId) {
    use gix::bstr::BString;
    use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog};
    use gix::refs::{FullName, Target};

    let repo = gix::open(repo_dir).unwrap();
    let empty_tree = gix::ObjectId::empty_tree(repo.object_hash());

    let write_tree = |content: &str| -> gix::ObjectId {
        let mut editor = repo.edit_tree(empty_tree).unwrap();
        let blob_id = repo.write_blob(content.as_bytes()).unwrap().detach();
        editor
            .upsert("f.txt", gix::objs::tree::EntryKind::Blob, blob_id)
            .unwrap();
        editor.write().unwrap().detach()
    };

    let write_commit =
        |tree: gix::ObjectId, parents: &[gix::ObjectId], msg: &str, ts: i64| -> gix::ObjectId {
            let sig = gix::actor::Signature {
                name: "Tester".into(),
                email: "tester@example.invalid".into(),
                time: gix::date::Time::new(ts, 0),
            };
            let commit = gix::objs::Commit {
                tree,
                parents: parents.iter().copied().collect(),
                author: sig.clone(),
                committer: sig,
                encoding: None,
                message: msg.into(),
                extra_headers: Vec::new(),
            };
            repo.write_object(commit).unwrap().detach()
        };

    let base_tree = write_tree("base\n");
    let root = write_commit(base_tree, &[], "root", 1_700_000_000);

    let main_tree = write_tree("main-side\n");
    let task_tree = write_tree("task-side\n");

    let (main_ts, task_ts) = if main_lca_newer {
        (1_700_000_200, 1_700_000_100)
    } else {
        (1_700_000_100, 1_700_000_200)
    };
    let b_main = write_commit(main_tree, &[root], "b_main", main_ts);
    let b_task = write_commit(task_tree, &[root], "b_task", task_ts);
    let m_main = write_commit(main_tree, &[b_main, b_task], "m_main", 1_700_000_300);
    let m_task = write_commit(task_tree, &[b_task, b_main], "m_task", 1_700_000_400);

    let edits = [
        (format!("refs/heads/{dest_branch}"), m_main),
        (format!("refs/heads/{task_branch}"), m_task),
    ]
    .into_iter()
    .map(|(ref_name, oid)| RefEdit {
        change: Change::Update {
            log: LogChange {
                mode: RefLog::AndReference,
                force_create_reflog: false,
                message: BString::from("criss-cross fixture"),
            },
            expected: PreviousValue::Any,
            new: Target::Object(oid),
        },
        name: FullName::try_from(ref_name).unwrap(),
        deref: false,
    });

    let committer = gix::actor::Signature {
        name: "Tester".into(),
        email: "tester@example.invalid".into(),
        time: gix::date::Time::new(1_700_000_400, 0),
    };
    let mut time_buf = gix::date::parse::TimeBuf::default();
    repo.refs
        .transaction()
        .prepare(
            edits,
            gix::lock::acquire::Fail::Immediately,
            gix::lock::acquire::Fail::Immediately,
        )
        .unwrap()
        .commit(Some(committer.to_ref(&mut time_buf)))
        .unwrap();

    (b_main, b_task, m_main, m_task)
}

/// `Write` wrapper that buffers written bytes and invokes `on_trigger` once as
/// soon as the accumulated UTF-8 lossy output contains `trigger`.
pub struct TriggerWriter<F> {
    buf: Vec<u8>,
    trigger: String,
    on_trigger: Option<F>,
}

impl<F> TriggerWriter<F> {
    pub fn new(trigger: impl Into<String>, on_trigger: F) -> Self {
        Self {
            buf: Vec::new(),
            trigger: trigger.into(),
            on_trigger: Some(on_trigger),
        }
    }

    /// Returns `true` if the trigger substring was observed and the callback ran.
    pub fn fired(&self) -> bool {
        self.on_trigger.is_none()
    }

    /// Consume the writer and return the buffered UTF-8 output.
    pub fn into_string(self) -> String {
        String::from_utf8_lossy(&self.buf).into_owned()
    }

    /// Return the buffered bytes written so far.
    pub fn bytes(&self) -> &[u8] {
        &self.buf
    }
}

impl<F: FnOnce()> Write for TriggerWriter<F> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(data);
        if self.on_trigger.is_some() && String::from_utf8_lossy(&self.buf).contains(&self.trigger) {
            if let Some(cb) = self.on_trigger.take() {
                cb();
            }
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Build a POSIX `sh` mock `pi` script that extracts `--session` into
/// `$session` and its JSONL header `"cwd"` into `$wt` (stopping at `--` and
/// preserving `"$@"` intact), then executes `body` under `set -e`.
pub fn mock_pi_session_script(body: &str) -> String {
    format!(
        r#"#!/bin/sh
set -e
session=""
_pi_prev=""
for _pi_arg in "$@"; do
  if [ "$_pi_prev" = "--session" ]; then
    session="$_pi_arg"
    _pi_prev=""
    continue
  fi
  case "$_pi_arg" in
    --) break ;;
    --session) _pi_prev="--session" ;;
  esac
done
wt=""
if [ -n "$session" ] && [ -f "$session" ]; then
  wt=$(sed -n '1s/.*"cwd":"\([^"]*\)".*/\1/p' "$session")
fi
{body}
"#
    )
}

/// Shared isolated repository + mock `pi` launcher test harness.
pub struct TestEnv {
    pub tmp: TempDir,
    pub repo_dir: PathBuf,
    pub bin_dir: PathBuf,
    pub xdg_dir: PathBuf,
}

impl TestEnv {
    pub fn new(prefix: &str) -> Self {
        let tmp = TempDir::new().unwrap();
        let (repo_dir, _) = init_tasks_repo(&tmp, prefix);
        let bin_dir = tmp.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let xdg_dir = tmp.path().join("xdg");
        fs::create_dir_all(xdg_dir.join("tasks")).unwrap();
        let info_dir = repo_dir.join(".git/info");
        fs::create_dir_all(&info_dir).unwrap();
        fs::write(info_dir.join("exclude"), "/tasks/\n/.agent-worktrees/\n").unwrap();

        Self {
            tmp,
            repo_dir,
            bin_dir,
            xdg_dir,
        }
    }

    pub fn write_user_config(&self, yaml: &str) {
        fs::write(self.xdg_dir.join("tasks/config.yml"), yaml).unwrap();
    }

    pub fn install_mock_pi(&self, script: &str) {
        write_executable(&self.bin_dir.join("pi"), script);
    }

    pub fn install_mock_pi_with_session(&self, body: &str) {
        self.install_mock_pi(&mock_pi_session_script(body));
    }

    pub fn path_env(&self) -> String {
        prepend_path(&self.bin_dir)
    }

    pub fn base_cmd(&self, args: &[&str], extra_env: &[(&str, &str)]) -> Command {
        let mut cmd = tasks_cmd(&self.repo_dir, self.tmp.path());
        cmd.args(args)
            .env("XDG_CONFIG_HOME", &self.xdg_dir)
            .env("PATH", self.path_env());
        for &(k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd
    }

    pub fn run_tasks(&self, args: &[&str], extra_env: &[(&str, &str)]) -> (i32, String, String) {
        let out = self
            .base_cmd(args, extra_env)
            .stdin(Stdio::null())
            .output()
            .expect("spawn tasks");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    pub fn run_tasks_stdout_pty(
        &self,
        args: &[&str],
        extra_env: &[(&str, &str)],
    ) -> (i32, String, String) {
        spawn_split_pty(
            self.base_cmd(args, extra_env),
            SplitPtyMode::Stdout,
            24,
            120,
            true,
        )
        .wait_code()
    }

    /// Run `tasks` attached to a combined PTY using `cfg` (preserving ANSI
    /// styling unless `cfg.extra_env` sets `NO_COLOR`), automatically injecting
    /// the fixture's `XDG_CONFIG_HOME` and `PATH` unless listed in
    /// `cfg.remove_env`.
    pub fn run_tasks_in_pty_with_config(
        &self,
        args: &[&str],
        cfg: PtyRunConfig<'_>,
    ) -> (i32, String) {
        let xdg_str = self.xdg_dir.to_string_lossy().into_owned();
        let path_str = self.path_env();
        let mut env_pairs: Vec<(&str, &str)> = Vec::with_capacity(cfg.extra_env.len() + 2);
        if !cfg.remove_env.contains(&"XDG_CONFIG_HOME") {
            env_pairs.push(("XDG_CONFIG_HOME", &xdg_str));
        }
        if !cfg.remove_env.contains(&"PATH") {
            env_pairs.push(("PATH", &path_str));
        }
        env_pairs.extend_from_slice(cfg.extra_env);
        run_tasks_pty_combined(
            &self.repo_dir,
            self.tmp.path(),
            args,
            PtyRunConfig {
                extra_env: &env_pairs,
                ..cfg
            },
        )
    }

    pub fn run_tasks_in_pty(&self, args: &[&str], extra_env: &[(&str, &str)]) -> (i32, String) {
        let mut env_pairs: Vec<(&str, &str)> = Vec::with_capacity(extra_env.len() + 1);
        env_pairs.push(("NO_COLOR", "1"));
        env_pairs.extend_from_slice(extra_env);
        self.run_tasks_in_pty_with_config(args, PtyRunConfig::with_env(&env_pairs))
    }

    pub fn invoke_cli(&self, args: &[&str]) -> (i32, String, String) {
        invoke_cli_with(
            &self.repo_dir,
            args,
            CliOpts {
                xdg: Some(&self.xdg_dir),
                ..CliOpts::piped(self.tmp.path())
            },
        )
    }

    pub fn create_task(&self, title: &str, body: &str) {
        let (code, _, err) = self.invoke_cli(&["create", title, "--body", body]);
        assert_eq!(code, 0, "create {title:?} failed: {err}");
    }

    pub fn task_status(&self, number: usize) -> String {
        let env = clean_env(self.tmp.path());
        let opened = open_fail_closed(&self.repo_dir, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        store.read(number).unwrap().status
    }

    pub fn task_content(&self, number: usize) -> String {
        let env = clean_env(self.tmp.path());
        let opened = open_fail_closed(&self.repo_dir, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        store.read(number).unwrap().content
    }

    pub fn state_dir(&self) -> PathBuf {
        let env = clean_env(self.tmp.path());
        let opened = open_fail_closed(&self.repo_dir, &env, &OpenHooks::default()).unwrap();
        repo_state_dir(&opened.common_dir)
    }
}

// ---------------------------------------------------------------------------
// Test-only default-argument shims delegating to canonical production APIs
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn apply_cleanup(
    cwd: &Path,
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    prefix: &str,
    task_branch_prefix: &str,
    filter_number: Option<usize>,
    sig_env: &SignatureEnv,
    out: &mut dyn Write,
    out_pres: Presentation,
) -> Result<(), String> {
    run_cleanup(
        cwd,
        opened,
        env,
        prefix,
        task_branch_prefix,
        filter_number,
        true,
        sig_env,
        out,
        out_pres,
    )?;
    Ok(())
}

pub fn merge_task(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    store: &mut TaskStore<'_>,
    number: usize,
    custom_worktree: Option<&Path>,
    sig_env: &SignatureEnv,
    out: &mut dyn Write,
) -> Result<(), String> {
    let cwd = opened
        .work_dir
        .as_deref()
        .unwrap_or(opened.common_dir.as_path());
    let mut sink = std::io::sink();
    merge_task_with_presentation_and_cwd(
        opened,
        env,
        store,
        cwd,
        number,
        custom_worktree,
        sig_env,
        out,
        &mut sink,
        Presentation::default(),
        Presentation::default(),
    )
    .map_err(|e| match e {
        WorkflowError::Message(m) | WorkflowError::Exit { message: m, .. } => m,
        WorkflowError::Interrupted(sig) => format!("interrupted by {}", signal_name(sig)),
        WorkflowError::Reported(_) => format!("merge conflict for task {number}"),
    })
}

struct SplitStatusWriter<'a> {
    out: &'a mut dyn Write,
    status_out: &'a mut dyn Write,
}

impl Write for SplitStatusWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        const PREFIX: &[u8] = b"\x1bPtmux;\x1b\x1b]7501;";
        const SUFFIX: &[u8] = b"\x1b\x1b\\\x1b\\";
        let mut rest = buf;
        while let Some(start) = rest.windows(PREFIX.len()).position(|w| w == PREFIX) {
            if start > 0 {
                self.out.write_all(&rest[..start])?;
            }
            let after_prefix = &rest[start + PREFIX.len()..];
            if let Some(end) = after_prefix.windows(SUFFIX.len()).position(|w| w == SUFFIX) {
                let seq_end = start + PREFIX.len() + end + SUFFIX.len();
                self.status_out.write_all(&rest[start..seq_end])?;
                rest = &rest[seq_end..];
            } else {
                self.out.write_all(&rest[start..])?;
                return Ok(buf.len());
            }
        }
        if !rest.is_empty() {
            self.out.write_all(rest)?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.out.flush()?;
        self.status_out.flush()
    }
}

#[allow(clippy::too_many_arguments)]
pub fn launch_parallel_runs(
    cwd: &Path,
    env: &DiscoveryEnv,
    opened: &OpenedRepository,
    store: &TaskStore<'_>,
    numbers: &[usize],
    sig_env: &SignatureEnv,
    opts: ParallelRunOptions<'_>,
    out: &mut dyn Write,
    status_sink: Option<(&mut ProgramStatus, &mut dyn Write)>,
) -> Result<(), ParallelError> {
    match status_sink {
        Some((ps, status_out)) => {
            let mut split = SplitStatusWriter { out, status_out };
            launch_parallel_runs_with_stdout_status(
                cwd,
                env,
                opened,
                store,
                numbers,
                sig_env,
                opts,
                &mut split,
                Some(ps),
            )
        }
        None => launch_parallel_runs_with_stdout_status(
            cwd, env, opened, store, numbers, sig_env, opts, out, None,
        ),
    }
}

pub fn build_status_report(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    store: &TaskStore<'_>,
) -> Result<StatusReport, String> {
    let outcome = build_status_report_with_errors(opened, env, store);
    if !outcome.errors.is_empty() {
        return Err(outcome.errors.join("\n"));
    }
    Ok(outcome.report)
}

pub fn find_task_worktree(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    task_branch_prefix: &str,
    id: &str,
) -> Result<Option<(String, PathBuf)>, String> {
    let (prefix, num_str) = id
        .rsplit_once('-')
        .ok_or_else(|| format!("invalid task id: {id}"))?;
    let number: usize = num_str
        .parse()
        .map_err(|_| format!("invalid task id: {id}"))?;
    let state_dir = repo_state_dir(&opened.common_dir);
    let saved = read_task_session(&state_dir, number)?;
    let cwd = opened
        .work_dir
        .as_deref()
        .unwrap_or(opened.common_dir.as_path());
    Ok(find_checkout(
        opened,
        cwd,
        env,
        prefix,
        task_branch_prefix,
        number,
        None,
        saved.as_ref(),
    )?
    .map(|c| (c.name.unwrap_or_default(), c.work_dir)))
}

pub fn watch_state_collector(state_dir: PathBuf) -> WatchStateCollector {
    WatchStateCollector::with_scope(state_dir, None)
}

pub fn remove_worktree(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    name: &str,
    expected: &ExpectedWorktreePaths,
    expected_head: &HeadInfo,
    discard_ignored: bool,
) -> Result<(), String> {
    let cwd = std::env::current_dir().ok();
    remove_worktree_with_cwd(
        opened,
        env,
        name,
        expected,
        expected_head,
        discard_ignored,
        cwd.as_deref(),
    )
}

#[derive(Debug, PartialEq, Eq)]
pub struct RepoStateSnapshot {
    pub head: String,
    pub refs: String,
    pub index_stage: String,
    pub index_bytes: Option<Vec<u8>>,
    pub worktree_files: BTreeMap<String, Vec<u8>>,
    pub git_dir_entries: Vec<String>,
}

fn collect_worktree_files(
    root: &Path,
    dir: &Path,
    skip_top_level: &[&str],
    out: &mut BTreeMap<String, Vec<u8>>,
) {
    let mut entries: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap()).collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let path = entry.path();
        if dir == root && (name_str == ".git" || skip_top_level.iter().any(|&s| s == name_str)) {
            continue;
        }
        let meta = fs::symlink_metadata(&path).unwrap();
        let rel = path
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        if meta.file_type().is_symlink() {
            let target = fs::read_link(&path).unwrap();
            out.insert(rel, format!("symlink:{}", target.display()).into_bytes());
        } else if meta.file_type().is_dir() {
            collect_worktree_files(root, &path, skip_top_level, out);
        } else {
            out.insert(rel, fs::read(&path).unwrap());
        }
    }
}

/// Capture a deterministic snapshot of a repository checkout's `HEAD`, refs,
/// staged index entries, raw index file bytes, working-tree files, and
/// top-level `<git_dir>` entries so refusal tests can assert zero mutations.
pub fn snapshot_repo_state(checkout_dir: &Path, skip_top_level: &[&str]) -> RepoStateSnapshot {
    let git_dir_raw = run_git(checkout_dir, &["rev-parse", "--git-dir"]);
    let git_dir_path = Path::new(git_dir_raw.trim());
    let git_dir = if git_dir_path.is_absolute() {
        git_dir_path.to_path_buf()
    } else {
        checkout_dir.join(git_dir_path)
    };
    let head = run_git(checkout_dir, &["rev-parse", "--symbolic-full-name", "HEAD"])
        + &run_git(checkout_dir, &["rev-parse", "HEAD"]);
    let refs = run_git(
        checkout_dir,
        &["for-each-ref", "--format=%(refname) %(objectname)"],
    );
    let index_stage = run_git(checkout_dir, &["ls-files", "--stage"]);
    let index_bytes = fs::read(git_dir.join("index")).ok();
    let mut worktree_files = BTreeMap::new();
    collect_worktree_files(
        checkout_dir,
        checkout_dir,
        skip_top_level,
        &mut worktree_files,
    );
    let mut git_dir_entries: Vec<String> = fs::read_dir(&git_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    git_dir_entries.sort();
    RepoStateSnapshot {
        head,
        refs,
        index_stage,
        index_bytes,
        worktree_files,
        git_dir_entries,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::ffi::{OsStr, OsString};

    use super::*;

    fn assert_command_isolated(
        cmd: &Command,
        expected_program: &OsStr,
        expected_cwd: &Path,
        home_dir: &Path,
    ) {
        assert_eq!(cmd.get_program(), expected_program);
        assert_eq!(cmd.get_current_dir(), Some(expected_cwd));

        let envs: HashMap<OsString, Option<OsString>> = cmd
            .get_envs()
            .map(|(k, v)| (k.to_os_string(), v.map(OsStr::to_os_string)))
            .collect();

        assert_eq!(
            envs.get(OsStr::new("HOME")),
            Some(&Some(home_dir.as_os_str().to_os_string()))
        );
        assert_eq!(
            envs.get(OsStr::new("XDG_CONFIG_HOME")),
            Some(&Some(home_dir.join(".config").into_os_string()))
        );
        assert_eq!(
            envs.get(OsStr::new("GIT_CONFIG_NOSYSTEM")),
            Some(&Some(OsString::from("1")))
        );
        assert_eq!(
            envs.get(OsStr::new("GIT_CONFIG_GLOBAL")),
            Some(&Some(OsString::from("/dev/null")))
        );
        assert_eq!(
            envs.get(OsStr::new("GIT_ATTR_NOSYSTEM")),
            Some(&Some(OsString::from("1")))
        );
        for var in SCRUBBED_ENV_VARS {
            assert_eq!(
                envs.get(OsStr::new(var)),
                Some(&None),
                "expected {var} to be removed"
            );
        }
        for required in [
            "GIT_TEMPLATE_DIR",
            "GIT_NAMESPACE",
            "GIT_GRAFT_FILE",
            "GIT_REPLACE_REF_BASE",
            "GIT_NO_REPLACE_OBJECTS",
            "GIT_DEFAULT_HASH",
            "GIT_DEFAULT_REF_FORMAT",
            "PI_CODING_AGENT_DIR",
            "PI_CODING_AGENT_SESSION_DIR",
        ] {
            assert_eq!(
                envs.get(OsStr::new(required)),
                Some(&None),
                "expected {required} to be scrubbed"
            );
        }
    }

    #[test]
    fn isolated_cmd_and_git_cmd_set_isolated_env_and_scrub_host_overrides() {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        let home_dir = tmp.path().join("home");

        let isolated = isolated_cmd("sh", &repo_dir, &home_dir);
        assert_command_isolated(&isolated, OsStr::new("sh"), &repo_dir, &home_dir);

        let git = git_cmd(&repo_dir, &home_dir);
        assert_command_isolated(&git, OsStr::new("git"), &repo_dir, &home_dir);
    }

    #[test]
    fn init_basic_repo_writes_user_identity_to_git_config() {
        let tmp = TempDir::new().unwrap();
        let (repo_dir, home) = init_basic_repo(&tmp);

        assert_eq!(
            run_git_with_home(&repo_dir, &home, &["config", "--local", "user.name"]).trim(),
            "Tester"
        );
        assert_eq!(
            run_git_env(
                &repo_dir,
                &["config", "--local", "user.email"],
                &[("HOME", home.to_str().unwrap())],
            )
            .trim(),
            "tester@example.invalid"
        );
    }

    #[test]
    fn wait_child_exit_kills_and_reaps_child_on_timeout() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exec sleep 30"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let pid = child.id() as libc::pid_t;

        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            wait_child_exit(&mut child, Duration::from_millis(40), "sleep timeout test");
        }));
        assert!(res.is_err(), "expected timeout panic from wait_child_exit");
        assert!(
            !crate::common::pid_alive(pid),
            "timed-out child {pid} must be killed and reaped"
        );
        assert!(
            matches!(child.try_wait(), Ok(Some(_))),
            "timed-out child must already be reaped"
        );
    }

    #[test]
    fn child_guard_terminates_and_reaps_on_drop_and_escalates_to_sigkill() {
        // 1. Default SIGTERM path exits promptly and reaps child.
        let pid_term = {
            let child = Command::new("/bin/sh")
                .args(["-c", "exec sleep 30"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn sleep");
            let pid = child.id() as libc::pid_t;
            let _guard = ChildGuard::with_grace(child, Duration::from_secs(2));
            pid
        };
        assert!(
            !crate::common::pid_alive(pid_term),
            "ChildGuard drop must terminate and reap child {pid_term}"
        );

        // 2. Child ignoring SIGTERM is escalated to SIGKILL after grace and reaped.
        let pid_kill = {
            let mut child = Command::new("/bin/sh")
                .args(["-c", "trap '' TERM; echo ready; exec sleep 30"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn term-ignoring shell");
            let mut ready = [0u8; 6];
            child
                .stdout
                .as_mut()
                .unwrap()
                .read_exact(&mut ready)
                .expect("read ready banner");
            let pid = child.id() as libc::pid_t;
            let _guard = ChildGuard::with_grace(child, Duration::from_millis(60));
            pid
        };
        assert!(
            !crate::common::pid_alive(pid_kill),
            "ChildGuard drop must escalate to SIGKILL and reap child {pid_kill}"
        );
    }

    #[test]
    fn child_guard_try_wait_observes_running_then_reaped_exit() {
        let mut guard = ChildGuard::new(
            Command::new("/bin/sh")
                .args(["-c", "exec sleep 30"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn sleep"),
        );
        assert!(
            guard.try_wait().unwrap().is_none(),
            "running child should report None"
        );
        let pid = guard.pid();
        send_signal(pid, libc::SIGTERM).expect("send SIGTERM");
        let mut status = None;
        wait_until(
            Duration::from_secs(5),
            "ChildGuard::try_wait exit status",
            || {
                status = guard.try_wait().unwrap();
                status.is_some()
            },
        );
        assert!(status.is_some());
        drop(guard);
        assert!(
            !crate::common::pid_alive(pid),
            "reaped child {pid} must no longer be alive"
        );
    }

    #[test]
    fn split_pty_child_drop_terminates_reaps_child_and_joins_readers() {
        let pid = {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", "printf 'hello\\n'; exec sleep 30"]);
            let child = spawn_split_pty(cmd, SplitPtyMode::Stdout, 24, 80, true);
            child.pid()
        };
        assert!(
            !crate::common::pid_alive(pid),
            "dropping SplitPtyChild must terminate and reap child {pid}"
        );
    }

    #[test]
    fn run_cmd_pty_prompt_replies_and_times_out_stalled_child() {
        // 1. Happy path: prompt matches, reply is written, child echoes it and exits 0.
        let mut ok_cmd = Command::new("/bin/sh");
        ok_cmd.args([
            "-c",
            "printf 'Confirm? '; IFS= read -r ans; printf 'GOT:%s\\n' \"$ans\"",
        ]);
        let (code, out) = run_cmd_pty_prompt(
            ok_cmd,
            24,
            80,
            true,
            b"Confirm? ",
            b"yes\n",
            Duration::from_secs(5),
        );
        assert_eq!(code, 0, "out={out:?}");
        assert!(out.contains("GOT:yes"), "out={out:?}");

        // 2. Stalled child times out under non-blocking read and is reaped by ChildGuard.
        let tmp = TempDir::new().unwrap();
        let pid_file = tmp.path().join("stalled.pid");
        let pid_tmp = tmp.path().join("stalled.pid.tmp");
        let mut stall_cmd = Command::new("/bin/sh");
        stall_cmd.args([
            "-c",
            "printf '%s\\n' \"$$\" > \"$1\" && mv \"$1\" \"$2\"; printf 'waiting'; exec sleep 30",
            "sh",
            pid_tmp.to_str().unwrap(),
            pid_file.to_str().unwrap(),
        ]);
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_cmd_pty_prompt(
                stall_cmd,
                24,
                80,
                true,
                b"NEVER_EMITTED",
                b"yes\n",
                Duration::from_millis(120),
            )
        }));
        assert!(
            res.is_err(),
            "expected timeout panic from run_cmd_pty_prompt"
        );
        if let Ok(raw) = fs::read_to_string(&pid_file) {
            if let Ok(pid) = raw.trim().parse::<libc::pid_t>() {
                assert!(
                    !crate::common::pid_alive(pid),
                    "timed-out PTY prompt child {pid} must be reaped"
                );
            }
        }
    }

    #[test]
    fn run_cmd_pty_until_drains_after_signal_and_cleans_up_on_timeout_or_hook_panic() {
        // 1. Drain-after-signal with separate piped stderr captures output emitted after SIGINT.
        let mut drain_cmd = Command::new("/bin/sh");
        drain_cmd.args([
            "-c",
            "trap 'printf \"AFTER_INT\\n\"; exit 0' INT; printf 'ERR_NOTE\\n' >&2; printf 'READY\\n'; while :; do sleep 0.05; done",
        ]);
        let out = run_cmd_pty_until(
            drain_cmd,
            PtyUntilOptions {
                rows: 24,
                cols: 80,
                disable_onlcr: true,
                stdio: PtyStdioMode::StdinStdoutPipedStderr,
                timeout: Duration::from_secs(5),
            },
            b"READY\n",
            |pid| {
                send_signal(pid, libc::SIGINT).expect("send SIGINT");
            },
        );
        assert!(out.status.success(), "status={:?}", out.status);
        assert!(
            out.pty_output.contains("READY\n") && out.pty_output.contains("AFTER_INT\n"),
            "expected post-signal output to drain: {:?}",
            out.pty_output
        );
        assert_eq!(out.stderr, "ERR_NOTE\n");

        // 2. Stalled child that never emits sentinel times out and is reaped.
        let tmp = TempDir::new().unwrap();
        let pid_file = tmp.path().join("until-stalled.pid");
        let pid_tmp = tmp.path().join("until-stalled.pid.tmp");
        let mut stall_cmd = Command::new("/bin/sh");
        stall_cmd.args([
            "-c",
            "printf '%s\\n' \"$$\" > \"$1\" && mv \"$1\" \"$2\"; exec sleep 30",
            "sh",
            pid_tmp.to_str().unwrap(),
            pid_file.to_str().unwrap(),
        ]);
        let timeout_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_cmd_pty_until(
                stall_cmd,
                PtyUntilOptions {
                    rows: 24,
                    cols: 80,
                    disable_onlcr: true,
                    stdio: PtyStdioMode::Combined,
                    timeout: Duration::from_millis(120),
                },
                b"NEVER_SENT",
                |_| {},
            )
        }));
        assert!(timeout_res.is_err(), "expected timeout panic");
        if let Ok(raw) = fs::read_to_string(&pid_file) {
            if let Ok(pid) = raw.trim().parse::<libc::pid_t>() {
                assert!(
                    !crate::common::pid_alive(pid),
                    "timed-out PTY until child {pid} must be reaped"
                );
            }
        }

        // 3. Panic inside on_sentinel still terminates and reaps the child.
        let mut captured_pid = 0;
        let mut panic_cmd = Command::new("/bin/sh");
        panic_cmd.args(["-c", "printf 'GO\\n'; exec sleep 30"]);
        let hook_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_cmd_pty_until(
                panic_cmd,
                PtyUntilOptions {
                    rows: 24,
                    cols: 80,
                    disable_onlcr: true,
                    stdio: PtyStdioMode::Combined,
                    timeout: Duration::from_secs(5),
                },
                b"GO\n",
                |pid| {
                    captured_pid = pid;
                    panic!("simulated hook failure");
                },
            )
        }));
        assert!(hook_res.is_err(), "expected hook panic to propagate");
        assert!(captured_pid > 0);
        assert!(
            !crate::common::pid_alive(captured_pid),
            "hook panic must still reap child {captured_pid}"
        );
    }

    #[test]
    fn permissions_guard_restores_nested_locked_dirs_on_panic() {
        if skip_if_root("permissions_guard_restores_nested_locked_dirs_on_panic") {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let parent = tmp.path().join("locked-parent");
        let child = parent.join("locked-child");
        fs::create_dir_all(&child).unwrap();
        let file = child.join("secret.txt");
        fs::write(&file, "secret\n").unwrap();

        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut perms = PermissionsGuard::new();
            // Lock child first, then parent, so drop must restore parent before child.
            perms.set_mode(&file, 0o000, 0o644);
            perms.set_mode(&child, 0o000, 0o755);
            perms.set_mode(&parent, 0o000, 0o755);
            panic!("simulated assertion failure");
        }));
        assert!(res.is_err());

        assert_eq!(fs::read_to_string(&file).unwrap(), "secret\n");
        tmp.close()
            .expect("TempDir must remove cleanly after unwind");
    }

    #[test]
    fn prepend_path_and_trigger_writer_work_as_expected() {
        let dir = Path::new("/tmp/tasks-test-bin");
        let prepended = prepend_path(dir);
        let first = prepended.split(':').next().unwrap();
        assert_eq!(first, "/tmp/tasks-test-bin");
        assert!(!prepended.ends_with(':'));

        let mut count = 0usize;
        let mut writer = TriggerWriter::new("READY\n", || {
            count += 1;
        });
        assert!(!writer.fired());
        write!(writer, "WAIT\nREA").unwrap();
        assert!(!writer.fired());
        write!(writer, "DY\nMORE READY\n").unwrap();
        assert!(writer.fired());
        assert_eq!(writer.bytes(), b"WAIT\nREADY\nMORE READY\n");
        assert_eq!(writer.into_string(), "WAIT\nREADY\nMORE READY\n");
        assert_eq!(count, 1);
    }

    #[test]
    fn mock_pi_session_script_extracts_session_and_cwd_without_mutating_args() {
        let tmp = TempDir::new().unwrap();
        let session = tmp.path().join("s.jsonl");
        fs::write(
            &session,
            "{\"type\":\"session\",\"version\":3,\"id\":\"id-1\",\"cwd\":\"/tmp/wt-path\"}\n",
        )
        .unwrap();
        let script = tmp.path().join("pi");
        write_executable(
            &script,
            &mock_pi_session_script(
                "printf 'SESSION=%s\\nWT=%s\\nARGC=%s\\n' \"$session\" \"$wt\" \"$#\"",
            ),
        );
        let out = Command::new(&script)
            .args([
                "--session",
                session.to_str().unwrap(),
                "--mode",
                "json",
                "--",
                "--session",
                "/ignored",
            ])
            .output()
            .expect("run mock pi script");
        assert!(out.status.success(), "{:?}", out);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            stdout,
            format!("SESSION={}\nWT=/tmp/wt-path\nARGC=7\n", session.display())
        );
    }

    #[test]
    fn isolated_git_home_is_reused_read_only_outside_out_dir_and_cleaned_up() {
        let first = with_isolated_git_home(Path::to_path_buf);
        let second = with_isolated_git_home(Path::to_path_buf);
        assert_eq!(first, second);
        assert!(
            !first.starts_with(Path::new(env!("OUT_DIR"))),
            "isolated git home {} must live in runtime temp storage, not OUT_DIR",
            first.display()
        );
        let meta = fs::symlink_metadata(&first).unwrap();
        assert!(meta.file_type().is_dir());
        assert_eq!(meta.permissions().mode() & 0o777, 0o500);
        assert!(fs::read_dir(&first).unwrap().next().is_none());

        let worker_home = thread::spawn(|| {
            with_isolated_git_home(|home| {
                let meta = fs::symlink_metadata(home).unwrap();
                assert!(meta.file_type().is_dir());
                assert_eq!(meta.permissions().mode() & 0o777, 0o500);
                assert!(fs::read_dir(home).unwrap().next().is_none());
                home.to_path_buf()
            })
        })
        .join()
        .expect("worker thread join");
        assert_ne!(worker_home, first);
        assert!(
            !worker_home.exists(),
            "worker thread isolated git home {} must be removed on thread exit",
            worker_home.display()
        );
    }

    #[test]
    fn fake_signer_and_verifier_helpers_quote_paths_with_spaces_and_quotes() {
        let tmp = TempDir::new().unwrap();
        let tricky = tmp.path().join("dir with 'quote' and space");
        fs::create_dir(&tricky).unwrap();
        let canon_tricky = fs::canonicalize(&tricky).unwrap();

        let pgp_log = tricky.join("pgp-pwd.log");
        let pgp_script = tricky.join("fake-gpg.sh");
        write_fake_openpgp_signer(
            &pgp_script,
            FakeOpenPgpSignerOpts {
                pwd_log: Some(&pgp_log),
            },
        );
        let pgp_out = Command::new(&pgp_script)
            .current_dir(&tricky)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(pgp_out.status.success(), "{pgp_out:?}");
        assert!(
            String::from_utf8_lossy(&pgp_out.stderr).contains("[GNUPG:] SIG_CREATED "),
            "stderr={:?}",
            String::from_utf8_lossy(&pgp_out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&pgp_out.stdout).contains("-----BEGIN PGP SIGNATURE-----"),
            "stdout={:?}",
            String::from_utf8_lossy(&pgp_out.stdout)
        );
        assert_eq!(
            fs::read_to_string(&pgp_log).unwrap().trim(),
            canon_tricky.to_string_lossy()
        );

        let ssh_key = tricky.join("test.key");
        let ssh_payload = tricky.join("payload.bin");
        fs::write(&ssh_key, b"key").unwrap();
        fs::write(&ssh_payload, b"payload").unwrap();
        let ssh_log = tricky.join("ssh-pwd.log");
        let ssh_script = tricky.join("fake-ssh-sign.sh");
        write_fake_ssh_signer(
            &ssh_script,
            FakeSshSignerOpts {
                pwd_log: Some(&ssh_log),
                mode_log: None,
                require_key_file: true,
            },
        );
        let ssh_out = Command::new(&ssh_script)
            .current_dir(&tricky)
            .args([
                "-Y",
                "sign",
                "-n",
                "git",
                "-f",
                ssh_key.to_str().unwrap(),
                ssh_payload.to_str().unwrap(),
            ])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(ssh_out.status.success(), "{ssh_out:?}");
        assert!(
            fs::read_to_string(tricky.join("payload.bin.sig"))
                .unwrap()
                .contains("-----BEGIN SSH SIGNATURE-----")
        );
        assert_eq!(
            fs::read_to_string(&ssh_log).unwrap().trim(),
            canon_tricky.to_string_lossy()
        );

        let req_file = tricky.join("allowed_signers");
        fs::write(&req_file, b"alice@example.invalid ssh-ed25519 AAAA\n").unwrap();
        let ver_args = tricky.join("ver-args.log");
        let ver_script = tricky.join("fake-ssh-verify.sh");
        write_fake_ssh_verifier(
            &ver_script,
            FakeSshVerifierOpts {
                pwd_log: None,
                args_log: Some(&ver_args),
                mode_log: None,
                require_file: Some("allowed_signers"),
            },
        );
        let fp_out = Command::new(&ver_script)
            .current_dir(&tricky)
            .args(["-Y", "find-principals"])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(fp_out.status.success(), "{fp_out:?}");
        assert_eq!(
            String::from_utf8_lossy(&fp_out.stdout).trim(),
            "alice@example.invalid"
        );
        assert!(
            fs::read_to_string(&ver_args)
                .unwrap()
                .contains("-Y find-principals")
        );
    }
}
