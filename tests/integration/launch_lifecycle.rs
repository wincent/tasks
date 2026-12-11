use std::fs;
use std::io::{self, Read, Write as _};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use crate::common::{
    ProcessGroupGuard, fd_has_cloexec, pgid_alive, pid_alive, send_signal, spawn_with_inherited_fd,
};
use crate::fixtures::{
    SplitPtyMode, TASKS_BIN, TestEnv, clean_env, init_tasks_repo, invoke_cli, isolated_cmd,
    parse_bg_pid, read_pid_file, run_git, spawn_split_pty, test_sig_env, wait_until,
    write_executable,
};

use tasks::cli::workflow::{DetachedReady, checkout_session_path, read_task_session, run_log_path};
use tasks::cli::{CliContext, run_cli};
use tasks::discovery::{OpenHooks, open_fail_closed};
use tasks::store::{TaskStore, with_status};
use tempfile::TempDir;

// `tasks pi` non-TTY refusal (stdin-not-TTY, stdout-not-TTY, both-not-TTY),
// archived rejection across `pi`/`run`/`run --parallel`/`run --background`,
// task validation BEFORE `pi` on PATH, and dirty `tasks/` ticket refusal even
// when `task.status == "active"`.
#[test]
fn pi_tty_guard_archived_rejection_preflight_order_and_dirty_active_ticket() {
    let env = TestEnv::new("GRD");
    env.create_task("Active work", "body 1");
    env.create_task("Archived work", "body 2");
    let (code, _, err) = env.run_tasks(&["archive", "2"], &[]);
    assert_eq!(code, 0, "archive failed: {err}");

    let pi_invoked = env.tmp.path().join("pi-invoked");
    env.install_mock_pi(&format!("#!/bin/sh\ntouch {:?}\nexit 0\n", pi_invoked));

    // 1a. `tasks pi 1` with piped stdin/stdout fails immediately without mutating state.
    let (code, out, err) = env.run_tasks(&["pi", "1"], &[]);
    assert_eq!(code, 1);
    assert!(out.is_empty());
    assert!(
        err.contains("`tasks pi` requires a terminal; use `tasks run` for headless work"),
        "got: {err:?}"
    );
    assert!(!pi_invoked.exists());
    assert!(!env.repo_dir.join(".agent-worktrees").exists());
    assert_eq!(env.task_status(1), "open");

    // 1b. `tasks pi 1` with TTY stdout but piped stdin still refuses.
    let (code, _, err) = env.run_tasks_stdout_pty(&["pi", "1"], &[]);
    assert_eq!(code, 1);
    assert!(
        err.contains("`tasks pi` requires a terminal; use `tasks run` for headless work"),
        "got: {err:?}"
    );

    // 1c. Archived task rejection in `pi`, `run`, `run --parallel`, and `run --background`.
    let want_arch = "GRD-2 is archived; run 'tasks unarchive GRD-2' first";
    let (code, pty_out) = env.run_tasks_in_pty(&["pi", "2"], &[]);
    assert_eq!(code, 1);
    assert!(pty_out.contains(want_arch), "pi archived: {pty_out:?}");

    let (code, _, err) = env.run_tasks(&["run", "2"], &[]);
    assert_eq!(code, 1);
    assert!(err.contains(want_arch), "run archived: {err:?}");

    let (code, _, err) = env.run_tasks(&["run", "--parallel", "1", "2"], &[]);
    assert_eq!(code, 1);
    assert!(err.contains(want_arch), "run --parallel archived: {err:?}");

    let (code, _, err) = env.run_tasks(&["run", "--background", "2"], &[]);
    assert_eq!(code, 1);
    assert!(
        err.contains(want_arch),
        "run --background archived: {err:?}"
    );

    // 1d. Task lookup & archived validation happen BEFORE checking `pi` on PATH.
    let empty_bin = env.tmp.path().join("empty-bin");
    fs::create_dir(&empty_bin).unwrap();
    let empty_path = empty_bin.display().to_string();
    let (code, _, err) = env.run_tasks(&["run", "999"], &[("PATH", &empty_path)]);
    assert_eq!(code, 1);
    assert!(
        !err.contains("pi executable not found"),
        "missing task must fail before pi PATH check, got: {err:?}"
    );
    let (code, _, err) = env.run_tasks(&["run", "2"], &[("PATH", &empty_path)]);
    assert_eq!(code, 1);
    assert!(
        err.contains(want_arch),
        "archived task must fail before pi PATH check, got: {err:?}"
    );
    let (code, _, err) = env.run_tasks(&["run", "--parallel", "1", "2"], &[("PATH", &empty_path)]);
    assert_eq!(code, 1);
    assert!(
        err.contains(want_arch),
        "parallel archived task must fail before pi PATH check, got: {err:?}"
    );

    // 1e. Dirty `tasks/` ticket path is rejected even when `task.status == "active"`.
    {
        let d_env = clean_env(env.tmp.path());
        let opened = open_fail_closed(&env.repo_dir, &d_env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::open(&opened, &d_env).unwrap();
        let task1 = store.read_working(1).unwrap();
        let active_content = with_status(&task1.content, "active").unwrap();
        let rel = store.relative_path(&task1);
        store
            .commit_task_update(
                &rel,
                active_content.as_bytes(),
                "chore: set active",
                &test_sig_env(),
            )
            .unwrap();
        // Now dirty the ticket file in `tasks/` without committing it.
        let mut dirty = fs::read_to_string(&task1.path).unwrap();
        dirty.push_str("\nUncommitted local edit.\n");
        fs::write(&task1.path, dirty).unwrap();
    }
    assert_eq!(env.task_status(1), "active");

    let (code, _, err) = env.run_tasks(&["run", "1"], &[]);
    assert_eq!(code, 1);
    assert!(
        err.contains("uncommitted changes"),
        "expected dirty tasks/ rejection for active task, got: {err:?}"
    );
    let (code, pty_out) = env.run_tasks_in_pty(&["pi", "1"], &[]);
    assert_eq!(code, 1);
    assert!(
        pty_out.contains("uncommitted changes"),
        "expected dirty tasks/ rejection in `tasks pi` for active task, got: {pty_out:?}"
    );
    assert!(!pi_invoked.exists());
}

// Foreground `SIGINT` on `tasks run` and `tasks go`:
// kills mock `pi` (and its process-group child), marks task `blocked`,
// finishes session metadata, emits OSC 7501 `working` -> `clear` on stdout ONLY
// (never stderr, never `done`/`error`), and re-raises `SIGINT`.
#[test]
fn foreground_sigint_kills_mock_pi_marks_blocked_and_emits_osc7501_clear_on_stdout() {
    let env = TestEnv::new("SIG");
    env.create_task("Long running task", "body 1");

    let pid_file = env.tmp.path().join("pi.pid");
    let pid_tmp = env.tmp.path().join("pi.pid.tmp");
    let child_pid_file = env.tmp.path().join("pi-child.pid");
    let child_pid_tmp = env.tmp.path().join("pi-child.pid.tmp");
    env.install_mock_pi(&format!(
        r#"#!/bin/sh
printf '%s\n' "$$" > {pid_tmp:?} && mv {pid_tmp:?} {pid:?}
sleep 60 &
printf '%s\n' "$!" > {child_pid_tmp:?} && mv {child_pid_tmp:?} {child_pid:?}
wait
"#,
        pid = pid_file,
        pid_tmp = pid_tmp,
        child_pid = child_pid_file,
        child_pid_tmp = child_pid_tmp,
    ));

    // Attach PTY to stdout+stdin ONLY and pipe stderr so we assert OSC 7501 is
    // strictly on stdout and never on stderr.
    let cmd = env.base_cmd(
        &["run", "1"],
        &[
            ("TMUX", "/tmp/tmux-1000/default,1,0"),
            ("TERM", "tmux-256color"),
        ],
    );
    let child = spawn_split_pty(cmd, SplitPtyMode::StdinStdout, 24, 120, true);

    let mut guard = ProcessGroupGuard::new();
    let pi_pid = read_pid_file(&pid_file);
    guard.push(pi_pid);
    let grandchild_pid = read_pid_file(&child_pid_file);
    guard.push(grandchild_pid);

    send_signal(child.pid(), libc::SIGINT).expect("send SIGINT to tasks run");

    let (status, stdout, stderr) = child.wait();

    assert_eq!(
        status.signal(),
        Some(libc::SIGINT),
        "expected SIGINT re-raise, got {status:?}\nstdout={stdout:?}\nstderr={stderr:?}"
    );
    // Mock pi AND its process group child must be dead (no orphans!).
    wait_until(
        Duration::from_secs(5),
        "mock pi process group to exit",
        || !pid_alive(pi_pid) && !pid_alive(grandchild_pid) && !pgid_alive(pi_pid),
    );

    // Task must be marked `blocked`, session finished (started_at cleared, pid cleared).
    assert_eq!(env.task_status(1), "blocked");
    let rec = read_task_session(&env.state_dir(), 1).unwrap().unwrap();
    assert!(
        rec.started_at.is_empty(),
        "started_at must be cleared after SIGINT: {rec:?}"
    );
    assert_eq!(rec.pid, None, "pid must be cleared after SIGINT: {rec:?}");
    assert!(
        rec.reason.contains("Pi interrupted"),
        "expected interrupted reason in session: {rec:?}"
    );

    // OSC 7501 must be on stdout ONLY: working -> clear (never done/error).
    assert!(
        !stderr.contains("7501;"),
        "OSC 7501 must never appear on stderr: {stderr:?}"
    );
    assert!(
        stdout.contains("7501;state=working:") && stdout.contains("7501;state=clear:"),
        "expected working -> clear on stdout, got: {stdout:?}"
    );
    assert!(
        !stdout.contains("7501;state=done:") && !stdout.contains("7501;state=error:"),
        "SIGINT must emit clear, not done/error: {stdout:?}"
    );

    // Also test foreground `tasks go` SIGINT -> OSC 7501 clear on stdout!
    let _ = fs::remove_file(&pid_file);
    let _ = fs::remove_file(&child_pid_file);
    let cmd2 = env.base_cmd(
        &["go", "Go interrupted"],
        &[
            ("TMUX", "/tmp/tmux-1000/default,1,0"),
            ("TERM", "tmux-256color"),
        ],
    );
    let child2 = spawn_split_pty(cmd2, SplitPtyMode::StdinStdout, 24, 120, true);
    let mut guard2 = ProcessGroupGuard::new();
    let pi_pid2 = read_pid_file(&pid_file);
    guard2.push(pi_pid2);
    let grandchild_pid2 = read_pid_file(&child_pid_file);
    guard2.push(grandchild_pid2);
    send_signal(child2.pid(), libc::SIGINT).expect("send SIGINT to tasks go");
    let (status2, stdout2, stderr2) = child2.wait();
    assert_eq!(status2.signal(), Some(libc::SIGINT));
    wait_until(
        Duration::from_secs(5),
        "go mock pi process group to exit",
        || !pid_alive(pi_pid2) && !pid_alive(grandchild_pid2) && !pgid_alive(pi_pid2),
    );
    assert!(!stderr2.contains("7501;"));
    assert!(stdout2.contains("7501;state=working:") && stdout2.contains("7501;state=clear:"));
    assert!(!stdout2.contains("7501;state=done:") && !stdout2.contains("7501;state=error:"));
    assert_eq!(env.task_status(2), "blocked");
}

#[test]
fn tasks_run_nonzero_exit_takes_precedence_over_stop_reason_and_needs_attention() {
    let env = TestEnv::new("EXC");
    env.create_task("Exit precedence", "body");
    env.install_mock_pi(
        r#"#!/bin/sh
echo '{"type":"message_end","message":{"role":"assistant","stopReason":"error","errorMessage":"provider exploded","content":[{"type":"text","text":"Needs attention: masked"}]}}'
exit 17
"#,
    );

    let (code, _, err) = env.run_tasks(&["run", "1"], &[]);
    assert_eq!(code, 17, "expected exit 17, got {code}: {err}");
    assert!(
        err.contains("Pi exited with status 17"),
        "expected exit-status reason to win over stopReason:error, got: {err:?}"
    );
    assert!(!err.contains("provider exploded"), "got: {err:?}");
    let rec = read_task_session(&env.state_dir(), 1).unwrap().unwrap();
    assert_eq!(rec.reason, "Pi exited with status 17");
    assert_eq!(env.task_status(1), "blocked");
}

#[test]
fn tasks_run_propagates_nonzero_exit_code() {
    let env = TestEnv::new("EXC");
    env.create_task("Exit 42", "body");
    env.install_mock_pi("#!/bin/sh\nexit 42\n");

    let (code, _, err) = env.run_tasks(&["run", "1"], &[]);
    assert_eq!(code, 42, "expected exit 42, got {code}: {err}");
    assert_eq!(env.task_status(1), "blocked");
}

#[test]
fn tasks_run_propagates_signal_death_exit_code() {
    let env = TestEnv::new("EXC");
    env.create_task("Signal SIGTERM", "body");
    env.install_mock_pi("#!/bin/sh\nkill -TERM $$\n");

    let (code, _, err) = env.run_tasks(&["run", "1"], &[]);
    assert_eq!(
        code,
        128 + libc::SIGTERM,
        "expected 128+SIGTERM, got {code}: {err}"
    );
    assert_eq!(env.task_status(1), "blocked");
}

#[test]
fn tasks_run_parallel_propagates_worker_exit_code() {
    let env = TestEnv::new("EXC");
    env.create_task("Parallel ok", "body");
    env.create_task("Parallel fails 42", "body");
    env.install_mock_pi(
        r#"#!/bin/sh
case "${TASKS_NUMBER}" in
  1)
    echo '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"No changes needed."}]}}'
    exit 0
    ;;
  2)
    exit 42
    ;;
esac
"#,
    );

    let (code, out, err) = env.run_tasks(&["run", "--parallel", "1", "2"], &[]);
    assert_eq!(
        code, 42,
        "expected parallel exit 42, out={out:?} err={err:?}"
    );
    assert_eq!(env.task_status(1), "closed");
    assert_eq!(env.task_status(2), "blocked");
}

