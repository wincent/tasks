use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use crate::common::{ProcessGroupGuard, pid_alive, send_signal};
use crate::fixtures::{TestEnv as TestRepo, invoke_cli, read_pid_file, wait_until};

use tasks::cli::workflow::{TaskSessionRecord, run_lock_path, task_lock_path, write_task_session};
use tasks::state::{LockError, StateLock, probe_lock_held};

fn install_grandchild_spawning_mock_pi(repo: &TestRepo, pid_file: &Path, pid_tmp: &Path) {
    repo.install_mock_pi(&format!(
        "#!/bin/sh\nsleep 60 </dev/null >/dev/null 2>&1 &\nprintf '%s\\n' \"$!\" > \"{tmp}\" && mv \"{tmp}\" \"{pid}\"\nexit 0\n",
        tmp = pid_tmp.display(),
        pid = pid_file.display(),
    ));
}

fn collect_pid_if_present(pid_file: &Path, guard: &mut ProcessGroupGuard) -> Option<libc::pid_t> {
    if pid_file.exists() {
        let pid = read_pid_file(pid_file);
        guard.push(pid);
        Some(pid)
    } else {
        None
    }
}

fn assert_locks_held_until_killed(tlock: &Path, rlock: &Path, pid: libc::pid_t, label: &str) {
    assert!(
        matches!(StateLock::try_exclusive(tlock), Err(LockError::Busy)),
        "task lock must stay held by surviving {label}"
    );
    assert!(
        matches!(StateLock::try_exclusive(rlock), Err(LockError::Busy)),
        "run lock must stay held by surviving {label}"
    );
    let _ = send_signal(pid, libc::SIGKILL);
    wait_until(
        Duration::from_secs(5),
        &format!("{label} locks to release"),
        || !probe_lock_held(tlock).unwrap() && !probe_lock_held(rlock).unwrap(),
    );
}

#[test]
fn cli_commands_fail_closed_when_state_dir_is_symlink() {
    let repo = TestRepo::new("DEMO");
    repo.create_task("First task", "requirements");

    assert!(
        !repo.repo_dir.join(".git/tasks-state").exists(),
        "legacy <common_dir>/tasks-state must not be created"
    );

    let state_dir = repo.state_dir();
    fs::remove_dir_all(&state_dir).unwrap();
    let outside = repo.tmp.path().join("outside-target");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, &state_dir).unwrap();

    for args in [
        &["create", "Blocked by symlink", "--body", "body"][..],
        &["edit", "1", "--title", "Should fail"][..],
        &["close", "1", "--body", "done"][..],
        &["archive", "1"][..],
        &["run", "1"][..],
        &["merge", "1"][..],
        &["sh", "1", "--", "/bin/sh", "-c", "exit 0"][..],
    ] {
        let (code, _, err) = repo.invoke_cli(args);
        assert_ne!(code, 0, "{args:?} must fail when .git/tasks is a symlink");
        assert!(
            err.contains("task state must be a real directory"),
            "{args:?} stderr = {err:?}, want 'task state must be a real directory'"
        );
    }
    assert!(
        fs::read_dir(&outside).unwrap().next().is_none(),
        "symlink target directory must remain completely empty"
    );
}

