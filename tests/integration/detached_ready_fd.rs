use std::fs;
use std::io::{self, Read, Write as _};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use crate::common::{ProcessGroupGuard, fd_has_cloexec, pid_alive, spawn_with_inherited_fd};
use crate::fixtures::{
    TASKS_BIN, TestEnv, clean_env, isolated_cmd, parse_bg_pid, test_sig_env, wait_until,
};

use tasks::cli::workflow::{DetachedReady, run_log_path};
use tasks::cli::{CliContext, run_cli};
use tempfile::TempDir;

// `__run-detached` must validate and adopt `--ready-fd` before repository
// discovery (`open_repo` / `TaskStore::open`) so a closed/uninherited
// descriptor fails closed instead of stealing an FD opened during discovery,
// while valid inherited descriptors and `tasks run --background` continue to
// report readiness cleanly.
#[test]
fn detached_ready_fd_adoption_rejects_uninherited_before_repo_discovery() {
    let env = TestEnv::new("RFD");
    env.create_task("Ready FD test", "body 1");

    let pi_marker = env.tmp.path().join("pi-ran");
    env.install_mock_pi(&format!(
        r#"#!/bin/sh
echo "ran" > {marker:?}
echo '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"No changes needed."}}]}}}}'
exit 0
"#,
        marker = pi_marker
    ));

    let expected_ebadf = format!(
        "invalid readiness descriptor: {}",
        io::Error::from_raw_os_error(libc::EBADF)
    );

    // Inside a valid repository with closed FDs 3 and 4 (explicitly closed via
    // `sh` before `exec`ing `tasks`), `--ready-fd=3` / `--ready-fd=4` must fail
    // closed BEFORE `open_repo` / `TaskStore::open` can allocate those FDs.
    for fd in ["3", "4"] {
        let out = isolated_cmd("sh", &env.repo_dir, env.tmp.path())
            .args([
                "-c",
                "exec 3>&- 4>&-; exec \"$1\" __run-detached \"--ready-fd=$2\" 1",
                "_",
                TASKS_BIN,
                fd,
            ])
            .env("XDG_CONFIG_HOME", &env.xdg_dir)
            .env("PATH", env.path_env())
            .stdin(Stdio::null())
            .output()
            .expect("spawn sh for closed ready-fd");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(1),
            "closed --ready-fd={fd} must exit 1; stdout={stdout:?} stderr={stderr:?}"
        );
        assert!(stdout.is_empty(), "expected empty stdout, got {stdout:?}");
        assert!(
            stderr.contains(&expected_ebadf),
            "closed --ready-fd={fd} expected EBADF readiness error ({expected_ebadf:?}), got {stderr:?}"
        );
    }

    // Also verify a higher uninherited FD directly without `sh`.
    let (code99, out99, err99) = env.run_tasks(&["__run-detached", "--ready-fd=99", "1"], &[]);
    assert_eq!(code99, 1, "out={out99:?} err={err99:?}");
    assert!(out99.is_empty());
    assert!(
        err99.contains(&expected_ebadf),
        "expected EBADF readiness error ({expected_ebadf:?}), got {err99:?}"
    );
    assert!(
        !pi_marker.exists(),
        "mock pi must not run when --ready-fd is closed"
    );
    assert!(
        !run_log_path(&env.state_dir(), 1).exists(),
        "run log must not be created when --ready-fd is closed"
    );
    assert_eq!(env.task_status(1), "open");

    // Outside any git repository, closed `--ready-fd=3` still fails with
    // `invalid readiness descriptor` (NOT `not a git repository`), proving
    // FD adoption runs before `open_repo`.
    let non_repo = TempDir::new().unwrap();
    let out_non_repo = isolated_cmd("sh", non_repo.path(), env.tmp.path())
        .args([
            "-c",
            "exec 3>&-; exec \"$1\" __run-detached --ready-fd=3 1",
            "_",
            TASKS_BIN,
        ])
        .env("XDG_CONFIG_HOME", &env.xdg_dir)
        .stdin(Stdio::null())
        .output()
        .expect("spawn sh in non-repo");
    let non_repo_err = String::from_utf8_lossy(&out_non_repo.stderr);
    assert_eq!(out_non_repo.status.code(), Some(1), "err={non_repo_err:?}");
    assert!(
        non_repo_err.contains(&expected_ebadf),
        "expected EBADF readiness error ({expected_ebadf:?}) before repo discovery, got {non_repo_err:?}"
    );

    // Invalid `--ready-fd` values fail with exit code 2.
    for args in [
        &["__run-detached", "1"][..],
        &["__run-detached", "--ready-fd=-1", "1"][..],
        &["__run-detached", "--ready-fd=0", "1"][..],
        &["__run-detached", "--ready-fd=1", "1"][..],
        &["__run-detached", "--ready-fd=2", "1"][..],
        &["__run-detached", "--ready-fd=abc", "1"][..],
    ] {
        let (code, _, err) = env.run_tasks(args, &[]);
        assert_eq!(code, 2, "args={args:?} err={err:?}");
    }

    // With a legitimately inherited readiness pipe in a non-repo directory,
    // `__run-detached` adopts the FD first and delivers the `open_repo`
    // failure as structured JSON on the readiness pipe.
    let (mut pipe_r, pipe_w) = io::pipe().expect("readiness pipe");
    assert!(fd_has_cloexec(&pipe_w), "std::io::pipe must set FD_CLOEXEC");
    let write_raw = pipe_w.as_raw_fd();
    let mut cmd = env.base_cmd(
        &["__run-detached", &format!("--ready-fd={write_raw}"), "1"],
        &[],
    );
    cmd.current_dir(non_repo.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = spawn_with_inherited_fd(cmd, pipe_w).expect("spawn __run-detached with valid pipe");
    let mut ready_buf = String::new();
    pipe_r
        .read_to_string(&mut ready_buf)
        .expect("read early error json");
    let out_early = child.wait_with_output().expect("wait early child");
    assert_eq!(out_early.status.code(), Some(1));
    let decoded: DetachedReady =
        serde_json::from_str(ready_buf.trim()).expect("decode early DetachedReady json");
    assert!(!decoded.ok);
    assert_eq!(decoded.exit_code, 1);
    assert!(
        !decoded.error.is_empty(),
        "expected non-empty repo discovery error in readiness payload: {decoded:?}"
    );

    // Normal `tasks run 1 --background` still reports readiness cleanly.
    let mut guard = ProcessGroupGuard::new();
    let (code, out, err) = env.run_tasks(&["run", "1", "--background"], &[]);
    assert_eq!(code, 0, "run 1 --background failed:\nout={out}\nerr={err}");
    assert!(out.contains("RFD-1: Ready FD test\n"), "out={out:?}");
    assert!(out.contains("Topic: main\n"), "out={out:?}");
    assert!(out.contains("Checkout: "), "out={out:?}");
    assert!(out.contains("Session: "), "out={out:?}");
    assert!(out.contains("Log: "), "out={out:?}");
    let pid = parse_bg_pid(&out);
    guard.push(pid);
    wait_until(
        Duration::from_secs(15),
        "background task 1 to finish",
        || env.task_status(1) == "closed" && !pid_alive(pid),
    );
    assert!(pi_marker.exists(), "expected mock pi to have executed");
}