#[test]
fn tasks_go_propagates_nonzero_exit_code() {
    let env = TestEnv::new("EXC");
    env.install_mock_pi("#!/bin/sh\nexit 17\n");

    let (code, _, err) = env.run_tasks(&["go", "Go fails 17"], &[]);
    assert_eq!(code, 17, "expected tasks go exit 17, got {code}: {err}");
    assert_eq!(env.task_status(1), "blocked");
}

// `post-checkout` hook runs with `<zero-oid> <base-oid> 1` on fresh checkout
// creation (not on resume), and blocks the task if the hook fails.
#[test]
fn post_checkout_hook_executes_on_fresh_checkout_and_blocks_on_failure() {
    let env = TestEnv::new("HK");
    env.create_task("Hook succeeds", "body 1");
    env.create_task("Hook fails", "body 2");

    let base_oid = run_git(&env.repo_dir, &["rev-parse", "refs/heads/main"])
        .trim()
        .to_string();
    let hook_log = env.tmp.path().join("post-checkout.log");
    let hook_path = env.repo_dir.join(".git/hooks/post-checkout");
    write_executable(
        &hook_path,
        &format!(
            "#!/bin/sh\nprintf '%s|%s|%s|%s\\n' \"$1\" \"$2\" \"$3\" \"$(pwd -P)\" >> {:?}\n",
            hook_log
        ),
    );

    let pi_count = env.tmp.path().join("pi-count.txt");
    env.install_mock_pi(&format!(
        r#"#!/bin/sh
echo "ran" >> {:?}
echo '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"No changes."}}]}}}}'
"#,
        pi_count
    ));

    // 5a. Fresh checkout invokes post-checkout with <zero-oid> <base-oid> 1.
    let (code, _, err) = env.run_tasks(&["run", "1", "--no-merge"], &[]);
    assert_eq!(code, 0, "run 1 failed: {err}");
    let log_lines: Vec<String> = fs::read_to_string(&hook_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(log_lines.len(), 1, "expected 1 hook call: {log_lines:?}");
    let parts: Vec<&str> = log_lines[0].split('|').collect();
    assert_eq!(parts[0], "0000000000000000000000000000000000000000");
    assert_eq!(parts[1], base_oid);
    assert_eq!(parts[2], "1");
    let rec1 = read_task_session(&env.state_dir(), 1).unwrap().unwrap();
    assert_eq!(parts[3], rec1.worktree);

    // 5b. Re-running on existing checkout does NOT re-run post-checkout.
    let (code, _, err) = env.run_tasks(&["run", "1", "--no-merge"], &[]);
    assert_eq!(code, 0, "rerun 1 failed: {err}");
    assert_eq!(
        fs::read_to_string(&hook_log).unwrap().lines().count(),
        1,
        "post-checkout must not re-run when reusing existing checkout"
    );

    // 5c. Failing post-checkout hook blocks the task without invoking `pi`.
    write_executable(
        &hook_path,
        "#!/bin/sh\necho 'hook refused checkout' >&2\nexit 7\n",
    );
    let _ = fs::remove_file(&pi_count);
    let (code, _, err) = env.run_tasks(&["run", "2"], &[]);
    assert_eq!(code, 1);
    assert!(
        err.contains("HK-2 needs attention:") && err.contains("Command failed (exit 7)"),
        "expected blocked error from post-checkout failure, got: {err:?}"
    );
    assert!(err.contains("hook refused checkout"), "got: {err:?}");
    assert!(
        !pi_count.exists(),
        "pi must not run when post-checkout fails"
    );
    assert_eq!(env.task_status(2), "blocked");
    let rec2 = read_task_session(&env.state_dir(), 2).unwrap().unwrap();
    assert!(!rec2.worktree.is_empty());
    assert!(!rec2.branch.is_empty());
    assert!(rec2.reason.contains("Command failed (exit 7)"));
}

// `checkout-<hash>.json` fallback resumes the same Pi session when
// `claim-<N>.json` is removed, and corrupt or symlinked session files fail closed.
#[test]
fn checkout_hash_session_resume_and_corrupt_or_symlink_session_fail_closed() {
    let env = TestEnv::new("SES");
    env.create_task("Session resume", "body 1");

    let seen_sessions = env.tmp.path().join("seen-sessions.txt");
    env.install_mock_pi(&format!(
        r#"#!/bin/sh
session=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --session) session="$2"; shift 2 ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
printf '%s\n' "$session" >> {:?}
echo '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"No changes."}}]}}}}'
"#,
        seen_sessions
    ));

    let (code, _, err) = env.run_tasks(&["run", "1", "--no-merge"], &[]);
    assert_eq!(code, 0, "first run failed: {err}");
    let rec1 = read_task_session(&env.state_dir(), 1).unwrap().unwrap();
    let checkout_json = checkout_session_path(&env.state_dir(), &rec1.worktree, &rec1.branch);
    assert!(
        checkout_json.exists(),
        "expected checkout-<hash>.json at {}",
        checkout_json.display()
    );

    // Delete `claim-1.json` -> next run must recover the exact same session via `checkout-<hash>.json`.
    fs::remove_file(env.state_dir().join("claim-1.json")).unwrap();
    let (code, _, err) = env.run_tasks(&["run", "1", "--no-merge"], &[]);
    assert_eq!(code, 0, "resume via checkout-<hash>.json failed: {err}");
    let sessions: Vec<String> = fs::read_to_string(&seen_sessions)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(sessions.len(), 2);
    assert_eq!(
        sessions[0], sessions[1],
        "expected same session resumed from checkout-<hash>.json"
    );

    // Corrupt the session header -> must fail closed (never silently recreate session).
    fs::write(&rec1.session_file, "not valid json header\n").unwrap();
    let (code, _, err) = env.run_tasks(&["run", "1", "--no-merge"], &[]);
    assert_eq!(code, 1);
    assert!(
        err.contains("open saved Pi session:"),
        "expected fail-closed corrupt session error, got: {err:?}"
    );
    assert_eq!(
        fs::read_to_string(&seen_sessions).unwrap().lines().count(),
        2,
        "pi must not run with corrupt session"
    );

    // Replace session file with a symlink -> must fail closed with `not a regular file`.
    let decoy = env.tmp.path().join("decoy-session.jsonl");
    fs::write(
        &decoy,
        format!(
            "{{\"type\":\"session\",\"version\":3,\"id\":{:?},\"cwd\":{:?}}}\n",
            rec1.session_id.as_deref().unwrap_or(""),
            rec1.worktree
        ),
    )
    .unwrap();
    fs::remove_file(&rec1.session_file).unwrap();
    symlink(&decoy, &rec1.session_file).unwrap();
    let (code, _, err) = env.run_tasks(&["run", "1", "--no-merge"], &[]);
    assert_eq!(code, 1);
    assert!(
        err.contains("open saved Pi session:") && err.contains("not a regular file"),
        "expected fail-closed symlink session error, got: {err:?}"
    );
}

