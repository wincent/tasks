use std::cell::Cell;
use std::collections::HashSet;
use std::fs;
use std::io::{Cursor, Read};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::io::FromRawFd;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, UNIX_EPOCH};

use tasks::cli::workflow::{
    PARALLEL_TERMINATE_GRACE, ParallelError, ParallelRunOptions, TaskSessionRecord, WATCH_ENTER,
    WATCH_LEAVE, WATCH_POLL_INTERVAL, WatchWaitEvent, launch_parallel_runs, run_lock_path,
    run_log_path, watch_status_scoped_with_clock, write_task_session,
};
use tasks::cli::{CliContext, run_cli};
use tasks::discovery::{DiscoveryEnv, OpenHooks, open_fail_closed};
use tasks::query::format_utc_rfc3339_nano;
use tasks::state::{StateLock, repo_state_dir};
use tasks::store::{TaskStore, with_status};
use tasks::terminal::{Presentation, ProgramStatus};
use tasks::transactions::SignatureEnv;
use tempfile::TempDir;

struct PidGuard(Vec<libc::pid_t>);

impl Drop for PidGuard {
    fn drop(&mut self) {
        for &pid in &self.0 {
            if pid > 0 {
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.com")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("git invocation");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn clean_env(home: &Path) -> DiscoveryEnv {
    DiscoveryEnv {
        home: Some(home.to_path_buf()),
        git_config_nosystem: true,
        git_config_global: Some(home.join(".nonexistent-gitconfig")),
        ..Default::default()
    }
}

fn test_sig_env() -> SignatureEnv {
    SignatureEnv {
        author_name: Some("Tester".to_string()),
        author_email: Some("tester@example.com".to_string()),
        committer_name: Some("Tester".to_string()),
        committer_email: Some("tester@example.com".to_string()),
        fallback_unix_secs: 1_700_000_000,
        ..Default::default()
    }
}

fn invoke_piped(cwd: &Path, home: &Path, argv: &[&str]) -> (i32, String, String) {
    let args: Vec<String> = argv.iter().map(|s| (*s).to_owned()).collect();
    let mut stdin = Cursor::new(Vec::<u8>::new());
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut ctx = CliContext {
        cwd: cwd.to_path_buf(),
        env: clean_env(home),
        sig_env: test_sig_env(),
        xdg_config_home: None,
        stdin_is_tty: false,
        stdout_is_tty: false,
        stderr_is_tty: false,
        stdout_columns: 0,
        stderr_columns: 0,
        tmux: None,
        term: Some("xterm-256color".to_string()),
        no_color: None,
        terminal_status_env: None,
        stdin: Some(&mut stdin),
        stdout: &mut stdout,
        stderr: &mut stderr,
    };
    let code = run_cli(&args, &mut ctx);
    (
        code,
        String::from_utf8_lossy(&stdout).into_owned(),
        String::from_utf8_lossy(&stderr).into_owned(),
    )
}

fn init_tasks_repo(tmp: &TempDir, prefix: &str) -> PathBuf {
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    fs::write(repo_dir.join("README.md"), "# Demo\n").unwrap();
    run_git(&repo_dir, &["add", "README.md"]);
    run_git(&repo_dir, &["commit", "-m", "initial"]);

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    TaskStore::init(&opened, &env, prefix, None, &test_sig_env(), true).unwrap();
    drop(opened);
    let info_dir = repo_dir.join(".git/info");
    fs::create_dir_all(&info_dir).unwrap();
    fs::write(info_dir.join("exclude"), "/tasks/\n/.agent-worktrees/\n").unwrap();
    fs::canonicalize(&repo_dir).unwrap()
}

fn create_task(repo_dir: &Path, home: &Path, title: &str, body: &str) {
    let (code, _, err) = invoke_piped(repo_dir, home, &["create", title, "--body", body]);
    assert_eq!(code, 0, "create failed: {err}");
}

fn set_task_status(repo_dir: &Path, home: &Path, number: usize, status: &str) {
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

fn open_pty_pair(cols: u16, rows: u16) -> (fs::File, fs::File) {
    let mut master: libc::c_int = -1;
    let mut slave: libc::c_int = -1;
    let ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &ws as *const libc::winsize as *mut libc::winsize,
        )
    };
    assert_eq!(rc, 0, "openpty failed: {}", std::io::Error::last_os_error());
    for fd in [master, slave] {
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags >= 0 {
                libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }
    }
    unsafe { (fs::File::from_raw_fd(master), fs::File::from_raw_fd(slave)) }
}

fn write_executable(path: &Path, script: &str) {
    fs::write(path, script).unwrap();
    let mut perms = fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).unwrap();
}

/// Regression test for TASKS-320 bug 1 & bug 2:
/// A mock worker prints noisy stdout and `nono` stderr banners, spawns a
/// detached `sleep 30` grandchild that inherits BOTH stdout and stderr, and
/// exits immediately. `launch_parallel_runs` must return promptly once the
/// workers exit (never hanging on pipe EOF), capture output into `run-<N>.log`
/// (mode 0600), and keep terminal stdout/stderr free of worker noise.
#[test]
fn test_parallel_detached_grandchild_holding_stdout_does_not_hang() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_tasks_repo(&tmp, "EXAMPLE");
    create_task(&repo_dir, tmp.path(), "First task", "body 1");
    create_task(&repo_dir, tmp.path(), "Second task", "body 2");
    set_task_status(&repo_dir, tmp.path(), 1, "merged");
    set_task_status(&repo_dir, tmp.path(), 2, "closed");

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);

    let pid_dir = tmp.path().join("pids");
    fs::create_dir(&pid_dir).unwrap();
    let pid_dir_ref = &pid_dir;

    let builder = move |n: usize, _log: &Path| -> Result<Command, String> {
        let pid_file = pid_dir_ref.join(format!("grandchild-{n}.pid"));
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            &format!(
                "echo 'worker-{n}-stdout-line'; \
                 echo 'nono: capability banner for task {n}' >&2; \
                 sleep 30 & \
                 echo $! > {:?}; \
                 exit 0",
                pid_file
            ),
        ]);
        Ok(cmd)
    };

    let mut out = Vec::new();
    let mut status_out = Vec::new();
    let mut ps = ProgramStatus::new(true, "/tmp/tmux-1000/default,1,0", "tmux-256color");

    let start = Instant::now();
    let res = launch_parallel_runs(
        &repo_dir,
        &env,
        &opened,
        &store,
        &[1, 2],
        &test_sig_env(),
        ParallelRunOptions {
            interactive_watch: false,
            presentation: Presentation::default(),
            terminate_grace: PARALLEL_TERMINATE_GRACE,
            install_signals: false,
            build_worker_cmd: Some(&builder),
            check_pi_on_path: false,
            ..Default::default()
        },
        &mut out,
        Some((&mut ps, &mut status_out)),
    );
    let elapsed = start.elapsed();

    // Collect and guard grandchild PIDs so they are always killed on test exit.
    let mut guard = PidGuard(Vec::new());
    for n in [1usize, 2] {
        let pid_str = fs::read_to_string(pid_dir.join(format!("grandchild-{n}.pid"))).unwrap();
        let pid: libc::pid_t = pid_str.trim().parse().unwrap();
        guard.0.push(pid);
    }

    assert!(res.is_ok(), "launch_parallel_runs failed: {res:?}");
    assert!(
        elapsed < Duration::from_secs(5),
        "launch_parallel_runs hung waiting for detached sleep grandchild: took {elapsed:?}"
    );

    // Confirm at least one grandchild is STILL alive holding run-<N>.log open,
    // proving we returned without waiting for pipe/FD EOF.
    assert!(
        guard
            .0
            .iter()
            .any(|&pid| unsafe { libc::kill(pid, 0) == 0 }),
        "expected detached sleep grandchildren to still be alive after worker exit"
    );

    let out_str = String::from_utf8(out).unwrap();
    assert_eq!(
        out_str,
        "EXAMPLE-1  merged  First task\nEXAMPLE-2  closed  Second task\n"
    );
    assert!(!out_str.contains("nono: capability banner"));
    assert!(!out_str.contains("worker-1-stdout-line"));

    let status_str = String::from_utf8(status_out).unwrap();
    assert!(
        status_str.contains("7501;state=working:") && status_str.contains("7501;state=done:"),
        "expected working -> done OSC 7501, got: {status_str:?}"
    );

    // Verify per-task log files captured both stdout and stderr with mode 0600.
    for n in [1usize, 2] {
        let log_path = run_log_path(&state_dir, n);
        let meta = fs::symlink_metadata(&log_path).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(meta.permissions().mode() & 0o077, 0);
        let log_text = fs::read_to_string(&log_path).unwrap();
        assert!(log_text.contains(&format!("worker-{n}-stdout-line")));
        assert!(log_text.contains(&format!("nono: capability banner for task {n}")));
    }
}