// Safe `pub fn run_cli` must never adopt numeric `--ready-fd` raw descriptors;
// in-process callers must supply an already-owned `fs::File` via
// `CliContext::detached_ready_file`.
#[test]
fn run_cli_rejects_numeric_ready_fd_and_accepts_owned_file() {
    let env = TestEnv::new("SAFE");
    env.create_task("Owned ready file task", "body 1");
    let non_repo = TempDir::new().unwrap();

    let invoke_in_process =
        |cwd: &Path, argv: &[String], ready_file: Option<fs::File>| -> (i32, String, String) {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let mut ctx = CliContext {
                cwd: cwd.to_path_buf(),
                env: clean_env(env.tmp.path()),
                sig_env: test_sig_env(),
                xdg_config_home: Some(env.xdg_dir.clone()),
                pi_coding_agent_dir: None,
                pi_coding_agent_session_dir: None,
                stdin_is_tty: false,
                stdout_is_tty: false,
                stderr_is_tty: false,
                stdout_columns: 0,
                stderr_columns: 0,
                tmux: None,
                term: Some("xterm-256color".to_string()),
                no_color: None,
                terminal_status_env: Some("off".to_string()),
                stdin: None,
                stdout: &mut out,
                stderr: &mut err,
                detached_ready_file: ready_file,
            };
            let code = run_cli(argv, &mut ctx);
            (
                code,
                String::from_utf8_lossy(&out).into_owned(),
                String::from_utf8_lossy(&err).into_owned(),
            )
        };

    // Safe `run_cli` rejects numeric `--ready-fd` without adopting, writing to,
    // or closing an unrelated live writable pipe owned by the caller.
    let (mut live_r, mut live_w) = io::pipe().expect("live pipe");
    let live_raw = live_w.as_raw_fd();
    assert!(live_raw >= 3);
    let argv = vec![
        "__run-detached".to_string(),
        format!("--ready-fd={live_raw}"),
        "1".to_string(),
    ];
    let (code, out_str, err_str) = invoke_in_process(&env.repo_dir, &argv, None);
    assert_eq!(
        code, 2,
        "expected usage error, got code={code} err={err_str:?}"
    );
    assert!(
        err_str.contains("numeric --ready-fd adoption is only permitted at process startup"),
        "unexpected error: {err_str:?}"
    );
    assert!(out_str.is_empty());

    // Even when `detached_ready_file` is supplied, passing numeric `--ready-fd`
    // to safe `run_cli` is still rejected without touching either descriptor.
    let (_extra_r, extra_w) = io::pipe().expect("extra pipe");
    let extra_file = fs::File::from(OwnedFd::from(extra_w));
    let (code2, _, err2) = invoke_in_process(&env.repo_dir, &argv, Some(extra_file));
    assert_eq!(code2, 2, "err={err2:?}");

    // Prove the caller's live pipe was neither closed nor written into.
    live_w
        .write_all(b"untouched\n")
        .expect("live pipe must remain open after safe run_cli rejection");
    drop(live_w);
    let mut live_got = String::new();
    live_r
        .read_to_string(&mut live_got)
        .expect("read live pipe");
    assert_eq!(live_got, "untouched\n");

    // Omitting both `--ready-fd` and `detached_ready_file` exits 2.
    let (code3, _, err3) = invoke_in_process(
        &env.repo_dir,
        &["__run-detached".to_string(), "1".to_string()],
        None,
    );
    assert_eq!(code3, 2);
    assert!(err3.contains("--ready-fd is required"), "err={err3:?}");

    // In-process caller supplying an owned `File` via
    // `CliContext::detached_ready_file` receives structured readiness JSON
    // without passing numeric `--ready-fd` (outside a repo).
    let (mut pipe_r, pipe_w) = io::pipe().expect("owned ready pipe");
    let ready_file = fs::File::from(OwnedFd::from(pipe_w));
    let (code4, _, err4) = invoke_in_process(
        non_repo.path(),
        &["__run-detached".to_string(), "1".to_string()],
        Some(ready_file),
    );
    assert_eq!(code4, 1, "err={err4:?}");
    let mut ready_buf = String::new();
    pipe_r
        .read_to_string(&mut ready_buf)
        .expect("read in-process readiness json");
    let decoded: DetachedReady =
        serde_json::from_str(ready_buf.trim()).expect("decode in-process DetachedReady json");
    assert!(!decoded.ok);
    assert_eq!(decoded.exit_code, 1);
    assert!(!decoded.error.is_empty());

    // In-process caller inside a valid repository with a missing task number
    // passes repo discovery + store opening and reports the structured error
    // through the owned `File`.
    let (mut pipe_r2, pipe_w2) = io::pipe().expect("owned ready pipe 2");
    let ready_file2 = fs::File::from(OwnedFd::from(pipe_w2));
    let (code5, _, err5) = invoke_in_process(
        &env.repo_dir,
        &["__run-detached".to_string(), "999".to_string()],
        Some(ready_file2),
    );
    assert_eq!(code5, 1, "err={err5:?}");
    let mut ready_buf2 = String::new();
    pipe_r2
        .read_to_string(&mut ready_buf2)
        .expect("read missing-task readiness json");
    let decoded2: DetachedReady =
        serde_json::from_str(ready_buf2.trim()).expect("decode missing-task DetachedReady json");
    assert!(!decoded2.ok);
    assert_eq!(decoded2.exit_code, 1);
    assert!(
        decoded2.error.contains("999"),
        "expected task 999 error in readiness payload: {decoded2:?}"
    );
}