// Fresh-repo `--background`, active log preservation on lock contention
// (`--background` and `--parallel`), `--prompt=-leading-dash` in `--background`
// & `--parallel`, and single-write background error log.
#[test]
fn background_fresh_repo_log_preservation_leading_dash_prompt_and_single_error_log() {
    let env = TestEnv::new("BGX");
    for i in 1..=4 {
        env.create_task(&format!("BG task {i}"), &format!("body {i}"));
    }

    // Remove `.git/tasks` completely so this is a genuinely fresh state directory.
    let state_dir = env.state_dir();
    if state_dir.exists() {
        fs::remove_dir_all(&state_dir).unwrap();
    }
    assert!(!state_dir.exists());

    let gate = env.tmp.path().join("gate");
    let cap_dir = env.tmp.path().join("cap");
    fs::create_dir(&cap_dir).unwrap();
    env.install_mock_pi(&format!(
        r#"#!/bin/sh
printf '%s\n' "$@" > "{cap}/args-${{TASKS_NUMBER}}.txt"
case "${{TASKS_NUMBER}}" in
  1)
    echo "ACTIVE_LOG_MARKER_DO_NOT_TRUNCATE" >&2
    echo '{{"type":"tool_execution_start","toolName":"bash"}}'
    i=0
    while [ ! -f {gate:?} ]; do
      i=$((i + 1))
      if [ "$i" -gt 400 ]; then exit 1; fi
      sleep 0.02
    done
    echo '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"No changes needed."}}]}}}}'
    exit 0
    ;;
  2|3)
    echo '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"No changes needed."}}]}}}}'
    exit 0
    ;;
  4)
    echo "mock pi stderr line" >&2
    echo '{{"type":"tool_execution_start","toolName":"bash"}}'
    exit 17
    ;;