/// Tests Go-parity summary ordering, blocked/failed diagnostics, exit code
/// preservation, partial startup failure, and all-startup failure.
#[test]
fn test_parallel_summary_statuses_reasons_exit_codes_and_startup_failures() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_tasks_repo(&tmp, "EXAMPLE");
    create_task(&repo_dir, tmp.path(), "First", "1");
    create_task(&repo_dir, tmp.path(), "Second", "2");
    create_task(&repo_dir, tmp.path(), "Third", "3");

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);

    // 1. CLI order [3, 1, 2] with merged / done / closed and no Log: on success.
    set_task_status(&repo_dir, tmp.path(), 3, "merged");
    set_task_status(&repo_dir, tmp.path(), 1, "done");
    set_task_status(&repo_dir, tmp.path(), 2, "closed");
    let ok_worker = |_n: usize, _log: &Path| -> Result<Command, String> {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", "exit 0"]);
        Ok(c)
    };
    let mut out = Vec::new();
    launch_parallel_runs(
        &repo_dir,
        &env,
        &opened,
        &store,
        &[3, 1, 2],
        &test_sig_env(),
        ParallelRunOptions {
            install_signals: false,
            build_worker_cmd: Some(&ok_worker),
            check_pi_on_path: false,
            ..Default::default()
        },
        &mut out,
        None,
    )
    .unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "EXAMPLE-3  merged  Third\nEXAMPLE-1  done  First\nEXAMPLE-2  closed  Second\n"
    );

    // 2. Worker 2 exits with code 3 + blocked status + multi-line claim reason.
    set_task_status(&repo_dir, tmp.path(), 1, "merged");
    set_task_status(&repo_dir, tmp.path(), 2, "blocked");
    write_task_session(
        &state_dir,
        2,
        &TaskSessionRecord {
            worktree: "/wt/2".to_string(),
            reason: "Needs attention: tests failed\nSee details below".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    let exit3_worker = |n: usize, _log: &Path| -> Result<Command, String> {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", if n == 2 { "exit 3" } else { "exit 0" }]);
        Ok(c)
    };
    let mut out = Vec::new();
    let mut status_out = Vec::new();
    let mut ps = ProgramStatus::new(true, "/tmp/tmux-1,1,0", "tmux-256color");
    let err = launch_parallel_runs(
        &repo_dir,
        &env,
        &opened,
        &store,
        &[1, 2],
        &test_sig_env(),
        ParallelRunOptions {
            install_signals: false,
            build_worker_cmd: Some(&exit3_worker),
            check_pi_on_path: false,
            ..Default::default()
        },
        &mut out,
        Some((&mut ps, &mut status_out)),
    )
    .unwrap_err();
    match err {
        ParallelError::Exit { code, message } => {
            assert_eq!(code, 3, "must preserve worker exit code 3: {message}");
            assert!(message.contains("EXAMPLE-2 blocked"));
            assert!(message.contains(&run_log_path(&state_dir, 2).display().to_string()));
        }
        other => panic!("unexpected error: {other:?}"),
    }
    let out_str = String::from_utf8(out).unwrap();
    let log2 = run_log_path(&state_dir, 2).display().to_string();
    let log1 = run_log_path(&state_dir, 1).display().to_string();
    assert_eq!(
        out_str,
        format!(
            "EXAMPLE-1  merged  First\nEXAMPLE-2  blocked  Second\n  Log: {log2}\n  Needs attention: tests failed\nSee details below\n"
        )
    );
    assert!(!out_str.contains(&log1));
    let status_str = String::from_utf8(status_out).unwrap();
    assert!(status_str.contains("7501;state=working:") && status_str.contains("7501;state=error:"));

    // 3. Worker 2 exits 0 but task is still blocked -> exits 1 with Log:.
    let mut out = Vec::new();
    let err = launch_parallel_runs(
        &repo_dir,
        &env,
        &opened,
        &store,
        &[1, 2],
        &test_sig_env(),
        ParallelRunOptions {
            install_signals: false,
            build_worker_cmd: Some(&ok_worker),
            check_pi_on_path: false,
            ..Default::default()
        },
        &mut out,
        None,
    )
    .unwrap_err();
    assert!(matches!(err, ParallelError::Exit { code: 1, .. }));
    let out_str = String::from_utf8(out).unwrap();
    assert!(out_str.contains("EXAMPLE-2  blocked  Second\n  Log: "));

    // 4. Worker 2 crashes non-zero (exit 7) without setting blocked -> prints `failed` + Log: + code 7.
    set_task_status(&repo_dir, tmp.path(), 2, "active");
    write_task_session(
        &state_dir,
        2,
        &TaskSessionRecord {
            worktree: "/wt/2".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    let exit7_worker = |n: usize, _log: &Path| -> Result<Command, String> {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", if n == 2 { "exit 7" } else { "exit 0" }]);
        Ok(c)
    };
    let mut out = Vec::new();
    let err = launch_parallel_runs(
        &repo_dir,
        &env,
        &opened,
        &store,
        &[1, 2],
        &test_sig_env(),
        ParallelRunOptions {
            install_signals: false,
            build_worker_cmd: Some(&exit7_worker),
            check_pi_on_path: false,
            ..Default::default()
        },
        &mut out,
        None,
    )
    .unwrap_err();
    assert!(matches!(err, ParallelError::Exit { code: 7, .. }));
    assert_eq!(
        String::from_utf8(out).unwrap(),
        format!("EXAMPLE-1  merged  First\nEXAMPLE-2  failed  Second\n  Log: {log2}\n")
    );

    // 5. Partial startup failure (symlink planted at run-2.log): healthy tasks 1 and 3 still run.
    set_task_status(&repo_dir, tmp.path(), 3, "merged");
    let _ = fs::remove_file(run_log_path(&state_dir, 2));
    let decoy = tmp.path().join("decoy.txt");
    fs::write(&decoy, "do-not-truncate").unwrap();
    symlink(&decoy, run_log_path(&state_dir, 2)).unwrap();

    let mut out = Vec::new();
    let mut status_out = Vec::new();
    let mut ps = ProgramStatus::new(true, "/tmp/tmux-1,1,0", "tmux-256color");
    let err = launch_parallel_runs(
        &repo_dir,
        &env,
        &opened,
        &store,
        &[1, 2, 3],
        &test_sig_env(),
        ParallelRunOptions {
            install_signals: false,
            build_worker_cmd: Some(&ok_worker),
            check_pi_on_path: false,
            ..Default::default()
        },
        &mut out,
        Some((&mut ps, &mut status_out)),
    )
    .unwrap_err();
    assert!(matches!(err, ParallelError::Exit { code: 1, .. }));
    assert_eq!(fs::read_to_string(&decoy).unwrap(), "do-not-truncate");
    let out_str = String::from_utf8(out).unwrap();
    assert!(out_str.contains("EXAMPLE-1  merged  First\n"));
    assert!(out_str.contains("EXAMPLE-2  failed  Second\n  open run log"));
    assert!(out_str.contains("EXAMPLE-3  merged  Third\n"));
    let status_str = String::from_utf8(status_out).unwrap();
    assert!(status_str.contains("7501;state=working:") && status_str.contains("7501;state=error:"));

    // 6. All tasks fail startup -> exits immediately WITHOUT entering watch view.
    let _ = fs::remove_file(run_log_path(&state_dir, 1));
    symlink(&decoy, run_log_path(&state_dir, 1)).unwrap();
    let mut out = Vec::new();
    let mut status_out = Vec::new();
    let mut ps = ProgramStatus::new(true, "/tmp/tmux-1,1,0", "tmux-256color");
    let err = launch_parallel_runs(
        &repo_dir,
        &env,
        &opened,
        &store,
        &[1, 2],
        &test_sig_env(),
        ParallelRunOptions {
            interactive_watch: true,
            presentation: Presentation::new(true, Some("1"), Some("xterm-256color"), 120),
            install_signals: false,
            build_worker_cmd: Some(&ok_worker),
            check_pi_on_path: false,
            ..Default::default()
        },
        &mut out,
        Some((&mut ps, &mut status_out)),
    )
    .unwrap_err();
    assert!(matches!(err, ParallelError::Exit { code: 1, .. }));
    let out_str = String::from_utf8(out).unwrap();
    assert!(!out_str.contains(WATCH_ENTER) && !out_str.contains(WATCH_LEAVE));
    let status_str = String::from_utf8(status_out).unwrap();
    assert!(status_str.contains("7501;state=working:") && status_str.contains("7501;state=error:"));
}

/// Preflight errors (missing task, missing `pi` on PATH) fail fast without
/// spawning workers or emitting OSC 7501.
#[test]
fn test_parallel_preflight_missing_task_and_missing_pi_emit_no_osc7501() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_tasks_repo(&tmp, "EXAMPLE");
    create_task(&repo_dir, tmp.path(), "One", "1");
    create_task(&repo_dir, tmp.path(), "Two", "2");

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();

    // 1. Missing task 999 -> fails before spawning or emitting OSC 7501.
    let spawn_called = Cell::new(false);
    let builder = |_: usize, _: &Path| -> Result<Command, String> {
        spawn_called.set(true);
        Ok(Command::new("/bin/true"))
    };
    let mut out = Vec::new();
    let mut status_out = Vec::new();
    let mut ps = ProgramStatus::new(true, "/tmp/tmux-1,1,0", "tmux-256color");
    let err = launch_parallel_runs(
        &repo_dir,
        &env,
        &opened,
        &store,
        &[1, 999],
        &test_sig_env(),
        ParallelRunOptions {
            install_signals: false,
            build_worker_cmd: Some(&builder),
            check_pi_on_path: false,
            ..Default::default()
        },
        &mut out,
        Some((&mut ps, &mut status_out)),
    )
    .unwrap_err();
    assert!(matches!(err, ParallelError::Exit { code: 1, .. }));
    assert!(
        !spawn_called.get(),
        "must not spawn workers on preflight err"
    );
    assert!(status_out.is_empty(), "must not emit OSC 7501 on preflight");

    // 2. Missing `pi` on PATH via real binary -> fails fast with exact message.
    let empty_bin = tmp.path().join("empty-bin");
    fs::create_dir(&empty_bin).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_tasks"))
        .args(["run", "--parallel", "1", "2"])
        .current_dir(&repo_dir)
        .env("HOME", tmp.path())
        .env("PATH", &empty_bin)
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.com")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", tmp.path().join(".no-gitconfig"))
        .env("TMUX", "/tmp/tmux-1,1,0")
        .env("TERM", "tmux-256color")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("pi executable not found on PATH"),
        "stderr = {stderr:?}"
    );
    assert!(!stdout.contains("7501;") && !stderr.contains("7501;"));
}

