use std::fs;
use std::os::unix::process::ExitStatusExt;
use std::process::Stdio;
use std::time::{Duration, Instant};

use crate::common::{ProcessGroupGuard, pid_alive, send_signal};
use crate::fixtures::{ChildGuard, TestEnv, parse_bg_pid, tasks_cmd, wait_until};

use tasks::cli::workflow::{
    TaskSessionRecord, read_task_session, run_lock_path, task_lock_path, write_task_session,
};
use tasks::state::{StateLock, probe_lock_held};

#[test]
fn stop_background_run_waits_for_locks_marks_blocked_preserves_state_and_resumes() {
    let env = TestEnv::new("STP");
    env.create_task("Stoppable work", "body 1");

    let ready = env.tmp.path().join("pi-ready");
    let seen_sessions = env.tmp.path().join("seen-sessions.txt");
    let run_count = env.tmp.path().join("run-count");
    env.install_mock_pi_with_session(&format!(
        r#"printf '%s\n' "$session" >> {seen:?}
if [ ! -f {count:?} ]; then
    echo 1 > {count:?}
    printf 'part 1\n' > "$wt/part1.txt"
    git -C "$wt" add part1.txt
    git -C "$wt" commit -q -m "first part before stop"
    touch {ready:?}
    sleep 60
else
    printf 'part 2\n' > "$wt/part2.txt"
    git -C "$wt" add part2.txt
    git -C "$wt" commit -q -m "second part on resume"
    echo '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"Resumed and finished."}}]}}}}'
    exit 0
fi"#,
        seen = seen_sessions,
        count = run_count,
        ready = ready,
    ));

    let mut guard = ProcessGroupGuard::new();
    let (code, out, err) = env.run_tasks(&["run", "1", "--background"], &[]);
    assert_eq!(code, 0, "background start failed:\nout={out}\nerr={err}");
    let bg_pid = parse_bg_pid(&out);
    guard.push(bg_pid);

    wait_until(
        Duration::from_secs(10),
        "mock pi to commit part1 and signal ready",
        || ready.exists(),
    );
    let rec_before = read_task_session(&env.state_dir(), 1)
        .unwrap()
        .expect("claim-1.json while running");
    assert_eq!(rec_before.pid, Some(bg_pid as u32));
    assert!(probe_lock_held(&run_lock_path(&env.state_dir(), 1)).unwrap());
    assert!(probe_lock_held(&task_lock_path(&env.state_dir(), "STP", 1)).unwrap());

    // Stop the active background run; `tasks stop` must wait for both locks to release.
    let (code, stop_out, stop_err) = env.run_tasks(&["stop", "1"], &[]);
    assert_eq!(code, 0, "stop failed:\nout={stop_out}\nerr={stop_err}");
    assert!(
        stop_out.contains("Stopped STP-1 (Stoppable work)")
            && stop_out.contains(&format!("(pid {bg_pid})")),
        "unexpected stop stdout: {stop_out:?}"
    );
    assert!(stop_err.is_empty(), "unexpected stop stderr: {stop_err:?}");

    assert!(
        !probe_lock_held(&run_lock_path(&env.state_dir(), 1)).unwrap(),
        "run_lock must be released before `tasks stop` returns"
    );
    assert!(
        !probe_lock_held(&task_lock_path(&env.state_dir(), "STP", 1)).unwrap(),
        "task_lock must be released before `tasks stop` returns"
    );
    assert_eq!(env.task_status(1), "blocked");

    // Worktree, committed work, and saved Pi session must all remain intact.
    assert!(
        std::path::Path::new(&rec_before.worktree)
            .join("part1.txt")
            .exists(),
        "worktree and committed part1.txt must be preserved"
    );
    assert!(
        std::path::Path::new(&rec_before.session_file).exists(),
        "saved Pi session must be preserved"
    );

    // Resuming immediately via `tasks run 1` must reuse the same session and merge cleanly.
    let (code, resume_out, resume_err) = env.run_tasks(&["run", "1"], &[]);
    assert_eq!(
        code, 0,
        "resume failed:\nout={resume_out}\nerr={resume_err}"
    );
    assert_eq!(env.task_status(1), "merged");
    assert!(env.repo_dir.join("part1.txt").exists());
    assert!(env.repo_dir.join("part2.txt").exists());

    let sessions: Vec<String> = fs::read_to_string(&seen_sessions)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(sessions.len(), 2);
    assert_eq!(
        sessions[0], sessions[1],
        "resumed run must reuse the exact same Pi session"
    );
}