esac
"#,
        cap = cap_dir.display(),
        gate = gate
    ));

    let mut guard = ProcessGroupGuard::new();

    // 7 & 9a. Fresh-repo `--background` with `--prompt=-leading-dash-bg`.
    let (code, out, err) = env.run_tasks(
        &["run", "1", "--background", "--prompt=-leading-dash-bg"],
        &[],
    );
    assert_eq!(
        code, 0,
        "fresh-repo --background failed:\nout={out}\nerr={err}"
    );
    let pid1 = parse_bg_pid(&out);
    guard.push(pid1);

    let state_meta = fs::symlink_metadata(&state_dir).unwrap();
    assert!(state_meta.file_type().is_dir());
    assert_eq!(state_meta.permissions().mode() & 0o777, 0o700);

    let log1 = run_log_path(&state_dir, 1);
    wait_until(
        Duration::from_secs(10),
        "ACTIVE_LOG_MARKER in run-1.log",
        || {
            fs::read_to_string(&log1)
                .map(|s| s.contains("ACTIVE_LOG_MARKER_DO_NOT_TRUNCATE"))
                .unwrap_or(false)
        },
    );

    // 8a. Contending `--background 1` fails lock acquisition WITHOUT truncating `run-1.log`.
    let (code, _, err) = env.run_tasks(&["run", "1", "--background"], &[]);
    assert_eq!(code, 1);
    assert!(
        err.contains("already has a running agent or task operation"),
        "got: {err:?}"
    );
    let log1_after_bg = fs::read_to_string(&log1).unwrap();
    assert!(
        log1_after_bg.contains("ACTIVE_LOG_MARKER_DO_NOT_TRUNCATE"),
        "contending --background truncated active run-1.log: {log1_after_bg:?}"
    );

    // 8b & 9b. Contending `--parallel 1 2` with `--prompt=--leading-double-dash`:
    // task 1 fails startup WITHOUT truncating `run-1.log`, while task 2 runs with the leading-dash prompt!
    let (code, par_out, par_err) = env.run_tasks(
        &[
            "run",
            "--parallel",
            "1",
            "2",
            "--prompt=--leading-double-dash",
        ],
        &[],
    );
    assert_eq!(code, 1, "par_out={par_out:?} par_err={par_err:?}");
    assert!(
        par_err.contains("already has a running agent or task operation"),
        "par_err={par_err:?}"
    );
    let log1_after_par = fs::read_to_string(&log1).unwrap();
    assert!(
        log1_after_par.contains("ACTIVE_LOG_MARKER_DO_NOT_TRUNCATE"),
        "contending --parallel truncated active run-1.log: {log1_after_par:?}"
    );
    assert_eq!(env.task_status(2), "closed");
    let args2 = fs::read_to_string(cap_dir.join("args-2.txt")).unwrap();
    assert!(
        args2.contains("--leading-double-dash"),
        "parallel worker dropped leading-dash prompt: {args2:?}"
    );

    // Release gate and verify task 1 finishes cleanly with its leading-dash prompt.
    fs::write(&gate, b"go").unwrap();
    wait_until(
        Duration::from_secs(15),
        "background task 1 to finish",
        || env.task_status(1) == "closed" && !pid_alive(pid1),
    );
    let args1 = fs::read_to_string(cap_dir.join("args-1.txt")).unwrap();
    assert!(
        args1.contains("-leading-dash-bg"),
        "background worker dropped leading-dash prompt: {args1:?}"
    );

    // 10. Single-write background error log (and detached stdout routed to /dev/null).
    let (code, out4, err4) = env.run_tasks(&["run", "4", "--background"], &[]);
    assert_eq!(code, 0, "run 4 --background start failed: {err4}");
    let pid4 = parse_bg_pid(&out4);
    guard.push(pid4);
    wait_until(Duration::from_secs(15), "background task 4 to exit", || {
        env.task_status(4) == "blocked" && !pid_alive(pid4)
    });
    let log4 = fs::read_to_string(run_log_path(&state_dir, 4)).unwrap();
    let tasks_prefix_count = log4.matches("tasks: BGX-4 needs attention:").count();
    assert_eq!(
        tasks_prefix_count, 1,
        "expected single `tasks:` error block in run-4.log, got {tasks_prefix_count}:\n{log4}"
    );
    assert!(
        !log4.contains("Running bash..."),
        "detached worker stdout progress should go to /dev/null, not run-4.log:\n{log4}"
    );
}