/// Scoped watch view shows only launched tasks, hides unrelated active tasks,
/// keeps completed launched tasks visible until all workers exit, and puts the
/// final summary strictly AFTER `WATCH_LEAVE`.
#[test]
fn test_parallel_scoped_watch_view_hides_unrelated_and_keeps_completed() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_tasks_repo(&tmp, "EXAMPLE");
    create_task(&repo_dir, tmp.path(), "Launched one", "1");
    create_task(&repo_dir, tmp.path(), "Launched two", "2");
    create_task(&repo_dir, tmp.path(), "Unrelated active task", "3");

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);
    fs::create_dir_all(&state_dir).unwrap();

    let t0 = UNIX_EPOCH + Duration::from_secs(1_775_037_600);
    let make_session = |n: usize, extra_line: Option<&str>| {
        let sf = tmp.path().join(format!("s{n}.jsonl"));
        let mut content =
            format!("{{\"type\":\"session\",\"version\":3,\"id\":\"s{n}\",\"cwd\":\"/wt/{n}\"}}\n");
        if let Some(line) = extra_line {
            content.push_str(line);
            content.push('\n');
        }
        fs::write(&sf, content).unwrap();
        sf
    };

    // Unrelated active task 3 must NOT appear in scoped watch view.
    let s3 = make_session(3, None);
    let rec3 = TaskSessionRecord {
        worktree: "/wt/3".to_string(),
        branch: "refs/heads/task/example-3-c".to_string(),
        session_id: Some("s3".to_string()),
        session_file: s3.to_string_lossy().into_owned(),
        started_at: format_utc_rfc3339_nano(t0),
        pid: Some(9999),
        ..Default::default()
    };
    write_task_session(&state_dir, 3, &rec3).unwrap();
    let _lock3 = StateLock::try_exclusive(&run_lock_path(&state_dir, 3)).unwrap();

    // Launched tasks 1 and 2 are active.
    let s1 = make_session(
        1,
        Some(
            r#"{"type":"message","timestamp":"2026-04-01T10:00:05Z","message":{"role":"assistant","content":[{"type":"toolCall","name":"bash","arguments":{"command":"cargo test"}}]}}"#,
        ),
    );
    let mut rec1 = TaskSessionRecord {
        worktree: "/wt/1".to_string(),
        branch: "refs/heads/task/example-1-a".to_string(),
        session_id: Some("s1".to_string()),
        session_file: s1.to_string_lossy().into_owned(),
        started_at: format_utc_rfc3339_nano(t0),
        pid: Some(4101),
        ..Default::default()
    };
    write_task_session(&state_dir, 1, &rec1).unwrap();
    let mut lock1 = Some(StateLock::try_exclusive(&run_lock_path(&state_dir, 1)).unwrap());

    let s2 = make_session(2, None);
    let rec2 = TaskSessionRecord {
        worktree: "/wt/2".to_string(),
        branch: "refs/heads/task/example-2-b".to_string(),
        session_id: Some("s2".to_string()),
        session_file: s2.to_string_lossy().into_owned(),
        started_at: format_utc_rfc3339_nano(t0),
        pid: Some(4102),
        ..Default::default()
    };
    write_task_session(&state_dir, 2, &rec2).unwrap();
    let _lock2 = StateLock::try_exclusive(&run_lock_path(&state_dir, 2)).unwrap();

    let now = Cell::new(t0 + Duration::from_secs(6));
    let step = Cell::new(0usize);
    let mut out = Vec::new();
    let scope: HashSet<usize> = [1, 2].into_iter().collect();

    watch_status_scoped_with_clock(
        &repo_dir,
        &env,
        &mut out,
        Presentation::new(true, Some("1"), Some("xterm-256color"), 120),
        120,
        None,
        Some(scope),
        || now.get(),
        |_dur| {
            let s = step.get() + 1;
            step.set(s);
            match s {
                1 => {
                    // Task 1 finishes (merged) while task 2 stays active.
                    rec1.finish_run(now.get());
                    write_task_session(&state_dir, 1, &rec1).unwrap();
                    lock1.take();
                    set_task_status(&repo_dir, tmp.path(), 1, "merged");
                    now.set(now.get() + WATCH_POLL_INTERVAL);
                    WatchWaitEvent::Timeout
                }
                _ => WatchWaitEvent::Done,
            }
        },
    )
    .unwrap();

    let got = String::from_utf8(out).unwrap();
    let enter_idx = got.find(WATCH_ENTER).expect("missing WATCH_ENTER");
    let leave_idx = got.find(WATCH_LEAVE).expect("missing WATCH_LEAVE");
    assert!(enter_idx < leave_idx);
    let body = &got[enter_idx + WATCH_ENTER.len()..leave_idx];

    for want in [
        "EXAMPLE-1  active (6s, pid 4101)  Launched one",
        "EXAMPLE-2  active (6s, pid 4102)  Launched two",
        "Last activity (1.0s): Running bash...",
        "EXAMPLE-1  merged (6s)  Launched one",
    ] {
        assert!(body.contains(want), "watch body missing {want:?}:\n{body}");
    }
    assert!(
        !body.contains("EXAMPLE-3") && !body.contains("Unrelated active task"),
        "scoped watch leaked unrelated task 3:\n{body}"
    );
}

