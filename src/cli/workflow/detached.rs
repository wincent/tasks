use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::config::UserConfig;
use crate::discovery::{DiscoveryEnv, OpenedRepository};
use crate::process::signal_name;
use crate::safe_fs::open_regular_truncate;
use crate::state::{ensure_state_dir, repo_state_dir};
use crate::store::{TaskStore, format_id};
use crate::sys;
use crate::terminal::Presentation;
use crate::transactions::SignatureEnv;

use super::WorkflowError;
use super::launch::launch_pi_with_detached;
use super::parallel::{apply_worker_env, prefix_task_error, prevalidate_parallel_launch};
use super::paths::PathFormatter;
use super::sessions::PiSessionDirs;
use super::watch::WatchSignalGuard;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetachedLaunch {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub task_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub topic: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub checkout: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub log: String,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub pid: u32,
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetachedReady {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch: Option<DetachedLaunch>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub exit_code: i32,
}

fn is_zero_i32(v: &i32) -> bool {
    *v == 0
}

pub struct DetachedReadyReporter {
    file: Option<fs::File>,
    sent: bool,
    pub log_path: String,
}

impl DetachedReadyReporter {
    /// Construct a readiness reporter from an already-owned file or descriptor.
    pub fn from_file(file: impl Into<fs::File>, log_path: String) -> Self {
        Self {
            file: Some(file.into()),
            sent: false,
            log_path,
        }
    }

    pub fn is_sent(&self) -> bool {
        self.sent
    }

    pub fn report_success(&mut self, info: DetachedLaunch) -> Result<(), String> {
        if self.sent {
            return Ok(());
        }
        self.sent = true;
        if let Some(mut f) = self.file.take() {
            let msg = DetachedReady {
                ok: true,
                launch: Some(info),
                error: String::new(),
                exit_code: 0,
            };
            let mut line = serde_json::to_string(&msg).map_err(|e| e.to_string())?;
            line.push('\n');
            f.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
            let _ = f.flush();
        }
        Ok(())
    }

    pub fn report_error(&mut self, code: i32, error: &str) {
        if self.sent {
            return;
        }
        self.sent = true;
        if let Some(mut f) = self.file.take() {
            let msg = DetachedReady {
                ok: false,
                launch: None,
                error: error.to_owned(),
                exit_code: if code != 0 { code } else { 1 },
            };
            if let Ok(mut line) = serde_json::to_string(&msg) {
                line.push('\n');
                let _ = f.write_all(line.as_bytes());
                let _ = f.flush();
            }
        }
    }
}

pub struct DetachedRuntime {
    pub ready: DetachedReadyReporter,
    pub log_file: Option<fs::File>,
}

impl DetachedRuntime {
    pub fn switch_log(&mut self, path: &Path) -> Result<(), String> {
        let file = open_regular_truncate(path, 0o600)
            .map_err(|e| format!("open run log {}: {e}", path.display()))?;
        sys::redirect_stderr_to(&file)
            .map_err(|e| format!("redirect stderr to {}: {e}", path.display()))?;
        self.ready.log_path = path.display().to_string();
        self.log_file = Some(file);
        Ok(())
    }
}

fn print_detached_launch(
    out: &mut dyn Write,
    p: Presentation,
    paths: &PathFormatter,
    info: &DetachedLaunch,
) {
    let _ = writeln!(
        out,
        "{}\nTopic: {}\nCheckout: {}\nSession: {}\nLog: {}\nPID: {}",
        p.task(&info.task_id, &info.title, ": "),
        p.inline(&info.topic),
        p.inline(&paths.format(&info.checkout)),
        p.inline(&paths.format(&info.session)),
        p.inline(&paths.format(&info.log)),
        info.pid,
    );
}

#[allow(clippy::too_many_arguments)]
pub fn run_detached_command(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    store: &mut TaskStore<'_>,
    cwd: &Path,
    user_cfg: &UserConfig,
    reporter: DetachedReadyReporter,
    numbers: &[usize],
    model: Option<&str>,
    prompt: Option<&str>,
    custom_worktree: Option<&Path>,
    no_merge: bool,
    sig_env: &SignatureEnv,
    pi_dirs: PiSessionDirs<'_>,
) -> Result<(), WorkflowError> {
    let mut detached = DetachedRuntime {
        ready: reporter,
        log_file: None,
    };
    let state_dir = repo_state_dir(&opened.common_dir);
    if let Err(e) = ensure_state_dir(&state_dir) {
        detached.ready.report_error(1, &e);
        return Err(WorkflowError::Reported(1));
    }

    for &n in numbers {
        let mut sink_out = io::sink();
        let mut sink_err = io::sink();
        let res = launch_pi_with_detached(
            opened,
            env,
            store,
            cwd,
            user_cfg,
            n,
            false,
            model,
            prompt,
            custom_worktree,
            no_merge,
            sig_env,
            pi_dirs,
            &mut sink_out,
            &mut sink_err,
            Presentation::default(),
            Presentation::default(),
            None,
            Some(&mut detached),
        );
        if let Err(e) = res {
            let code = e.exit_code();
            return match e {
                WorkflowError::Interrupted(sig) => {
                    if !detached.ready.is_sent() {
                        detached.ready.report_error(
                            128 + sig,
                            &format!("Pi interrupted: {}", signal_name(sig)),
                        );
                    }
                    Err(WorkflowError::Interrupted(sig))
                }
                WorkflowError::Reported(c) => {
                    if !detached.ready.is_sent() {
                        detached.ready.report_error(c, "background run failed");
                    }
                    Err(WorkflowError::Reported(c))
                }
                WorkflowError::Message(m) | WorkflowError::Exit { message: m, .. } => {
                    if !detached.ready.is_sent() {
                        detached.ready.report_error(code, &m);
                        Err(WorkflowError::Reported(code))
                    } else if let Some(ref mut log_file) = detached.log_file {
                        let _ = writeln!(log_file, "tasks: {m}");
                        let _ = log_file.flush();
                        Err(WorkflowError::Reported(code))
                    } else {
                        Err(WorkflowError::Exit { code, message: m })
                    }
                }
            };
        }
    }
    Ok(())
}

const STARTUP_CANCEL_GRACE: Duration = Duration::from_secs(2);

pub(super) enum DetachedStartError {
    Interrupted(i32),
    Failed { code: i32, message: String },
}

fn wait_child_exit_code(child: &mut Child) -> (i32, Option<String>) {
    match child.wait() {
        Ok(st) if st.success() => (0, None),
        Ok(st) => {
            if let Some(sig) = st.signal() {
                (128 + sig, Some(format!("signal: {}", signal_name(sig))))
            } else {
                let code = st.code().unwrap_or(1);
                (
                    if code != 0 { code } else { 1 },
                    Some(format!("exit status {code}")),
                )
            }
        }
        Err(e) => (1, Some(e.to_string())),
    }
}

fn terminate_startup_child(child: &mut Child) {
    let pgid = child.id();
    sys::signal_process_group(pgid, libc::SIGTERM);
    let deadline = Instant::now() + STARTUP_CANCEL_GRACE;
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => {
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
    sys::signal_process_group(pgid, libc::SIGKILL);
    let _ = child.wait();
}

#[allow(clippy::too_many_arguments)]
pub(super) fn start_detached_worker(
    cwd: &Path,
    env: &DiscoveryEnv,
    sig_env: &SignatureEnv,
    pi_dirs: PiSessionDirs<'_>,
    numbers: &[usize],
    model: Option<&str>,
    prompt: Option<&str>,
    worktree: Option<&Path>,
    no_merge: bool,
    detach: bool,
    signals: Option<&WatchSignalGuard>,
) -> Result<(DetachedLaunch, Option<Child>), DetachedStartError> {
    if let Some(sig) = signals.and_then(WatchSignalGuard::pending_stop_signal) {
        return Err(DetachedStartError::Interrupted(sig));
    }
    let exe = std::env::current_exe().map_err(|e| DetachedStartError::Failed {
        code: 1,
        message: format!("locate tasks executable: {e}"),
    })?;
    start_detached_worker_with_exe(
        &exe, cwd, env, sig_env, pi_dirs, numbers, model, prompt, worktree, no_merge, detach,
        signals,
    )
}

#[allow(clippy::too_many_arguments)]
fn start_detached_worker_with_exe(
    exe: &Path,
    cwd: &Path,
    env: &DiscoveryEnv,
    sig_env: &SignatureEnv,
    pi_dirs: PiSessionDirs<'_>,
    numbers: &[usize],
    model: Option<&str>,
    prompt: Option<&str>,
    worktree: Option<&Path>,
    no_merge: bool,
    detach: bool,
    signals: Option<&WatchSignalGuard>,
) -> Result<(DetachedLaunch, Option<Child>), DetachedStartError> {
    if let Some(sig) = signals.and_then(WatchSignalGuard::pending_stop_signal) {
        return Err(DetachedStartError::Interrupted(sig));
    }
    let (mut read_pipe, write_pipe) = io::pipe().map_err(|e| DetachedStartError::Failed {
        code: 1,
        message: format!("create detached readiness pipe: {e}"),
    })?;
    if signals.is_some() {
        sys::set_nonblocking(&read_pipe, true).map_err(|e| DetachedStartError::Failed {
            code: 1,
            message: format!("configure detached readiness pipe: {e}"),
        })?;
    }
    let write_raw = write_pipe.as_raw_fd();

    let mut cmd = std::process::Command::new(exe);
    cmd.current_dir(cwd);
    cmd.arg(crate::cli::args::DETACHED_COMMAND_NAME);
    cmd.arg(format!("--ready-fd={write_raw}"));
    if no_merge {
        cmd.arg("--no-merge");
    }
    if let Some(m) = model {
        cmd.arg(format!("--model={m}"));
    }
    if let Some(p) = prompt {
        cmd.arg(format!("--prompt={p}"));
    }
    if let Some(wt) = worktree {
        let abs = if wt.is_absolute() {
            wt.to_path_buf()
        } else {
            cwd.join(wt)
        };
        let mut arg = OsString::from("--worktree=");
        arg.push(abs.as_os_str());
        cmd.arg(arg);
    }
    for n in numbers {
        cmd.arg(n.to_string());
    }
    apply_worker_env(&mut cmd, env, sig_env, pi_dirs);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::null());
    cmd.stderr(Stdio::null());

    let mut child =
        sys::spawn_detached_child(cmd, write_pipe).map_err(|e| DetachedStartError::Failed {
            code: 1,
            message: format!("spawn background task runner: {e}"),
        })?;

    const MAX_READY_BYTES: usize = 64 * 1024;
    let mut data = Vec::new();
    if let Some(guard) = signals {
        let sig_r = guard.stop_read_fd();
        let mut buf = [0u8; 4096];
        loop {
            if let Some(sig) = guard.pending_stop_signal() {
                drop(read_pipe);
                terminate_startup_child(&mut child);
                return Err(DetachedStartError::Interrupted(sig));
            }
            let [read_ready, sig_ready] = match sys::poll_readable([read_pipe.as_fd(), sig_r], None)
            {
                Ok(Some(ready)) => ready,
                Ok(None) => continue,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    drop(read_pipe);
                    terminate_startup_child(&mut child);
                    return Err(DetachedStartError::Failed {
                        code: 1,
                        message: format!("read background worker readiness: {err}"),
                    });
                }
            };
            if let Some(sig) = guard.pending_stop_signal() {
                drop(read_pipe);
                terminate_startup_child(&mut child);
                return Err(DetachedStartError::Interrupted(sig));
            }
            if sig_ready {
                if let Some(sig) = guard.drain_stale_stop_wake() {
                    drop(read_pipe);
                    terminate_startup_child(&mut child);
                    return Err(DetachedStartError::Interrupted(sig));
                }
            }
            if read_ready {
                match read_pipe.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if data.len() + n > MAX_READY_BYTES {
                            drop(read_pipe);
                            terminate_startup_child(&mut child);
                            return Err(DetachedStartError::Failed {
                                code: 1,
                                message: "background worker readiness message too large"
                                    .to_string(),
                            });
                        }
                        data.extend_from_slice(&buf[..n]);
                        if data.contains(&b'\n') {
                            break;
                        }
                    }
                    Err(e)
                        if e.kind() == io::ErrorKind::Interrupted
                            || e.kind() == io::ErrorKind::WouldBlock =>
                    {
                        continue;
                    }
                    Err(e) => {
                        drop(read_pipe);
                        terminate_startup_child(&mut child);
                        return Err(DetachedStartError::Failed {
                            code: 1,
                            message: format!("read background worker readiness: {e}"),
                        });
                    }
                }
            }
        }
        drop(read_pipe);
    } else {
        let mut buf = [0u8; 4096];
        loop {
            match read_pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if data.len() + n > MAX_READY_BYTES {
                        drop(read_pipe);
                        terminate_startup_child(&mut child);
                        return Err(DetachedStartError::Failed {
                            code: 1,
                            message: "background worker readiness message too large".to_string(),
                        });
                    }
                    data.extend_from_slice(&buf[..n]);
                    if data.contains(&b'\n') {
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    drop(read_pipe);
                    terminate_startup_child(&mut child);
                    return Err(DetachedStartError::Failed {
                        code: 1,
                        message: format!("read background worker readiness: {e}"),
                    });
                }
            }
        }
        drop(read_pipe);
    }

    let line = String::from_utf8_lossy(&data);
    let trimmed = line.trim();
    if !trimmed.is_empty() {
        if let Ok(ready) = serde_json::from_str::<DetachedReady>(trimmed) {
            if ready.ok {
                let launch = ready.launch.ok_or_else(|| {
                    let _ = child.wait();
                    DetachedStartError::Failed {
                        code: 1,
                        message: "background worker reported readiness without launch details"
                            .to_string(),
                    }
                })?;
                if detach {
                    return Ok((launch, None));
                }
                return Ok((launch, Some(child)));
            }
            let _ = child.wait();
            let msg = if ready.error.is_empty() {
                "background worker failed to start".to_string()
            } else {
                ready.error
            };
            let code = if ready.exit_code != 0 {
                ready.exit_code
            } else {
                1
            };
            return Err(DetachedStartError::Failed { code, message: msg });
        }
    }

    let (code, wait_desc) = wait_child_exit_code(&mut child);
    let exit_code = if code != 0 { code } else { 1 };
    let message = match wait_desc {
        Some(desc) => format!("background worker exited before ready: {desc}"),
        None => "background worker exited before ready".to_string(),
    };
    Err(DetachedStartError::Failed {
        code: exit_code,
        message,
    })
}