// 1200-rune `shortResult` truncation (for `session.summary` and no-change
// close notes), 1 MiB JSON progress line cap, missing `toolName` text parity,
// and consistent ANSI-stripped `needs_attn` detection.
#[test]
fn json_progress_truncation_1mib_line_cap_missing_toolname_and_needs_attention() {
    let env = TestEnv::new("PRG");
    env.create_task("Long summary close", "body 1");
    env.create_task("Oversized line and missing toolName", "body 2");
    env.create_task("ANSI needs attention", "body 3");

    let long_runes = "é".repeat(1500);
    let long_file = env.tmp.path().join("long-summary.txt");
    fs::write(&long_file, &long_runes).unwrap();

    // Build a > 1 MiB JSON line (1.1 MiB) followed by a normal message_end line.
    let big_line_file = env.tmp.path().join("big-stream.jsonl");
    let big_payload = "x".repeat(1_150_000);
    let stream_content = format!(
        "{{\"type\":\"tool_execution_start\"}}\n\
         {{\"type\":\"tool_execution_end\",\"isError\":true}}\n\
         {{\"type\":\"message_end\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"{big_payload}\"}}]}}}}\n\
         {{\"type\":\"message_end\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"Survived oversized line.\"}}]}}}}\n"
    );
    fs::write(&big_line_file, stream_content).unwrap();

    env.install_mock_pi(&format!(
        r#"#!/bin/sh
case "${{TASKS_NUMBER}}" in
  1)
    summary=$(cat {long_file:?})
    printf '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"%s"}}]}}}}\n' "$summary"
    ;;
  2)
    cat {big_line_file:?}
    ;;
  3)
    printf '%s\n' '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"\u001b[1mNeeds attention:\u001b[0m blocked after ANSI"}}]}} }}'
    ;;