/// End-to-end test invoking the real compiled `tasks` binary with
/// `run --parallel` and a mock `pi` binary emitting noisy `nono` stderr banners:
/// verifies concurrent merge, `--no-merge`, clean non-TTY summary, per-task
/// `run-<N>.log` capture, and failure/blocked reporting with `Log:` + reason.
#[test]
fn test_parallel_end_to_end_real_binary_with_mock_pi_and_nono_stderr() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_tasks_repo(&tmp, "EXAMPLE");
    create_task(&repo_dir, tmp.path(), "Alpha feature", "implement alpha");
    create_task(&repo_dir, tmp.path(), "Beta feature", "implement beta");
    create_task(&repo_dir, tmp.path(), "Gamma blocked", "will block");

    let bin_dir = tmp.path().join("bin");
    fs::create_dir(&bin_dir).unwrap();
    let mock_pi = bin_dir.join("pi");
    write_executable(
        &mock_pi,
        r#"#!/bin/sh
set -e
echo "nono v0.9.0 capability sandbox: granting read/write to /repo" >&2
echo "nono: proxy listening on 127.0.0.1:12345" >&2
session=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --session) session="$2"; shift 2 ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
if [ "${TASKS_NUMBER:-}" = "3" ]; then
  echo '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Needs attention: unit tests failed on gamma"}]}}'
  exit 0