// Process-startup `--ready-fd` adoption in `main` must reject inherited
// non-FIFO descriptors (regular files, directories) and read-only pipe
// descriptors before opening the repository or writing JSON.
#[test]
fn detached_startup_rejects_non_fifo_and_read_only_ready_fd() {
    let env = TestEnv::new("RFD2");
    env.create_task("Ready FD type check", "body 1");

    // Inherited writable regular file is rejected as non-FIFO and untouched.
    let reg_path = env.tmp.path().join("not-a-fifo.txt");
    let reg_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&reg_path)
        .expect("open regular file");
    let reg_raw = reg_file.as_raw_fd();
    assert!(reg_raw >= 3);
    let mut cmd_reg = env.base_cmd(
        &["__run-detached", &format!("--ready-fd={reg_raw}"), "1"],
        &[],
    );
    cmd_reg
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let out_reg = spawn_with_inherited_fd(cmd_reg, reg_file)
        .expect("spawn __run-detached with regular file")
        .wait_with_output()
        .expect("wait regular-file child");
    let err_reg = String::from_utf8_lossy(&out_reg.stderr);
    assert_eq!(out_reg.status.code(), Some(1), "err={err_reg:?}");
    assert!(
        err_reg.contains("invalid readiness descriptor") && err_reg.contains("not a pipe or FIFO"),
        "expected non-FIFO error, got {err_reg:?}"
    );
    assert!(
        fs::read_to_string(&reg_path).unwrap().is_empty(),
        "regular file must not be written to when rejected"
    );

    // Inherited directory FD is rejected as non-FIFO.
    let dir_file = fs::File::open(env.tmp.path()).expect("open dir");
    let dir_raw = dir_file.as_raw_fd();
    assert!(dir_raw >= 3);
    let mut cmd_dir = env.base_cmd(
        &["__run-detached", &format!("--ready-fd={dir_raw}"), "1"],
        &[],
    );
    cmd_dir
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let out_dir = spawn_with_inherited_fd(cmd_dir, dir_file)
        .expect("spawn __run-detached with dir fd")
        .wait_with_output()
        .expect("wait dir child");
    let err_dir = String::from_utf8_lossy(&out_dir.stderr);
    assert_eq!(out_dir.status.code(), Some(1), "err={err_dir:?}");
    assert!(
        err_dir.contains("invalid readiness descriptor") && err_dir.contains("not a pipe or FIFO"),
        "expected non-FIFO error for dir, got {err_dir:?}"
    );

    // Inherited read-only end of a pipe is rejected as not open for writing.
    let (pipe_r, _pipe_w) = io::pipe().expect("pipe");
    let r_raw = pipe_r.as_raw_fd();
    assert!(r_raw >= 3);
    let mut cmd_ro = env.base_cmd(
        &["__run-detached", &format!("--ready-fd={r_raw}"), "1"],
        &[],
    );
    cmd_ro
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let out_ro = spawn_with_inherited_fd(cmd_ro, pipe_r)
        .expect("spawn __run-detached with read-only pipe")
        .wait_with_output()
        .expect("wait read-only child");
    let err_ro = String::from_utf8_lossy(&out_ro.stderr);
    assert_eq!(out_ro.status.code(), Some(1), "err={err_ro:?}");
    assert!(
        err_ro.contains("invalid readiness descriptor") && err_ro.contains("not open for writing"),
        "expected read-only pipe error, got {err_ro:?}"
    );
    assert_eq!(env.task_status(1), "open");
}