/// Spawn detached background worker(s) running `tasks __run-detached` with a
/// readiness pipe, printing the 6-line launch block(s) once ready.
#[allow(clippy::too_many_arguments)]
pub fn launch_detached_background(
    cwd: &Path,
    env: &DiscoveryEnv,
    opened: &OpenedRepository,
    store: &TaskStore<'_>,
    numbers: &[usize],
    sig_env: &SignatureEnv,
    pi_dirs: PiSessionDirs<'_>,
    model: Option<&str>,
    prompt: Option<&str>,
    worktree: Option<&Path>,
    no_merge: bool,
    parallel: bool,
    out: &mut dyn Write,
    out_pres: Presentation,
) -> Result<(), WorkflowError> {
    let paths = PathFormatter::for_env(cwd, env);
    if parallel && numbers.len() > 1 {
        let _ = prevalidate_parallel_launch(cwd, opened, env, store, numbers, sig_env, true)
            .map_err(WorkflowError::Message)?;
        let mut results: Vec<Result<DetachedLaunch, DetachedStartError>> =
            Vec::with_capacity(numbers.len());
        std::thread::scope(|scope| {
            let handles: Vec<_> = numbers
                .iter()
                .map(|&n| {
                    scope.spawn(move || {
                        start_detached_worker(
                            cwd,
                            env,
                            sig_env,
                            pi_dirs,
                            &[n],
                            model,
                            prompt,
                            None,
                            no_merge,
                            true,
                            None,
                        )
                        .map(|(launch, _)| launch)
                    })
                })
                .collect();
            for h in handles {
                results.push(h.join().unwrap_or_else(|_| {
                    Err(DetachedStartError::Failed {
                        code: 1,
                        message: "background worker thread panicked".to_string(),
                    })
                }));
            }
        });
        let mut printed = 0usize;
        let mut errs = Vec::new();
        let mut first_code: Option<i32> = None;
        for (i, res) in results.into_iter().enumerate() {
            match res {
                Ok(info) => {
                    if printed > 0 {
                        let _ = writeln!(out);
                    }
                    print_detached_launch(out, out_pres, &paths, &info);
                    printed += 1;
                }
                Err(DetachedStartError::Failed { code, message }) => {
                    if first_code.is_none() && code != 0 {
                        first_code = Some(code);
                    }
                    let id = format_id(&store.config.prefix, numbers[i]);
                    errs.push(prefix_task_error(&id, &message));
                }
                Err(DetachedStartError::Interrupted(sig)) => {
                    return Err(WorkflowError::Interrupted(sig));
                }
            }
        }
        if !errs.is_empty() {
            return Err(WorkflowError::Exit {
                code: first_code.unwrap_or(1),
                message: errs.join("\n"),
            });
        }
        return Ok(());
    }

    let (info, _) = start_detached_worker(
        cwd, env, sig_env, pi_dirs, numbers, model, prompt, worktree, no_merge, true, None,
    )
    .map_err(|e| match e {
        DetachedStartError::Interrupted(sig) => WorkflowError::Interrupted(sig),
        DetachedStartError::Failed { code, message } => WorkflowError::Exit { code, message },
    })?;
    print_detached_launch(out, out_pres, &paths, &info);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_common::write_executable;
    use std::process::Command;
    use tempfile::TempDir;

    #[test]
    fn detached_ready_reporter_from_file_emits_once_for_file_and_owned_fd() {
        use std::os::fd::OwnedFd;

        // 1. Safe `from_file` works with both `fs::File` and `OwnedFd`, emits one
        //    JSON line, closes the write end, and ignores subsequent reports.
        let (mut r1, w1) = io::pipe().expect("pipe 1");
        let w1_file = fs::File::from(OwnedFd::from(w1));
        let mut rep1 = DetachedReadyReporter::from_file(w1_file, "/tmp/run-1.log".to_string());
        assert!(!rep1.is_sent());
        rep1.report_success(DetachedLaunch {
            task_id: "TST-1".to_string(),
            title: "Safe file reporter".to_string(),
            topic: "main".to_string(),
            checkout: "/tmp/wt".to_string(),
            session: "/tmp/session.jsonl".to_string(),
            log: rep1.log_path.clone(),
            pid: 42,
        })
        .expect("report_success");
        assert!(rep1.is_sent());
        rep1.report_error(1, "should be ignored");
        let mut buf1 = String::new();
        r1.read_to_string(&mut buf1).expect("read success payload");
        let decoded1: DetachedReady = serde_json::from_str(buf1.trim()).expect("decode success");
        assert!(decoded1.ok);
        assert_eq!(decoded1.launch.as_ref().unwrap().task_id, "TST-1");
        assert_eq!(decoded1.launch.as_ref().unwrap().log, "/tmp/run-1.log");

        // `OwnedFd` also converts directly via `impl Into<fs::File>`.
        let (mut r2, w2) = io::pipe().expect("pipe 2");
        let mut rep2 = DetachedReadyReporter::from_file(OwnedFd::from(w2), String::new());
        rep2.report_error(0, "early failure");
        assert!(rep2.is_sent());
        let mut buf2 = String::new();
        r2.read_to_string(&mut buf2).expect("read error payload");
        let decoded2: DetachedReady = serde_json::from_str(buf2.trim()).expect("decode error");
        assert!(!decoded2.ok);
        assert_eq!(decoded2.exit_code, 1);
        assert_eq!(decoded2.error, "early failure");
    }

    #[test]
    fn start_detached_worker_terminates_oversized_ready_payload_without_deadlock() {
        let _lock = crate::sys::SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let tmp = TempDir::new().unwrap();
        let env = DiscoveryEnv::default();
        let sig_env = SignatureEnv::default();
        // Hold enough descriptors open to ensure `--ready-fd` is >= 10 even
        // when this test runs in isolation.
        let _high_fd_pad: Vec<_> = (0..5).map(|_| io::pipe().expect("pad pipe")).collect();

        for use_signals in [false, true] {
            let pid_file = tmp.path().join(format!("worker-{use_signals}.pid"));
            let script_path = tmp.path().join(format!("noisy-worker-{use_signals}.sh"));
            // Ignore SIGPIPE so the worker stays alive after the parent closes
            // `read_pipe` and writes >64 KiB (1 MiB) without a newline so it
            // blocks on the OS pipe buffer unless `read_pipe` is closed and the
            // child process group is terminated before waiting. Write via
            // `/dev/fd/$fd` rather than `>&$fd` because POSIX `sh`/`dash` only
            // accepts single-digit descriptors (0-9) in `>&N` redirections, and
            // parallel tests can allocate readiness pipes with fd >= 10.
            let script = format!(
                "#!/bin/sh\n\
                 trap '' PIPE\n\
                 fd=\"\"\n\
                 for arg in \"$@\"; do\n\
                     case \"$arg\" in\n\
                         --ready-fd=*) fd=\"${{arg#--ready-fd=}}\" ;;\n\
                     esac\n\
                 done\n\
                 printf '%s\\n' \"$$\" > '{}'\n\
                 dd if=/dev/zero bs=4096 count=256 > \"/dev/fd/$fd\" 2>/dev/null\n\
                 sleep 30\n",
                pid_file.display()
            );
            write_executable(&script_path, &script);

            let guard = if use_signals {
                Some(WatchSignalGuard::install().expect("install signal guard"))
            } else {
                None
            };
            let start = Instant::now();
            let res = start_detached_worker_with_exe(
                &script_path,
                tmp.path(),
                &env,
                &sig_env,
                Default::default(),
                &[1],
                None,
                None,
                None,
                false,
                true,
                guard.as_ref(),
            );
            let elapsed = start.elapsed();
            drop(guard);

            assert!(
                elapsed < Duration::from_secs(5),
                "use_signals={use_signals}: start_detached_worker took too long ({elapsed:?})"
            );
            match res {
                Err(DetachedStartError::Failed { code, message }) => {
                    assert_eq!(code, 1, "use_signals={use_signals}: message={message}");
                    assert!(
                        message.contains("readiness message too large"),
                        "use_signals={use_signals}: unexpected message {message:?}"
                    );
                }
                Err(DetachedStartError::Interrupted(sig)) => {
                    panic!("use_signals={use_signals}: unexpected interruption {sig}");
                }
                Ok(_) => {
                    panic!(
                        "use_signals={use_signals}: expected error for oversized readiness payload"
                    );
                }
            }

            let pid_text = fs::read_to_string(&pid_file).expect("worker pid file written");
            let pid: libc::pid_t = pid_text.trim().parse().expect("valid worker pid");
            assert!(
                !crate::test_common::pid_alive(pid),
                "use_signals={use_signals}: worker pid {pid} should be terminated and reaped"
            );
        }
    }

    #[test]
    fn wait_child_exit_code_handles_success_exit_status_and_signal_and_early_worker_exit() {
        let mut ok_child = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        assert_eq!(wait_child_exit_code(&mut ok_child), (0, None));

        let mut fail_child = Command::new("/bin/sh")
            .args(["-c", "exit 7"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        assert_eq!(
            wait_child_exit_code(&mut fail_child),
            (7, Some("exit status 7".to_string()))
        );

        let mut sig_child = Command::new("/bin/sh")
            .args(["-c", "kill -9 $$"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let (code, desc) = wait_child_exit_code(&mut sig_child);
        assert_eq!(code, 128 + libc::SIGKILL);
        assert!(
            desc.as_deref().is_some_and(|d| d.starts_with("signal: ")),
            "desc={desc:?}"
        );

        // Also exercise the live caller path in start_detached_worker_with_exe when the
        // worker exits before writing anything to --ready-fd.
        let tmp = TempDir::new().unwrap();
        let script = tmp.path().join("early-exit.sh");
        write_executable(&script, "#!/bin/sh\nexit 42\n");
        let res = start_detached_worker_with_exe(
            &script,
            tmp.path(),
            &DiscoveryEnv::default(),
            &SignatureEnv::default(),
            Default::default(),
            &[1],
            None,
            None,
            None,
            false,
            true,
            None,
        );
        match res {
            Err(DetachedStartError::Failed { code, message }) => {
                assert_eq!(code, 42);
                assert!(
                    message.contains("background worker exited before ready: exit status 42"),
                    "{message}"
                );
            }
            Err(DetachedStartError::Interrupted(sig)) => {
                panic!("unexpected interruption {sig}");
            }
            Ok(_) => panic!("expected early-exit failure"),
        }
    }

    #[test]
    fn start_detached_worker_with_exe_forwards_and_scrubs_pi_coding_agent_dir() {
        let tmp = TempDir::new().unwrap();
        let env = DiscoveryEnv::default();
        let sig_env = SignatureEnv::default();
        let custom_dir = tmp.path().join("custom-pi-agent");
        let rel_session_dir = Path::new("link/../rel-pi-sessions");

        // Mock `__run-detached` script that records whether `PI_CODING_AGENT_DIR`
        // and `PI_CODING_AGENT_SESSION_DIR` are forwarded or scrubbed BEFORE
        // emitting readiness, eliminating any race between capture writes and
        // parent return. Write via `/dev/fd/$fd` rather than `>&$fd` so
        // multi-digit inherited fds (>= 10) work under `dash` (`/bin/sh` on
        // Debian/Ubuntu).
        let script = tmp.path().join("capture-worker.sh");
        write_executable(
            &script,
            r#"#!/bin/sh
set -e
fd=""
out=""
for arg in "$@"; do
    case "$arg" in
        --ready-fd=*) fd="${arg#--ready-fd=}" ;;
        --prompt=*) out="${arg#--prompt=}" ;;
    esac
done
if [ "${PI_CODING_AGENT_DIR+set}" = "set" ]; then
    printf 'SET=%s\n' "$PI_CODING_AGENT_DIR" > "$out"
else
    printf 'UNSET\n' > "$out"
fi
if [ "${PI_CODING_AGENT_SESSION_DIR+set}" = "set" ]; then
    printf 'SESSION_SET=%s\n' "$PI_CODING_AGENT_SESSION_DIR" >> "$out"
else
    printf 'SESSION_UNSET\n' >> "$out"
fi
printf '{"ok":true,"launch":{"task_id":"TST-1","title":"Capture","pid":%s}}\n' "$$" > "/dev/fd/$fd"
"#,
        );

        // Hold enough descriptors open to ensure `--ready-fd` is >= 10 even
        // when this test runs in isolation.
        let _high_fd_pad: Vec<_> = (0..5).map(|_| io::pipe().expect("pad pipe")).collect();

        for (detach, label) in [(true, "background"), (false, "parallel")] {
            let cap_some = tmp.path().join(format!("cap-{label}-some.txt"));
            let cap_some_str = cap_some.to_string_lossy().into_owned();
            let (launch_some, child_some) = start_detached_worker_with_exe(
                &script,
                tmp.path(),
                &env,
                &sig_env,
                PiSessionDirs {
                    agent_dir: Some(&custom_dir),
                    session_dir: Some(rel_session_dir),
                },
                &[1],
                None,
                Some(&cap_some_str),
                None,
                false,
                detach,
                None,
            )
            .unwrap_or_else(|e| match e {
                DetachedStartError::Failed { code, message } => {
                    panic!("{label} Some(dir) failed ({code}): {message}")
                }
                DetachedStartError::Interrupted(sig) => {
                    panic!("{label} Some(dir) interrupted ({sig})")
                }
            });
            if let Some(mut c) = child_some {
                assert!(c.wait().unwrap().success());
            } else {
                assert!(detach, "expected Child handle when detach=false");
                assert_eq!(launch_some.task_id, "TST-1");
            }
            assert_eq!(
                fs::read_to_string(&cap_some).unwrap(),
                format!(
                    "SET={}\nSESSION_SET={}\n",
                    custom_dir.display(),
                    rel_session_dir.display()
                ),
                "{label}: expected explicit PI_CODING_AGENT_DIR and PI_CODING_AGENT_SESSION_DIR to be forwarded"
            );

            let cap_none = tmp.path().join(format!("cap-{label}-none.txt"));
            let cap_none_str = cap_none.to_string_lossy().into_owned();
            let (launch_none, child_none) = start_detached_worker_with_exe(
                &script,
                tmp.path(),
                &env,
                &sig_env,
                Default::default(),
                &[1],
                None,
                Some(&cap_none_str),
                None,
                false,
                detach,
                None,
            )
            .unwrap_or_else(|e| match e {
                DetachedStartError::Failed { code, message } => {
                    panic!("{label} None failed ({code}): {message}")
                }
                DetachedStartError::Interrupted(sig) => {
                    panic!("{label} None interrupted ({sig})")
                }
            });
            if let Some(mut c) = child_none {
                assert!(c.wait().unwrap().success());
            } else {
                assert!(detach, "expected Child handle when detach=false");
                assert_eq!(launch_none.task_id, "TST-1");
            }
            assert_eq!(
                fs::read_to_string(&cap_none).unwrap(),
                "UNSET\nSESSION_UNSET\n",
                "{label}: expected Pi directory overrides to be scrubbed when None"
            );
        }
    }
}
