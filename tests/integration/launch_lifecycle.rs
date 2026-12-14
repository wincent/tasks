use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::ExitStatusExt;
use std::time::Duration;

use crate::common::{ProcessGroupGuard, pgid_alive, pid_alive, send_signal};
use crate::fixtures::{
    SplitPtyMode, TestEnv, clean_env, init_tasks_repo, invoke_cli, parse_bg_pid, read_pid_file,
    run_git, spawn_split_pty, test_sig_env, wait_until, write_executable,
};

use tasks::cli::workflow::{checkout_session_path, read_task_session, run_log_path};
use tasks::discovery::{OpenHooks, open_fail_closed};
use tasks::store::{TaskStore, with_status};
use tempfile::TempDir;

#[test]
fn pi_refuses_non_tty_stdin_or_stdout_without_mutating_state() {
    let env = TestEnv::new("GRD");
    env.create_task("Active work", "body 1");

    let pi_invoked = env.tmp.path().join("pi-invoked");
    env.install_mock_pi(&format!("#!/bin/sh\ntouch {:?}\nexit 0\n", pi_invoked));

    // Piped stdin and stdout fail immediately without mutating state.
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

    // TTY stdout with piped stdin still refuses.
    let (code, _, err) = env.run_tasks_stdout_pty(&["pi", "1"], &[]);
    assert_eq!(code, 1);
    assert!(
        err.contains("`tasks pi` requires a terminal; use `tasks run` for headless work"),
        "got: {err:?}"
    );
    assert!(!pi_invoked.exists());
}

#[test]
fn launch_commands_reject_archived_tasks() {
    let env = TestEnv::new("GRD");
    env.create_task("Active work", "body 1");
    env.create_task("Archived work", "body 2");
    let (code, _, err) = env.run_tasks(&["archive", "2"], &[]);
    assert_eq!(code, 0, "archive failed: {err}");

    let pi_invoked = env.tmp.path().join("pi-invoked");
    env.install_mock_pi(&format!("#!/bin/sh\ntouch {:?}\nexit 0\n", pi_invoked));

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
    assert!(!pi_invoked.exists());
}

#[test]
fn launch_validates_task_and_archived_before_pi_path_check() {
    let env = TestEnv::new("GRD");
    env.create_task("Active work", "body 1");
    env.create_task("Archived work", "body 2");
    let (code, _, err) = env.run_tasks(&["archive", "2"], &[]);
    assert_eq!(code, 0, "archive failed: {err}");

    let want_arch = "GRD-2 is archived; run 'tasks unarchive GRD-2' first";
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
}

#[test]
fn launch_rejects_dirty_tasks_ticket_even_when_active() {
    let env = TestEnv::new("GRD");
    env.create_task("Active work", "body 1");

    let pi_invoked = env.tmp.path().join("pi-invoked");
    env.install_mock_pi(&format!("#!/bin/sh\ntouch {:?}\nexit 0\n", pi_invoked));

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
        // Dirty the ticket file in `tasks/` without committing it.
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

    // Also verify foreground `tasks go` SIGINT emits OSC 7501 clear on stdout.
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

    // Fresh checkout invokes post-checkout with <zero-oid> <base-oid> 1.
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

    // Re-running on an existing checkout does NOT re-run post-checkout.
    let (code, _, err) = env.run_tasks(&["run", "1", "--no-merge"], &[]);
    assert_eq!(code, 0, "rerun 1 failed: {err}");
    assert_eq!(
        fs::read_to_string(&hook_log).unwrap().lines().count(),
        1,
        "post-checkout must not re-run when reusing existing checkout"
    );

    // Failing post-checkout hook blocks the task without invoking `pi`.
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

#[test]
fn launch_rejects_valueless_hooks_path_in_fresh_and_reused_task_checkout() {
    let env = TestEnv::new("HK");
    env.create_task("Invalid hooks path", "body");
    let pi_invoked = env.tmp.path().join("pi-invoked");
    env.install_mock_pi(&format!("#!/bin/sh\ntouch {:?}\nexit 0\n", pi_invoked));

    let task_config = env.tmp.path().join("task.gitconfig");
    fs::write(&task_config, "[core]\n\thooksPath\n").unwrap();
    run_git(
        &env.repo_dir,
        &[
            "config",
            "includeIf.onbranch:task/**.path",
            task_config.to_str().unwrap(),
        ],
    );

    let (code, _, err) = env.run_tasks(&["run", "1", "--no-merge"], &[]);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("core.hooksPath requires a value"), "{err}");
    assert!(!pi_invoked.exists());
    let session = read_task_session(&env.state_dir(), 1).unwrap().unwrap();
    assert!(
        std::path::Path::new(&session.worktree)
            .join(".git")
            .is_file()
    );

    let (code, _, err) = env.run_tasks(&["run", "1", "--no-merge"], &[]);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("core.hooksPath requires a value"), "{err}");
    assert!(!pi_invoked.exists());
}