esac
"#,
        long_file = long_file,
        big_line_file = big_line_file
    ));

    // 11a. 1500-rune summary truncated to 1200 runes + "\n(See the session for the rest.)"
    //      in BOTH `claim-1.json` `summary` and the no-change close note.
    let (code, _, err) = env.run_tasks(&["run", "1"], &[]);
    assert_eq!(code, 0, "run 1 failed: {err}");
    assert_eq!(env.task_status(1), "closed");
    let expected_truncated = format!("{}\n(See the session for the rest.)", "é".repeat(1200));
    let rec1 = read_task_session(&env.state_dir(), 1).unwrap().unwrap();
    assert_eq!(rec1.summary, expected_truncated);
    let content1 = env.task_content(1);
    assert!(
        content1.contains(&expected_truncated),
        "close note must be truncated to 1200 runes:\n{content1}"
    );
    assert!(
        !content1.contains(&long_runes),
        "close note must not contain full 1500-rune string"
    );

    // 11b. > 1 MiB JSON line skipped cleanly, subsequent event processed, and missing
    //      `toolName` renders `Running ...` and ` reported an error (see `tasks tail`).`.
    let (code, out2, err2) = env.run_tasks(&["run", "2"], &[]);
    assert_eq!(code, 0, "run 2 failed: {err2}");
    assert!(
        out2.contains("Running ...\n"),
        "expected `Running ...` for missing toolName, got: {out2:?}"
    );
    assert!(
        out2.contains(" reported an error (see `tasks tail`).\n"),
        "expected ` reported an error (see `tasks tail`).` for missing toolName, got: {out2:?}"
    );
    assert!(
        out2.contains("Survived oversized line.\n"),
        "expected subsequent event after >1 MiB line, got: {out2:?}"
    );
    let rec2 = read_task_session(&env.state_dir(), 2).unwrap().unwrap();
    assert_eq!(rec2.summary, "Survived oversized line.");

    // 11c. ANSI-prefixed `Needs attention:` detected consistently and marks task `blocked`.
    let (code, out3, err3) = env.run_tasks(&["run", "3"], &[]);
    assert_eq!(
        code, 1,
        "expected blocked exit 1, out3={out3:?} err3={err3:?}"
    );
    assert!(out3.contains("Needs attention: blocked after ANSI"));
    assert!(err3.contains("Needs attention: blocked after ANSI"));
    assert_eq!(env.task_status(3), "blocked");
}