fi
wt=$(sed -n '1s/.*"cwd":"\([^"]*\)".*/\1/p' "$session")
cd "$wt"
echo "implemented task ${TASKS_NUMBER}" > "task-${TASKS_NUMBER}.txt"
git add "task-${TASKS_NUMBER}.txt"
git commit -q -m "feat: implement task ${TASKS_NUMBER}"
echo '{"type":"tool_execution_start","toolName":"bash"}'
echo '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Implemented cleanly."}]}}'
"#,
    );

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let test_path = format!("{}:{orig_path}", bin_dir.display());
    let no_gitconfig = tmp.path().join(".nonexistent-gitconfig");

    // 1. Concurrent merge of tasks 1 & 2 (non-TTY piped stdout/stderr).
    let out1 = Command::new(env!("CARGO_BIN_EXE_tasks"))
        .args(["run", "--parallel", "1", "2"])
        .current_dir(&repo_dir)
        .env("HOME", tmp.path())
        .env("PATH", &test_path)
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.com")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", &no_gitconfig)
        .output()
        .unwrap();
    let stdout1 = String::from_utf8_lossy(&out1.stdout);
    let stderr1 = String::from_utf8_lossy(&out1.stderr);
    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);
    assert!(
        out1.status.success(),
        "run --parallel 1 2 failed: status={:?}\nstdout={stdout1}\nstderr={stderr1}\nlog1={:?}\nlog2={:?}",
        out1.status,
        fs::read_to_string(run_log_path(&state_dir, 1)),
        fs::read_to_string(run_log_path(&state_dir, 2)),
    );
    assert_eq!(
        stdout1,
        "EXAMPLE-1  merged  Alpha feature\nEXAMPLE-2  merged  Beta feature\n"
    );
    assert!(
        stderr1.is_empty(),
        "unexpected stderr noise (nono banners leaked?): {stderr1:?}"
    );
    assert!(!stdout1.contains(WATCH_ENTER) && !stdout1.contains(WATCH_LEAVE));

    // Confirm both task commits landed on `main` and logs captured the nono banner.
    assert!(repo_dir.join("task-1.txt").exists());
    assert!(repo_dir.join("task-2.txt").exists());
    for n in [1usize, 2] {
        let log = fs::read_to_string(run_log_path(&state_dir, n)).unwrap();
        assert!(
            log.contains("nono v0.9.0 capability sandbox"),
            "run-{n}.log missing nono stderr banner: {log:?}"
        );
    }

    // 2. Mixed success + blocked with `--no-merge`: task 4 succeeds (`done`), task 3 blocks.
    create_task(&repo_dir, tmp.path(), "Delta review", "implement delta");
    let out2 = Command::new(env!("CARGO_BIN_EXE_tasks"))
        .args(["run", "--parallel", "--no-merge", "4", "3"])
        .current_dir(&repo_dir)
        .env("HOME", tmp.path())
        .env("PATH", &test_path)
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.com")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", &no_gitconfig)
        .output()
        .unwrap();
    assert_eq!(out2.status.code(), Some(1));
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    let log3 = run_log_path(&state_dir, 3).display().to_string();
    assert_eq!(
        stdout2,
        format!(
            "EXAMPLE-4  done  Delta review\nEXAMPLE-3  blocked  Gamma blocked\n  Log: {log3}\n  Needs attention: unit tests failed on gamma\n"
        )
    );
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert!(
        !stderr2.contains("nono v0.9.0 capability sandbox"),
        "nono banner leaked to stderr: {stderr2:?}"
    );
    assert!(stderr2.contains("EXAMPLE-3 blocked"));
}