#[test]
fn launch_rejects_hooks_path_invalidated_by_successful_post_checkout_hook() {
    let env = TestEnv::new("HK");
    env.create_task("Post-checkout invalidates hooks path", "body");
    let pi_invoked = env.tmp.path().join("pi-invoked");
    env.install_mock_pi(&format!(
        r#"#!/bin/sh
touch {:?}
echo '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"No changes."}}]}}}}'
exit 0
"#,
        pi_invoked
    ));

    let hooks_dir = env.tmp.path().join("hooks");
    fs::create_dir_all(&hooks_dir).unwrap();
    let hook_log = env.tmp.path().join("post-checkout.log");
    let task_config = env.tmp.path().join("task.gitconfig");
    fs::write(
        &task_config,
        format!("[core]\n\thooksPath = {}\n", hooks_dir.display()),
    )
    .unwrap();
    run_git(
        &env.repo_dir,
        &[
            "config",
            "includeIf.onbranch:task/**.path",
            task_config.to_str().unwrap(),
        ],
    );

    // One-shot post-checkout hook succeeds (exit 0) after making the winning
    // `core.hooksPath` valueless.
    write_executable(
        &hooks_dir.join("post-checkout"),
        &format!(
            "#!/bin/sh\nset -e\necho ran >> {:?}\nprintf '[core]\\n\\thooksPath\\n' > {:?}\nexit 0\n",
            hook_log, task_config
        ),
    );

    // 1. Fresh launch runs post-checkout once, revalidates the checkout and
    //    effective setting, rejects before invoking Pi, and records blocked.
    let (code, _, err) = env.run_tasks(&["run", "1", "--no-merge"], &[]);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("core.hooksPath requires a value"), "{err}");
    assert!(!pi_invoked.exists(), "Pi must not run after invalidation");
    assert_eq!(
        fs::read_to_string(&hook_log).unwrap(),
        "ran\n",
        "post-checkout must run once on fresh checkout"
    );
    assert_eq!(env.task_status(1), "blocked");
    let session = read_task_session(&env.state_dir(), 1).unwrap().unwrap();
    assert!(
        std::path::Path::new(&session.worktree)
            .join(".git")
            .is_file()
    );

    // 2. Retrying while still invalid rejects again without rerunning
    //    post-checkout or invoking Pi.
    let (code, _, err) = env.run_tasks(&["run", "1", "--no-merge"], &[]);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("core.hooksPath requires a value"), "{err}");
    assert!(!pi_invoked.exists());
    assert_eq!(
        fs::read_to_string(&hook_log).unwrap(),
        "ran\n",
        "post-checkout must not rerun when resuming"
    );

    // 3. Restoring a valid hooksPath lets resume succeed without rerunning the
    //    one-shot post-checkout hook (which is still executable in hooks_dir).
    fs::write(
        &task_config,
        format!("[core]\n\thooksPath = {}\n", hooks_dir.display()),
    )
    .unwrap();
    let (code, _, err) = env.run_tasks(&["run", "1", "--no-merge"], &[]);
    assert_eq!(code, 0, "valid resume failed: {err}");
    assert!(pi_invoked.exists(), "Pi should run on valid resume");
    assert_eq!(
        fs::read_to_string(&hook_log).unwrap(),
        "ran\n",
        "valid resume must not rerun post-checkout"
    );
}