// TASKS-335: `__run-detached` must validate and adopt `--ready-fd` before
// repository discovery (`open_repo` / `TaskStore::open`) so a closed/uninherited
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

    // 1. Inside a valid repository with closed FDs 3 and 4 (explicitly closed via
    //    `sh` before `exec`ing `tasks`), `--ready-fd=3` / `--ready-fd=4` must fail
    //    closed BEFORE `open_repo` / `TaskStore::open` can allocate those FDs.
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
            stderr.contains("invalid readiness descriptor"),
            "closed --ready-fd={fd} expected readiness descriptor error, got {stderr:?}"
        );
    }

    // Also verify a higher uninherited FD directly without `sh`.
    let (code99, out99, err99) = env.run_tasks(&["__run-detached", "--ready-fd=99", "1"], &[]);
    assert_eq!(code99, 1, "out={out99:?} err={err99:?}");
    assert!(out99.is_empty());
    assert!(
        err99.contains("invalid readiness descriptor"),
        "got {err99:?}"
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

    // 2. Outside any git repository, closed `--ready-fd=3` still fails with
    //    `invalid readiness descriptor` (NOT `not a git repository`), proving
    //    FD adoption runs before `open_repo`.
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
        non_repo_err.contains("invalid readiness descriptor"),
        "expected readiness error before repo discovery, got {non_repo_err:?}"
    );

    // 3. Invalid `--ready-fd` values fail with exit code 2.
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

    // 4. With a legitimately inherited readiness pipe in a non-repo directory,
    //    `__run-detached` adopts the FD first and delivers the `open_repo`
    //    failure as structured JSON on the readiness pipe.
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

    // 5. Normal `tasks run 1 --background` still reports readiness cleanly.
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

// TASKS-364: Safe `pub fn run_cli` must never adopt numeric `--ready-fd` raw
// descriptors; in-process callers must supply an already-owned `fs::File` via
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

    // 1. Safe `run_cli` rejects numeric `--ready-fd` without adopting, writing
    //    to, or closing an unrelated live writable pipe owned by the caller.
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

    // 2. Omitting both `--ready-fd` and `detached_ready_file` exits 2.
    let (code3, _, err3) = invoke_in_process(
        &env.repo_dir,
        &["__run-detached".to_string(), "1".to_string()],
        None,
    );
    assert_eq!(code3, 2);
    assert!(err3.contains("--ready-fd is required"), "err={err3:?}");

    // 3. In-process caller supplying an owned `File` via
    //    `CliContext::detached_ready_file` receives structured readiness JSON
    //    without passing numeric `--ready-fd` (outside a repo).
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

    // 4. In-process caller inside a valid repository with a missing task number
    //    passes repo discovery + store opening and reports the structured error
    //    through the owned `File`.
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