#[test]
fn stop_surgical_cancellation_during_parallel_run() {
    let env = TestEnv::new("STP");
    env.create_task("Keep running", "body 1");
    env.create_task("Cancel me", "body 2");

    let ready1 = env.tmp.path().join("ready-1");
    let ready2 = env.tmp.path().join("ready-2");
    let gate1 = env.tmp.path().join("gate-1");
    env.install_mock_pi_with_session(&format!(
        r#"case "$TASKS_NUMBER" in
  1)
    touch {ready1:?}
    i=0
    while [ ! -f {gate1:?} ]; do
      i=$((i + 1))
      if [ "$i" -gt 500 ]; then exit 1; fi
      sleep 0.02
    done
    printf 'task 1 done\n' > "$wt/task1.txt"
    git -C "$wt" add task1.txt
    git -C "$wt" commit -q -m "complete task 1"
    echo '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"Task 1 done."}}]}}}}'
    exit 0
    ;;
  2)
    touch {ready2:?}
    sleep 60
    ;;
esac"#,
        ready1 = ready1,
        ready2 = ready2,
        gate1 = gate1,
    ));

    let mut cmd = env.base_cmd(&["run", "--parallel", "1", "2"], &[]);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let parallel_child = ChildGuard::new(cmd.spawn().expect("spawn parallel run"));

    wait_until(
        Duration::from_secs(15),
        "both parallel workers to reach mock pi",
        || ready1.exists() && ready2.exists(),
    );

    // Surgically stop ONLY task 2 using its prefixed ID.
    let (code, stop_out, stop_err) = env.run_tasks(&["stop", "STP-2"], &[]);
    assert_eq!(
        code, 0,
        "stop STP-2 failed:\nout={stop_out}\nerr={stop_err}"
    );
    assert!(stop_out.contains("Stopped STP-2 (Cancel me)"), "{stop_out}");
    assert!(stop_err.is_empty(), "{stop_err}");

    assert_eq!(env.task_status(2), "blocked");
    assert!(
        probe_lock_held(&run_lock_path(&env.state_dir(), 1)).unwrap(),
        "stopping task 2 must leave task 1 running"
    );

    // Let task 1 finish cleanly.
    fs::write(&gate1, b"go").unwrap();
    let parallel_out = parallel_child.wait_with_output().expect("wait parallel");
    assert_eq!(
        parallel_out.status.code(),
        Some(143),
        "parallel run should reflect task 2's SIGTERM exit code while completing task 1: stdout={} stderr={}",
        String::from_utf8_lossy(&parallel_out.stdout),
        String::from_utf8_lossy(&parallel_out.stderr),
    );
    assert_eq!(env.task_status(1), "merged");
    assert_eq!(env.task_status(2), "blocked");
    assert!(env.repo_dir.join("task1.txt").exists());
}

#[test]
fn stop_no_wait_returns_promptly_while_worker_shuts_down() {
    let env = TestEnv::new("STP");
    env.create_task("Slow shutdown", "body 1");

    let ready = env.tmp.path().join("ready");
    // Ignore SIGTERM in mock pi so `tasks` waits its 1s grace period before SIGKILL.
    env.install_mock_pi(&format!(
        "#!/bin/sh\ntrap '' TERM\ntouch {ready:?}\nsleep 60\n",
        ready = ready,
    ));

    let mut guard = ProcessGroupGuard::new();
    let (code, out, err) = env.run_tasks(&["run", "1", "--background"], &[]);
    assert_eq!(code, 0, "background start failed:\nout={out}\nerr={err}");
    let bg_pid = parse_bg_pid(&out);
    guard.push(bg_pid);

    wait_until(Duration::from_secs(10), "mock pi ready", || ready.exists());

    let start = Instant::now();
    let (code, stop_out, stop_err) = env.run_tasks(&["stop", "1", "--no-wait"], &[]);
    let elapsed = start.elapsed();
    assert_eq!(
        code, 0,
        "stop --no-wait failed:\nout={stop_out}\nerr={stop_err}"
    );
    assert!(
        stop_out.contains("Sent SIGTERM to STP-1 (Slow shutdown)")
            && stop_out.contains(&format!("(pid {bg_pid})")),
        "unexpected stdout: {stop_out:?}"
    );
    assert!(stop_err.is_empty(), "{stop_err}");
    assert!(
        elapsed < Duration::from_millis(800),
        "stop --no-wait should return promptly before 1s grace period, took {elapsed:?}"
    );

    // Background worker still finishes shutting down and marks task blocked.
    wait_until(
        Duration::from_secs(10),
        "background worker to finish shutdown after --no-wait",
        || {
            !probe_lock_held(&run_lock_path(&env.state_dir(), 1)).unwrap()
                && !probe_lock_held(&task_lock_path(&env.state_dir(), "STP", 1)).unwrap()
                && !pid_alive(bg_pid)
        },
    );
    assert_eq!(env.task_status(1), "blocked");
}