// `checkout-<hash>.json` fallback resumes the same Pi session when
// `claim-<N>.json` is removed, and corrupt or symlinked session files fail closed.
#[test]
fn checkout_hash_session_resume_and_corrupt_or_symlink_session_fail_closed() {
    let env = TestEnv::new("SES");
    env.create_task("Session resume", "body 1");

    let seen_sessions = env.tmp.path().join("seen-sessions.txt");
    env.install_mock_pi_with_session(&format!(
        r#"printf '%s\n' "$session" >> {:?}
echo '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"No changes."}}]}}}}'"#,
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

#[test]
fn background_fresh_repo_initializes_state_dir_and_forwards_leading_dash_prompt() {
    let env = TestEnv::new("BGX");
    env.create_task("Fresh background", "body 1");

    // Remove `.git/tasks` completely so this is a genuinely fresh state directory.
    let state_dir = env.state_dir();
    if state_dir.exists() {
        fs::remove_dir_all(&state_dir).unwrap();
    }
    assert!(!state_dir.exists());

    let cap_dir = env.tmp.path().join("cap");
    fs::create_dir(&cap_dir).unwrap();
    env.install_mock_pi(&format!(
        r#"#!/bin/sh
printf '%s\n' "$@" > "{cap}/args-${{TASKS_NUMBER}}.txt"
echo '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"No changes needed."}}]}}}}'
exit 0
"#,
        cap = cap_dir.display(),
    ));

    let mut guard = ProcessGroupGuard::new();
    let (code, out, err) = env.run_tasks(
        &["run", "1", "--background", "--prompt=-leading-dash-bg"],
        &[],
    );
    assert_eq!(
        code, 0,
        "fresh-repo --background failed:\nout={out}\nerr={err}"
    );
    let pid = parse_bg_pid(&out);
    guard.push(pid);

    let state_meta = fs::symlink_metadata(&state_dir).unwrap();
    assert!(state_meta.file_type().is_dir());
    assert_eq!(state_meta.permissions().mode() & 0o777, 0o700);

    wait_until(
        Duration::from_secs(15),
        "background task 1 to finish",
        || env.task_status(1) == "closed" && !pid_alive(pid),
    );
    let args1 = fs::read_to_string(cap_dir.join("args-1.txt")).unwrap();
    assert!(
        args1.contains("-leading-dash-bg"),
        "background worker dropped leading-dash prompt: {args1:?}"
    );
}

#[test]
fn contending_background_and_parallel_preserve_active_run_log() {
    let env = TestEnv::new("BGX");
    env.create_task("Active background", "body 1");
    env.create_task("Parallel sibling", "body 2");

    let gate = env.tmp.path().join("gate");
    let cap_dir = env.tmp.path().join("cap");
    fs::create_dir(&cap_dir).unwrap();
    env.install_mock_pi(&format!(
        r#"#!/bin/sh
printf '%s\n' "$@" > "{cap}/args-${{TASKS_NUMBER}}.txt"
case "${{TASKS_NUMBER}}" in
  1)
    echo "ACTIVE_LOG_MARKER_DO_NOT_TRUNCATE" >&2
    i=0
    while [ ! -f {gate:?} ]; do
      i=$((i + 1))
      if [ "$i" -gt 400 ]; then exit 1; fi
      sleep 0.02
    done
    echo '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"No changes needed."}}]}}}}'
    exit 0
    ;;
  2)
    echo '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"No changes needed."}}]}}}}'
    exit 0
    ;;
esac
"#,
        cap = cap_dir.display(),
        gate = gate,
    ));

    let mut guard = ProcessGroupGuard::new();
    let (code, out, err) = env.run_tasks(&["run", "1", "--background"], &[]);
    assert_eq!(code, 0, "background start failed:\nout={out}\nerr={err}");
    let pid1 = parse_bg_pid(&out);
    guard.push(pid1);

    let log1 = run_log_path(&env.state_dir(), 1);
    wait_until(
        Duration::from_secs(10),
        "ACTIVE_LOG_MARKER in run-1.log",
        || {
            fs::read_to_string(&log1)
                .map(|s| s.contains("ACTIVE_LOG_MARKER_DO_NOT_TRUNCATE"))
                .unwrap_or(false)
        },
    );

    // Contending `--background 1` fails lock acquisition WITHOUT truncating `run-1.log`.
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

    // Contending `--parallel 1 2` with `--prompt=--leading-double-dash`:
    // task 1 fails startup WITHOUT truncating `run-1.log`, while task 2 runs with the leading-dash prompt.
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

    fs::write(&gate, b"go").unwrap();
    wait_until(
        Duration::from_secs(15),
        "background task 1 to finish",
        || env.task_status(1) == "closed" && !pid_alive(pid1),
    );
}

#[test]
fn background_error_writes_single_log_entry_and_routes_progress_to_dev_null() {
    let env = TestEnv::new("BGX");
    env.create_task("Failing background", "body 1");

    env.install_mock_pi(
        r#"#!/bin/sh
echo "mock pi stderr line" >&2
echo '{"type":"tool_execution_start","toolName":"bash"}'
exit 17
"#,
    );

    let mut guard = ProcessGroupGuard::new();
    let (code, out, err) = env.run_tasks(&["run", "1", "--background"], &[]);
    assert_eq!(code, 0, "run 1 --background start failed: {err}");
    let pid = parse_bg_pid(&out);
    guard.push(pid);
    wait_until(Duration::from_secs(15), "background task 1 to exit", || {
        env.task_status(1) == "blocked" && !pid_alive(pid)
    });
    let log = fs::read_to_string(run_log_path(&env.state_dir(), 1)).unwrap();
    let tasks_prefix_count = log.matches("tasks: BGX-1 needs attention:").count();
    assert_eq!(
        tasks_prefix_count, 1,
        "expected single `tasks:` error block in run-1.log, got {tasks_prefix_count}:\n{log}"
    );
    assert!(
        !log.contains("Running bash..."),
        "detached worker stdout progress should go to /dev/null, not run-1.log:\n{log}"
    );
}

// End-to-end check that `tasks run` streams past a >1 MiB JSON line and
// persists the 1200-char truncated `short_result` summary to both
// `claim-1.json` and the no-change close note. Pure `PiJsonProgress` and
// `short_result` edge cases are unit-tested in `src/cli/workflow/launch.rs`.
#[test]
fn json_progress_streams_oversized_line_and_truncates_persisted_summary() {
    let env = TestEnv::new("PRG");
    env.create_task("Oversized stream and long summary", "body 1");

    let long_chars = "é".repeat(1500);
    let big_payload = "x".repeat(1_150_000);
    let stream_file = env.tmp.path().join("stream.jsonl");
    let stream_content = format!(
        "{{\"type\":\"tool_execution_start\",\"toolName\":\"bash\"}}\n\
         {{\"type\":\"message_end\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"{big_payload}\"}}]}}}}\n\
         {{\"type\":\"message_end\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"{long_chars}\"}}]}}}}\n"
    );
    fs::write(&stream_file, stream_content).unwrap();

    env.install_mock_pi(&format!("#!/bin/sh\ncat {stream_file:?}\n"));

    let (code, out, err) = env.run_tasks(&["run", "1"], &[]);
    assert_eq!(code, 0, "run 1 failed: {err}");
    assert!(out.contains("Running bash...\n"), "out={out:?}");
    assert_eq!(env.task_status(1), "closed");

    let expected_truncated = format!("{}\n(See the session for the rest.)", "é".repeat(1200));
    let rec1 = read_task_session(&env.state_dir(), 1).unwrap().unwrap();
    assert_eq!(rec1.summary, expected_truncated);
    let content1 = env.task_content(1);
    assert!(
        content1.contains(&expected_truncated),
        "close note must be truncated to 1200 chars:\n{content1}"
    );
    assert!(
        !content1.contains(&long_chars),
        "close note must not contain full 1500-char string"
    );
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

    // Verify ZERO tasks were committed on `refs/heads/tasks`.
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