/// Real PTY end-to-end test for `tasks run --parallel`:
/// verifies scoped alt-screen watch view enters & leaves cleanly on `SIGINT`,
/// forwards `SIGINT` to worker process groups, exits 130 (`128 + SIGINT`),
/// and emits OSC 7501 `working` -> `clear` (never `done` or `error`).
#[test]
fn test_parallel_real_pty_watch_and_sigint_clean_termination() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_tasks_repo(&tmp, "EXAMPLE");
    create_task(&repo_dir, tmp.path(), "Slow one", "1");
    create_task(&repo_dir, tmp.path(), "Slow two", "2");

    let bin_dir = tmp.path().join("bin");
    fs::create_dir(&bin_dir).unwrap();
    let pid_dir = tmp.path().join("pi-pids");
    fs::create_dir(&pid_dir).unwrap();
    let mock_pi = bin_dir.join("pi");
    write_executable(
        &mock_pi,
        &format!(
            "#!/bin/sh\necho $$ > {:?}/pi-${{TASKS_NUMBER}}.pid\nsleep 30\n",
            pid_dir
        ),
    );

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let test_path = format!("{}:{orig_path}", bin_dir.display());
    let no_gitconfig = tmp.path().join(".nonexistent-gitconfig");

    let (mut master, slave) = open_pty_pair(120, 30);
    let slave_out = slave.try_clone().unwrap();
    let slave_err = slave.try_clone().unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_tasks"))
        .args(["run", "--parallel", "1", "2"])
        .current_dir(&repo_dir)
        .env("HOME", tmp.path())
        .env("PATH", &test_path)
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.com")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", &no_gitconfig)
        .env("TMUX", "/tmp/tmux-1000/default,123,0")
        .env("TERM", "tmux-256color")
        .env("NO_COLOR", "1")
        .stdin(Stdio::from(slave))
        .stdout(Stdio::from(slave_out))
        .stderr(Stdio::from(slave_err))
        .spawn()
        .unwrap();

    // Drain PTY master in background until EOF after child exits.
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match master.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    // Wait until both mock `pi` workers have started (so alt-screen watch is active).
    let deadline = Instant::now() + Duration::from_secs(10);
    while !pid_dir.join("pi-1.pid").exists() || !pid_dir.join("pi-2.pid").exists() {
        assert!(
            Instant::now() < deadline,
            "mock pi workers did not start in time"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    // Give the watch loop one poll interval to render active frames.
    std::thread::sleep(Duration::from_millis(350));

    // Record mock pi PIDs for cleanup (since `launch_pi` starts pi in its own session).
    let mut guard = PidGuard(Vec::new());
    for n in [1usize, 2] {
        if let Ok(s) = fs::read_to_string(pid_dir.join(format!("pi-{n}.pid"))) {
            if let Ok(pid) = s.trim().parse::<libc::pid_t>() {
                guard.0.push(pid);
            }
        }
    }

    // Send SIGINT to `tasks run --parallel`.
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGINT);
    }

    let status = child.wait().unwrap();
    let pty_out = reader.join().unwrap();

    assert_eq!(
        status.signal(),
        Some(libc::SIGINT),
        "expected SIGINT termination (WIFSIGNALED), got {status:?}\npty_out={pty_out:?}"
    );
    let enter_idx = pty_out
        .find(WATCH_ENTER)
        .unwrap_or_else(|| panic!("missing WATCH_ENTER in PTY output: {pty_out:?}"));
    let leave_idx = pty_out
        .find(WATCH_LEAVE)
        .unwrap_or_else(|| panic!("missing WATCH_LEAVE in PTY output: {pty_out:?}"));
    assert!(enter_idx < leave_idx);
    assert!(
        pty_out.contains("7501;state=working:") && pty_out.contains("7501;state=clear:"),
        "expected working -> clear OSC 7501 on SIGINT, got: {pty_out:?}"
    );
    assert!(
        !pty_out.contains("7501;state=done:") && !pty_out.contains("7501;state=error:"),
        "SIGINT cancellation must emit clear, not done/error: {pty_out:?}"
    );
}