#[test]
fn cli_commands_report_busy_diagnostic_when_task_lock_is_held() {
    let demo = TestRepo::new("DEMO");
    demo.create_task("Lock diag task", "requirements");

    let state_dir = demo.state_dir();
    let fake_wt = "/tmp/demo-1-saved-checkout";
    write_task_session(
        &state_dir,
        1,
        &TaskSessionRecord {
            worktree: fake_wt.to_string(),
            branch: "refs/heads/task/demo-1".to_string(),
            ..Default::default()
        },
    )
    .unwrap();

    let held = StateLock::try_exclusive(&task_lock_path(&state_dir, "DEMO", 1)).unwrap();

    for args in [
        &["edit", "1", "--title", "New"][..],
        &["close", "1", "--body", "done"][..],
        &["archive", "1"][..],
        &["merge", "1"][..],
        &["run", "1"][..],
    ] {
        let (code, _, err) = demo.invoke_cli(args);
        assert_eq!(code, 1, "{args:?} should fail while task lock is held");
        assert!(
            err.contains(&format!(
                "DEMO-1 already has a running agent or task operation: {fake_wt}"
            )),
            "{args:?} stderr = {err:?}"
        );
        assert!(
            !err.contains("task 1 is locked"),
            "{args:?} must not use legacy wording: {err:?}"
        );
    }
    drop(held);

    // Saved checkout inside the repo formats relative from repo root and ~/ from a subdirectory.
    let repo_wt = demo.repo_dir.join(".agent-worktrees/demo-1-99");
    fs::create_dir_all(&repo_wt).unwrap();
    write_task_session(
        &state_dir,
        1,
        &TaskSessionRecord {
            worktree: fs::canonicalize(&repo_wt)
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            branch: "refs/heads/task/demo-1".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    let held_rel = StateLock::try_exclusive(&task_lock_path(&state_dir, "DEMO", 1)).unwrap();
    let (code, _, err) = demo.invoke_cli(&["close", "1", "--body", "done"]);
    assert_eq!(code, 1);
    assert!(
        err.contains(
            "DEMO-1 already has a running agent or task operation: .agent-worktrees/demo-1-99"
        ),
        "expected relative path from repo root, got: {err:?}"
    );
    let sub = demo.repo_dir.join("sub");
    fs::create_dir(&sub).unwrap();
    let (code, _, sub_err) = invoke_cli(&sub, demo.tmp.path(), &["close", "1", "--body", "done"]);
    assert_eq!(code, 1);
    assert!(
        sub_err.contains(
            "DEMO-1 already has a running agent or task operation: ~/repo/.agent-worktrees/demo-1-99"
        ),
        "expected ~/ path from subdirectory, got: {sub_err:?}"
    );
    drop(held_rel);
}

#[test]
fn run_prefix_task_lock_avoids_collision_with_live_run_lock() {
    let run_repo = TestRepo::new("RUN");
    run_repo.create_task("Prefix collision guard", "requirements");
    let run_state = run_repo.state_dir();
    let op_lock = task_lock_path(&run_state, "RUN", 1);
    let live_lock = run_lock_path(&run_state, 1);

    let observed_locks = run_repo.tmp.path().join("observed.txt");
    run_repo.install_mock_pi_with_session(&format!(
        r#"[ -f "{op}" ] && echo "op_exists=1" >> "{obs}"
[ -f "{live}" ] && echo "live_exists=1" >> "{obs}"
cd "$wt"
echo "implemented" > run-1.txt
git add run-1.txt
git commit -q -m "feat: implement RUN-1"
echo '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"Implemented RUN-1."}}]}}}}'"#,
        op = op_lock.display(),
        live = live_lock.display(),
        obs = observed_locks.display(),
    ));

    // Holding `task-run-1.lock` blocks `tasks run 1` with `RUN-1` busy diagnostic.
    let busy_run = StateLock::try_exclusive(&op_lock).unwrap();
    let (code, _, err) = run_repo.invoke_cli(&["run", "1"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("RUN-1 already has a running agent or task operation"),
        "stderr = {err:?}"
    );
    drop(busy_run);

    // Releasing `task-run-1.lock` lets `tasks run 1` acquire BOTH `task-run-1.lock`
    // and `run-1.lock` without self-deadlock, complete, and merge cleanly.
    let (code, _, err) = run_repo.run_tasks(&["run", "1"], &[]);
    assert_eq!(code, 0, "tasks run 1 on RUN-prefixed repo failed: {err}");
    assert_eq!(run_repo.task_status(1), "merged");
    let obs = fs::read_to_string(&observed_locks).unwrap();
    assert!(obs.contains("op_exists=1") && obs.contains("live_exists=1"));

    // Both locks are cleanly released after normal exit.
    assert!(!probe_lock_held(&op_lock).unwrap());
    assert!(!probe_lock_held(&live_lock).unwrap());
}

#[test]
fn lock_lending_preserves_locks_across_launcher_sigkill() {
    let repo = TestRepo::new("LEND");
    repo.create_task("SIGKILL run launcher", "requirements");

    let state_dir = repo.state_dir();
    let mut guard = ProcessGroupGuard::new();

    let pi_pid_file = repo.tmp.path().join("pi.pid");
    let pi_pid_tmp = repo.tmp.path().join("pi.pid.tmp");
    let pi_gate = repo.tmp.path().join("pi.gate");
    repo.install_mock_pi(&format!(
        "#!/bin/sh\nprintf '%s\\n' \"$$\" > \"{tmp}\" && mv \"{tmp}\" \"{pid}\"\nwhile [ ! -f \"{gate}\" ]; do sleep 0.02; done\nexit 0\n",
        tmp = pi_pid_tmp.display(),
        pid = pi_pid_file.display(),
        gate = pi_gate.display(),
    ));
    let mut launcher = repo
        .base_cmd(&["run", "1"], &[])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn tasks run 1");
    let launcher_pid = launcher.id() as libc::pid_t;
    guard.push(launcher_pid);

    let pi_pid = read_pid_file(&pi_pid_file);
    guard.push(pi_pid);

    let tlock = task_lock_path(&state_dir, "LEND", 1);
    let rlock = run_lock_path(&state_dir, 1);
    assert!(probe_lock_held(&tlock).unwrap());
    assert!(probe_lock_held(&rlock).unwrap());

    // Kill launcher with SIGKILL and reap it.
    let _ = send_signal(launcher_pid, libc::SIGKILL);
    let _ = launcher.wait();

    // Both exclusive locks MUST remain held by the surviving mock `pi`!
    assert!(
        matches!(StateLock::try_exclusive(&tlock), Err(LockError::Busy)),
        "task lock lost after launcher SIGKILL"
    );
    assert!(
        matches!(StateLock::try_exclusive(&rlock), Err(LockError::Busy)),
        "run lock lost after launcher SIGKILL"
    );

    fs::write(&pi_gate, b"done").unwrap();
    wait_until(Duration::from_secs(10), "mock pi to exit", || {
        !pid_alive(pi_pid)
    });
    wait_until(Duration::from_secs(5), "task 1 locks to release", || {
        !probe_lock_held(&tlock).unwrap() && !probe_lock_held(&rlock).unwrap()
    });
}

#[test]
fn lock_lending_preserves_locks_while_run_grandchild_survives() {
    let repo = TestRepo::new("LEND");
    repo.create_task("Background grandchild run", "requirements");

    let state_dir = repo.state_dir();
    let mut guard = ProcessGroupGuard::new();

    let bg_pid_file = repo.tmp.path().join("bg.pid");
    let bg_pid_tmp = repo.tmp.path().join("bg.pid.tmp");
    install_grandchild_spawning_mock_pi(&repo, &bg_pid_file, &bg_pid_tmp);

    let (code, _, err) = repo.run_tasks(&["run", "1"], &[]);
    let bg_pid = collect_pid_if_present(&bg_pid_file, &mut guard);

    assert_eq!(code, 1, "tasks run 1 should fail when grandchild survives");
    assert!(
        err.contains("process group still has running tools"),
        "expected process-group diagnostic, got: {err:?}"
    );
    let bg_pid = bg_pid.unwrap_or_else(|| {
        let pid = read_pid_file(&bg_pid_file);
        guard.push(pid);
        pid
    });

    let tlock = task_lock_path(&state_dir, "LEND", 1);
    let rlock = run_lock_path(&state_dir, 1);
    assert_locks_held_until_killed(&tlock, &rlock, bg_pid, "run grandchild");
}

#[test]
fn lock_lending_preserves_locks_while_interactive_pi_grandchild_survives() {
    let repo = TestRepo::new("LEND");
    repo.create_task("Background grandchild pi", "requirements");

    let state_dir = repo.state_dir();
    let mut guard = ProcessGroupGuard::new();

    let bg_pid_file = repo.tmp.path().join("bg.pid");
    let bg_pid_tmp = repo.tmp.path().join("bg.pid.tmp");
    install_grandchild_spawning_mock_pi(&repo, &bg_pid_file, &bg_pid_tmp);

    let (code, pty_out) = repo.run_tasks_in_pty(&["pi", "1"], &[]);
    let bg_pid = collect_pid_if_present(&bg_pid_file, &mut guard);

    assert_eq!(
        code, 1,
        "tasks pi 1 without commits should exit 1: {pty_out}"
    );
    let bg_pid = bg_pid.unwrap_or_else(|| {
        let pid = read_pid_file(&bg_pid_file);
        guard.push(pid);
        pid
    });

    let tlock = task_lock_path(&state_dir, "LEND", 1);
    let rlock = run_lock_path(&state_dir, 1);
    assert_locks_held_until_killed(&tlock, &rlock, bg_pid, "interactive pi grandchild");
}