// TASKS-364: Process-startup `--ready-fd` adoption in `main` must reject
// inherited non-FIFO descriptors (regular files, directories) and read-only
// pipe descriptors before opening the repository or writing JSON.
#[test]
fn detached_startup_rejects_non_fifo_and_read_only_ready_fd() {
    let env = TestEnv::new("RFD2");
    env.create_task("Ready FD type check", "body 1");

    // 1. Inherited writable regular file is rejected as non-FIFO and untouched.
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

    // 2. Inherited directory FD is rejected as non-FIFO.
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

    // 3. Inherited read-only end of a pipe is rejected as not open for writing.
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

#[test]
fn go_validates_topic_and_reference_title_before_commit() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo(&tmp, "GO");

    for (args, expected_code, expected_err) in [
        (
            &["go", "Valid title", "--topic", "bad..topic"][..],
            2,
            "--topic requires a local implementation branch name",
        ),
        (
            &["go", "Valid title", "--topic", "refs/heads/main"][..],
            2,
            "--topic requires a local implementation branch name",
        ),
        (
            &["go", "Valid title", "--topic", "task/go-1"][..],
            2,
            "reserved task/",
        ),
        (&["go", "42"][..], 2, "use `tasks run 42`"),
        (&["go", "GO-42"][..], 2, "use `tasks run 42`"),
        (
            &[
                "go",
                "Should not launch",
                "--background",
                "--topic",
                "TASK/go-1",
            ][..],
            2,
            "reserved task/",
        ),
        (
            &[
                "go",
                "Should not launch",
                "--background",
                "--topic",
                "Task/Mixed",
            ][..],
            2,
            "reserved task/",
        ),
        (
            &[
                "go",
                "Should not launch",
                "--background",
                "--topic",
                "tasks",
            ][..],
            2,
            "--topic requires a local implementation branch name; got \"tasks\"",
        ),
        (
            &[
                "go",
                "Should not launch",
                "--background",
                "--topic",
                "TASKS",
            ][..],
            2,
            "--topic requires a local implementation branch name",
        ),
        (
            &[
                "go",
                "Should not launch",
                "--background",
                "--topic",
                "refs/heads/feature",
            ][..],
            2,
            "--topic requires a local implementation branch name",
        ),
        (
            &[
                "go",
                "Should not launch",
                "--background",
                "--topic",
                "bad..name",
            ][..],
            2,
            "--topic requires a local implementation branch name",
        ),
        (
            &[
                "go",
                "Should not launch",
                "--background",
                "--topic",
                "has space",
            ][..],
            2,
            "--topic requires a local implementation branch name",
        ),
        (
            &["go", "Should not launch", "--background", "--topic", "@"][..],
            2,
            "--topic requires a local implementation branch name",
        ),
        (
            &["go", "Should not launch", "--background", "--topic", ""][..],
            2,
            "--topic requires a local implementation branch name",
        ),
    ] {
        let (code, _, err) = invoke_cli(&repo_dir, &home, args);
        assert_eq!(code, expected_code, "expected failure for {args:?}");
        assert!(
            err.contains(expected_err),
            "for {args:?} expected {expected_err:?}, got: {err:?}"
        );
    }

    // Verify ZERO tasks were committed on `refs/heads/tasks`!
    let (code, out, err) = invoke_cli(&repo_dir, &home, &["list", "all"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.trim().is_empty(),
        "failed `tasks go` validations must not commit tasks: {out}"
    );
}

#[test]
fn go_missing_pi_preflight_fails_before_creating_task() {
    let env = TestEnv::new("GO");
    let head_before = run_git(&env.repo_dir, &["rev-parse", "refs/heads/tasks"]);
    let empty_bin = env.tmp.path().join("empty-bin");
    fs::create_dir(&empty_bin).unwrap();
    let empty_path = empty_bin.display().to_string();

    // Topic validation still runs before the `pi` PATH preflight.
    let (code, out, err) = env.run_tasks(
        &["go", "Bad topic", "--topic", "task/go-1"],
        &[("PATH", &empty_path)],
    );
    assert_eq!(code, 2, "expected topic validation failure: {err:?}");
    assert!(out.is_empty(), "unexpected stdout: {out:?}");
    assert!(
        err.contains("reserved task/"),
        "topic validation must precede pi PATH preflight, got: {err:?}"
    );

    // Both foreground `tasks go` and `tasks go --background` fail fast before creating a task.
    for args in [
        &["go", "Missing pi foreground"][..],
        &["go", "--background", "Missing pi background"][..],
    ] {
        let (code, out, err) = env.run_tasks(args, &[("PATH", &empty_path)]);
        assert_eq!(code, 1, "expected exit 1 for {args:?}, got err={err:?}");
        assert!(
            out.is_empty() && !out.contains("Created"),
            "expected no stdout or Created line for {args:?}, got: {out:?}"
        );
        assert_eq!(
            err.trim(),
            "tasks: pi executable not found on PATH",
            "unexpected stderr for {args:?}"
        );
    }

    assert_eq!(
        run_git(&env.repo_dir, &["rev-parse", "refs/heads/tasks"]),
        head_before,
        "`tasks go` must not commit a new task when `pi` is absent from PATH"
    );
    let (code, out, err) = env.run_tasks(&["list", "all"], &[]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.trim().is_empty(),
        "failed `tasks go` must not create any tasks: {out:?}"
    );
    assert!(
        !env.repo_dir.join(".agent-worktrees").exists(),
        "failed `tasks go` must not create a worktree"
    );
}