/// Real PTY with `TERM=dumb` skips alt-screen watch and OSC 7501 while still
/// printing the clean summary; real non-interactive `SIGTERM` exits 143
/// (`128 + SIGTERM`) and terminates workers promptly.
#[test]
fn test_parallel_real_pty_dumb_term_and_sigterm_handling() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_tasks_repo(&tmp, "EXAMPLE");
    create_task(&repo_dir, tmp.path(), "Dumb one", "1");
    create_task(&repo_dir, tmp.path(), "Dumb two", "2");

    let bin_dir = tmp.path().join("bin");
    fs::create_dir(&bin_dir).unwrap();
    let mock_pi = bin_dir.join("pi");
    write_executable(
        &mock_pi,
        r#"#!/bin/sh
set -e
echo "nono: noisy banner" >&2
echo '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"No changes needed."}]}}'
"#,
    );

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let test_path = format!("{}:{orig_path}", bin_dir.display());
    let no_gitconfig = tmp.path().join(".nonexistent-gitconfig");

    // 1. Real PTY with TERM=dumb skips alt-screen and OSC 7501.
    let (mut master, slave) = open_pty_pair(120, 30);
    let slave_out = slave.try_clone().unwrap();
    let slave_err = slave.try_clone().unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_tasks"))
        .args(["run", "--parallel", "1", "2"])
        .current_dir(&repo_dir)
        .env("HOME", tmp.path())
        .env("PATH", &test_path)
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.com")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", &no_gitconfig)
        .env("TMUX", "/tmp/tmux-1000/default,123,0")
        .env("TERM", "dumb")
        .stdin(Stdio::from(slave))
        .stdout(Stdio::from(slave_out))
        .stderr(Stdio::from(slave_err))
        .spawn()
        .unwrap();

    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match master.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    let status = child.wait().unwrap();
    let pty_out = reader.join().unwrap();
    assert!(
        status.success(),
        "TERM=dumb run --parallel failed: {status:?}\n{pty_out:?}"
    );
    for forbidden in [WATCH_ENTER, WATCH_LEAVE, "\x1b[?2026h", "7501;", "nono:"] {
        assert!(
            !pty_out.contains(forbidden),
            "TERM=dumb output contained {forbidden:?}: {pty_out:?}"
        );
    }
    assert!(pty_out.contains("EXAMPLE-1  closed  Dumb one"));
    assert!(pty_out.contains("EXAMPLE-2  closed  Dumb two"));

    // 2. Non-interactive SIGTERM exits 143 promptly.
    create_task(&repo_dir, tmp.path(), "Term one", "3");
    create_task(&repo_dir, tmp.path(), "Term two", "4");
    let pid_dir = tmp.path().join("term-pids");
    fs::create_dir(&pid_dir).unwrap();
    write_executable(
        &mock_pi,
        &format!(
            "#!/bin/sh\necho $$ > {:?}/pi-${{TASKS_NUMBER}}.pid\nsleep 30\n",
            pid_dir
        ),
    );

    let mut term_child = Command::new(env!("CARGO_BIN_EXE_tasks"))
        .args(["run", "--parallel", "3", "4"])
        .current_dir(&repo_dir)
        .env("HOME", tmp.path())
        .env("PATH", &test_path)
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.com")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", &no_gitconfig)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    while !pid_dir.join("pi-3.pid").exists() || !pid_dir.join("pi-4.pid").exists() {
        assert!(Instant::now() < deadline, "mock pi workers did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut guard = PidGuard(Vec::new());
    for n in [3usize, 4] {
        if let Ok(s) = fs::read_to_string(pid_dir.join(format!("pi-{n}.pid"))) {
            if let Ok(pid) = s.trim().parse::<libc::pid_t>() {
                guard.0.push(pid);
            }
        }
    }

    let start = Instant::now();
    unsafe {
        libc::kill(term_child.id() as libc::pid_t, libc::SIGTERM);
    }
    let term_status = term_child.wait().unwrap();
    assert_eq!(
        term_status.signal(),
        Some(libc::SIGTERM),
        "expected SIGTERM termination (WIFSIGNALED), got {term_status:?}"
    );
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "SIGTERM termination took too long: {:?}",
        start.elapsed()
    );
}