#[test]
fn stop_multiple_tasks_signals_concurrently_and_handles_partial_failure() {
    let env = TestEnv::new("STP");
    env.create_task("Batch one", "body 1");
    env.create_task("Batch two", "body 2");
    env.create_task("Idle three", "body 3");

    let ready1 = env.tmp.path().join("ready-1");
    let ready2 = env.tmp.path().join("ready-2");
    let term1 = env.tmp.path().join("term-1");
    let term2 = env.tmp.path().join("term-2");
    let clean1 = env.tmp.path().join("clean-1");
    let clean2 = env.tmp.path().join("clean-2");
    // Two-file SIGTERM barrier: each task waits for the OTHER task's SIGTERM
    // marker before exiting cleanly. This succeeds only when `tasks stop`
    // signals all active targets before waiting for any of them.
    env.install_mock_pi(&format!(
        r#"#!/bin/sh
case "$TASKS_NUMBER" in
  1)
    on_term() {{
      touch {term1:?}
      i=0
      while [ ! -f {term2:?} ] && [ "$i" -lt 40 ]; do
        i=$((i + 1))
        sleep 0.02
      done
      if [ -f {term2:?} ]; then touch {clean1:?}; fi
      exit 0
    }}
    trap on_term TERM
    touch {ready1:?}
    while :; do sleep 0.05; done
    ;;
  2)
    on_term() {{
      touch {term2:?}
      i=0
      while [ ! -f {term1:?} ] && [ "$i" -lt 40 ]; do
        i=$((i + 1))
        sleep 0.02
      done
      if [ -f {term1:?} ]; then touch {clean2:?}; fi
      exit 0
    }}
    trap on_term TERM
    touch {ready2:?}
    while :; do sleep 0.05; done
    ;;
esac
"#,
        ready1 = ready1,
        ready2 = ready2,
        term1 = term1,
        term2 = term2,
        clean1 = clean1,
        clean2 = clean2,
    ));

    let mut guard = ProcessGroupGuard::new();
    let (code, out, err) = env.run_tasks(&["run", "--background", "--parallel", "1", "2"], &[]);
    assert_eq!(code, 0, "bg parallel start failed:\nout={out}\nerr={err}");
    for line in out.lines() {
        if let Some(rest) = line.strip_prefix("PID: ") {
            if let Ok(pid) = rest.trim().parse::<libc::pid_t>() {
                guard.push(pid);
            }
        }
    }

    wait_until(
        Duration::from_secs(15),
        "both background workers ready",
        || ready1.exists() && ready2.exists(),
    );

    // Stop active tasks 1 & 2 alongside idle task 3: active tasks stop cleanly
    // in parallel, idle task reports error, overall exit code is 1.
    let (code, stop_out, stop_err) = env.run_tasks(&["stop", "1", "2", "3"], &[]);
    assert_eq!(
        code, 1,
        "partial failure must exit 1:\nout={stop_out}\nerr={stop_err}"
    );
    assert!(
        stop_out.contains("Stopped STP-1 (Batch one)")
            && stop_out.contains("Stopped STP-2 (Batch two)"),
        "expected both active tasks stopped on stdout, got: {stop_out:?}"
    );
    assert!(
        stop_err.contains("STP-3 is not running"),
        "expected idle task error on stderr, got: {stop_err:?}"
    );
    assert!(
        clean1.exists() && clean2.exists(),
        "both tasks must receive SIGTERM before `tasks stop` waits for either"
    );
    assert_eq!(env.task_status(1), "blocked");
    assert_eq!(env.task_status(2), "blocked");
}

#[test]
fn stop_non_running_non_run_lock_archived_missing_and_invalid_args_fail_closed() {
    let env = TestEnv::new("STP");
    env.create_task("Idle task", "body 1");
    env.create_task("Archived task", "body 2");
    let (code, _, err) = env.run_tasks(&["archive", "2"], &[]);
    assert_eq!(code, 0, "archive failed: {err}");

    // 1. Idle task -> exit 1 with clear diagnostic.
    let (code, out, err) = env.run_tasks(&["stop", "1"], &[]);
    assert_eq!(code, 1);
    assert!(out.is_empty(), "{out}");
    assert_eq!(err.trim(), "tasks: STP-1 is not running");

    // 2. Non-run task_lock held (e.g. merge/edit) -> distinguished from idle.
    let task_lock = StateLock::try_exclusive(&task_lock_path(&env.state_dir(), "STP", 1)).unwrap();
    let (code, out, err) = env.run_tasks(&["stop", "1"], &[]);
    drop(task_lock);
    assert_eq!(code, 1);
    assert!(out.is_empty(), "{out}");
    assert!(
        err.contains("STP-1 is not running an agent") && err.contains("another task operation"),
        "got: {err:?}"
    );

    // 3. Archived task -> exit 1.
    let (code, out, err) = env.run_tasks(&["stop", "2"], &[]);
    assert_eq!(code, 1);
    assert!(out.is_empty(), "{out}");
    assert!(
        err.contains("STP-2 is archived; run 'tasks unarchive STP-2' first"),
        "got: {err:?}"
    );

    // 4. Missing task -> exit 1.
    let (code, out, err) = env.run_tasks(&["stop", "99"], &[]);
    assert_eq!(code, 1);
    assert!(out.is_empty(), "{out}");
    assert!(
        err.contains("STP-99") && err.contains("task not found"),
        "got: {err:?}"
    );

    // 5. Missing, duplicate, wrong-prefix, and typo arguments -> exit 2 before signaling.
    let (code, _, err) = env.run_tasks(&["stop"], &[]);
    assert_eq!(code, 2, "{err}");

    for dup in [&["stop", "1", "1"][..], &["stop", "1", "STP-1"][..]] {
        let (code, _, err) = env.run_tasks(dup, &[]);
        assert_eq!(code, 2, "{dup:?}: {err}");
        assert!(err.contains("duplicate task number: STP-1"), "{err}");
    }

    let (code, _, err) = env.run_tasks(&["stop", "OTHER-1"], &[]);
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("unexpected task prefix OTHER"), "{err}");

    let (code, _, err) = env.run_tasks(&["stpo", "1"], &[]);
    assert_eq!(code, 2, "{err}");
    assert_eq!(
        err.trim(),
        "tasks: subcommand `stpo` does not exist; did you mean `stop`?"
    );
}

#[test]
fn stop_inside_git_dir_fails_closed() {
    let env = TestEnv::new("STP");
    env.create_task("Git dir check", "body 1");

    let git_dir = env.repo_dir.join(".git");
    let out = tasks_cmd(&git_dir, env.tmp.path())
        .args(["stop", "1"])
        .output()
        .expect("run tasks stop inside .git");
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("run task commands from a worktree or project root"),
        "expected fail-closed .git/ diagnostic, got: {stderr:?}"
    );
}

#[test]
fn stop_honors_sigint_while_waiting_for_lock_release() {
    let env = TestEnv::new("STP");
    env.create_task("Interrupt wait", "body 1");

    let state_dir = env.state_dir();
    fs::create_dir_all(&state_dir).unwrap();
    let got_term = env.tmp.path().join("holder-got-term");
    let holder_ready = env.tmp.path().join("holder-ready");

    // Hold `run-1.lock` in this test process and point `claim-1.json` at a
    // stub child that catches SIGTERM, writes `got_term`, and stays alive so
    // `tasks stop 1` deterministically enters its wait loop after signaling.
    let run_lock = StateLock::try_exclusive(&run_lock_path(&state_dir, 1)).unwrap();
    let mut holder_cmd = std::process::Command::new("/bin/sh");
    holder_cmd
        .args([
            "-c",
            &format!(
                "trap 'touch {got_term:?}' TERM; touch {ready:?}; while :; do sleep 0.1; done",
                got_term = got_term,
                ready = holder_ready,
            ),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let holder = ChildGuard::new(holder_cmd.spawn().expect("spawn stub holder"));
    wait_until(Duration::from_secs(5), "stub holder ready", || {
        holder_ready.exists()
    });
    write_task_session(
        &state_dir,
        1,
        &TaskSessionRecord {
            worktree: env.repo_dir.display().to_string(),
            branch: "task/stp-1".to_string(),
            pid: Some(holder.pid() as u32),
            ..Default::default()
        },
    )
    .unwrap();

    let mut stop_cmd = env.base_cmd(&["stop", "1"], &[]);
    stop_cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let stop_child = ChildGuard::new(stop_cmd.spawn().expect("spawn tasks stop"));
    let stop_pid = stop_child.pid();

    wait_until(
        Duration::from_secs(5),
        "tasks stop to send SIGTERM and enter wait loop",
        || got_term.exists(),
    );
    let _ = send_signal(stop_pid, libc::SIGINT);
    let status = stop_child.wait().expect("wait interrupted tasks stop");
    drop(run_lock);
    drop(holder);

    assert_eq!(
        status.signal(),
        Some(libc::SIGINT),
        "tasks stop should terminate promptly on SIGINT, got status={status:?}"
    );
}
