use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use crate::common::{ProcessGroupGuard, pid_alive};
use crate::fixtures::{
    ChildGuard, TestEnv, clean_env, mock_pi_session_script, parse_bg_pid, parse_bg_pids, run_git,
    wait_until,
};

use tasks::cli::workflow::{
    WorkflowError, ensure_task_worktree, launch_pi_with_detached, legacy_session_launch_path,
    read_task_session, run_lock_path, task_lock_path,
};
use tasks::config::UserConfig;
use tasks::discovery::{OpenHooks, lexically_clean, open_fail_closed};
use tasks::state::{StateLock, probe_lock_held};
use tasks::store::TaskStore;
use tasks::terminal::Presentation;
use tasks::transactions::SignatureEnv;
use tempfile::TempDir;

fn install_foreground_mock_pi(env: &TestEnv, capture_dir: Option<&Path>) {
    let capture_snippet = match capture_dir {
        Some(dir) => format!(
            r#"cap="{cap}/run-${{TASKS_NUMBER}}.txt"
{{
  printf 'PWD=%s\n' "$(pwd -P)"
  printf 'TASKS_ID=%s\n' "${{TASKS_ID:-}}"
  printf 'TASKS_NUMBER=%s\n' "${{TASKS_NUMBER:-}}"
  for a in "$@"; do
    printf 'ARG=%s\n' "$a"
  done
}} > "$cap"
"#,
            cap = dir.display()
        ),
        None => String::new(),
    };

    env.install_mock_pi_with_session(&format!(
        r#"{capture_snippet}cd "$wt"
printf 'work for %s\n' "${{TASKS_NUMBER}}" > "task-${{TASKS_NUMBER}}.txt"
git add "task-${{TASKS_NUMBER}}.txt"
git commit -q -m "feat: task ${{TASKS_NUMBER}}"
echo '{{"type":"tool_execution_start","toolName":"bash"}}'
echo '{{"type":"tool_execution_end","toolName":"bash","isError":true}}'
echo '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"Summary for task '"${{TASKS_NUMBER}}"'"}}]}}}}'"#
    ));
}

#[test]
fn tasks_run_foreground_merges_with_model_alias_prompt_and_progress() {
    let env = TestEnv::new("DEMO");
    env.write_user_config("models:\n  aliases:\n    fast: provider/fast-model:medium\n");
    env.create_task("First task", "Implement first");

    let capture_dir = env.tmp.path().join("captures");
    fs::create_dir(&capture_dir).unwrap();
    install_foreground_mock_pi(&env, Some(&capture_dir));

    let (code, out, err) = env.run_tasks(
        &["run", "1", "--model", "fast", "--prompt", "Extra focus"],
        &[],
    );
    assert_eq!(code, 0, "tasks run 1 failed:\nout={out}\nerr={err}");
    assert!(out.contains("Running bash..."), "out={out}");
    assert!(
        out.contains("bash reported an error (see `tasks tail`)."),
        "out={out}"
    );
    assert!(out.contains("Summary for task 1"), "out={out}");
    assert!(
        out.contains("DEMO-1 (First task) merged into local main."),
        "out={out}"
    );
    assert_eq!(env.task_status(1), "merged");
    assert_eq!(
        fs::read_to_string(env.repo_dir.join("task-1.txt")).unwrap(),
        "work for 1\n"
    );

    let cap1 = fs::read_to_string(capture_dir.join("run-1.txt")).unwrap();
    assert!(
        cap1.contains(&format!("PWD={}\n", env.repo_dir.display())),
        "expected pi cwd to be repo container, got:\n{cap1}"
    );
    assert!(cap1.contains("TASKS_ID=DEMO-1\n"), "{cap1}");
    assert!(cap1.contains("TASKS_NUMBER=1\n"), "{cap1}");
    assert!(cap1.contains("ARG=--mode\nARG=json\n"), "{cap1}");
    assert!(
        cap1.contains("ARG=--model\nARG=provider/fast-model:medium\n"),
        "expected resolved model alias, got:\n{cap1}"
    );
    assert!(
        cap1.contains("Extra focus"),
        "expected custom prompt, got:\n{cap1}"
    );
}

#[test]
fn tasks_run_no_merge_leaves_task_done_without_merging() {
    let env = TestEnv::new("DEMO");
    env.create_task("No merge task", "Implement second");
    install_foreground_mock_pi(&env, None);

    let (code, out, err) = env.run_tasks(&["run", "1", "--no-merge"], &[]);
    assert_eq!(code, 0, "tasks run 1 --no-merge failed:\n{out}\n{err}");
    assert!(out.contains("DEMO-1 (No merge task) ready for review."));
    assert_eq!(env.task_status(1), "done");
    assert!(!env.repo_dir.join("task-1.txt").exists());
}

#[test]
fn tasks_run_sequential_multi_task_merges_both_in_order() {
    let env = TestEnv::new("DEMO");
    env.create_task("Seq one", "Implement third");
    env.create_task("Seq two", "Implement fourth");
    install_foreground_mock_pi(&env, None);

    let (code, out, err) = env.run_tasks(&["run", "1", "2"], &[]);
    assert_eq!(code, 0, "tasks run 1 2 failed:\n{out}\n{err}");
    assert_eq!(env.task_status(1), "merged");
    assert_eq!(env.task_status(2), "merged");
    assert!(env.repo_dir.join("task-1.txt").exists());
    assert!(env.repo_dir.join("task-2.txt").exists());
    run_git(&env.repo_dir, &["fsck", "--strict"]);
}

fn assert_run_blocked_with_status_reason(
    title: &str,
    mock_pi: &str,
    expected_code: i32,
    expected_reason: &str,
) {
    let env = TestEnv::new("BLK");
    env.create_task(title, "body");
    env.install_mock_pi(mock_pi);

    let (code, _, err) = env.run_tasks(&["run", "1"], &[]);
    assert_eq!(code, expected_code, "task 1 should exit {expected_code}");
    assert!(
        err.contains(expected_reason),
        "stderr missing {expected_reason:?}: {err:?}"
    );
    assert_eq!(
        env.task_status(1),
        "blocked",
        "task 1 must be marked blocked"
    );

    let (code, status_json, err) = env.run_tasks(&["status", "--json"], &[]);
    assert_eq!(code, 0, "status --json failed: {err}");
    let v: serde_json::Value = serde_json::from_str(&status_json).unwrap();
    let tasks = v["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 1);
    let entry = &tasks[0];
    assert_eq!(entry["number"].as_u64(), Some(1));
    assert_eq!(entry["status"], "blocked");
    assert!(
        entry["reason"]
            .as_str()
            .unwrap_or("")
            .contains(expected_reason),
        "reason mismatch: {entry}"
    );
}

#[test]
fn tasks_run_blocks_on_nonzero_exit_and_records_status_reason() {
    assert_run_blocked_with_status_reason(
        "Nonzero exit",
        "#!/bin/sh\nexit 9\n",
        9,
        "exited with status 9",
    );
}

#[test]
fn tasks_run_blocks_on_json_stop_reason_error_and_records_status_reason() {
    assert_run_blocked_with_status_reason(
        "Stop reason error",
        r#"#!/bin/sh
echo '{"type":"message_end","message":{"role":"assistant","stopReason":"error","errorMessage":"upstream rate limit","content":[{"type":"text","text":"failed"}]}}'
exit 0
"#,
        1,
        "upstream rate limit",
    );
}

#[test]
fn tasks_run_blocks_on_needs_attention_and_records_status_reason() {
    assert_run_blocked_with_status_reason(
        "Needs attention",
        r#"#!/bin/sh
echo '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Needs attention: missing fixture data"}]}}'
exit 0
"#,
        1,
        "Needs attention: missing fixture data",
    );
}

#[test]
fn tasks_run_blocks_on_dirty_worktree_and_records_status_reason() {
    let script = mock_pi_session_script(
        r#"printf 'uncommitted\n' > "$wt/dirty.txt"
echo '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Left dirty."}]}}'
exit 0"#,
    );
    assert_run_blocked_with_status_reason("Dirty worktree", &script, 1, "worktree is dirty:");
}

#[test]
fn tasks_run_blocks_on_branch_switch_and_records_status_reason() {
    let script = mock_pi_session_script(
        r#"git -C "$wt" checkout -q -b stray-branch
echo '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Switched branch."}]}}'
exit 0"#,
    );
    assert_run_blocked_with_status_reason("Branch switch", &script, 1, "changed the task branch");
}

#[test]
fn tasks_pi_interactive_commit_marks_done_resumes_session_and_omits_osc7501() {
    let env = TestEnv::new("PI");
    env.write_user_config(
        "models:\n  aliases:\n    smart: provider/opus:high\nterminal:\n  status: true\n",
    );
    env.create_task("Interactive commit", "body 1");

    let cap_dir = env.tmp.path().join("pi-cap");
    fs::create_dir(&cap_dir).unwrap();
    env.install_mock_pi_with_session(&format!(
        r#"log="{cap}/pi-${{PI_CALL:-1}}.txt"
{{
  printf 'TASKS_ID=%s\n' "${{TASKS_ID:-}}"
  printf 'TASKS_NUMBER=%s\n' "${{TASKS_NUMBER:-}}"
  for a in "$@"; do
    printf 'ARG=%s\n' "$a"
  done
  printf 'SESSION=%s\n' "$session"
}} > "$log"
if [ "${{PI_CALL:-1}}" = "1" ]; then
  printf 'interactive work\n' > "$wt/pi-1.txt"
  git -C "$wt" add pi-1.txt
  git -C "$wt" commit -q -m "feat: interactive pi 1"
fi
exit 0"#,
        cap = cap_dir.display()
    ));

    // Committing marks `done` (does NOT merge into `main`) and emits no OSC 7501.
    let (code, pty_out) = env.run_tasks_in_pty(
        &[
            "pi",
            "1",
            "--model",
            "smart",
            "--prompt",
            "Check edge cases",
        ],
        &[("TMUX", "/tmp/tmux-1000/default,1,0"), ("PI_CALL", "1")],
    );
    assert_eq!(code, 0, "tasks pi 1 failed:\n{pty_out}");
    assert!(
        !pty_out.contains("7501;"),
        "interactive `tasks pi` must never emit OSC 7501: {pty_out:?}"
    );
    assert!(
        pty_out.contains("PI-1 (Interactive commit) ready for review."),
        "pty_out={pty_out:?}"
    );
    assert_eq!(env.task_status(1), "done");
    assert!(
        !env.repo_dir.join("pi-1.txt").exists(),
        "interactive `tasks pi` must not auto-merge into main"
    );

    let cap1 = fs::read_to_string(cap_dir.join("pi-1.txt")).unwrap();
    assert!(!cap1.contains("ARG=--mode\n"), "pi passed --mode:\n{cap1}");
    assert!(
        cap1.contains("ARG=--model\nARG=provider/opus:high\n"),
        "{cap1}"
    );
    assert!(cap1.contains("Check edge cases"), "{cap1}");
    let session_1 = cap1
        .lines()
        .find_map(|l| l.strip_prefix("SESSION="))
        .unwrap()
        .to_string();

    // Resuming `tasks pi 1` on a `done` task reuses the exact same session file and stays `done`.
    let (code, pty_out2) = env.run_tasks_in_pty(&["pi", "1"], &[("PI_CALL", "2")]);
    assert_eq!(code, 0, "resume tasks pi 1 failed:\n{pty_out2}");
    assert!(
        pty_out2.contains("PI-1 (Interactive commit) ready for review."),
        "unexpected resume output:\n{pty_out2:?}"
    );
    assert_eq!(env.task_status(1), "done");
    let cap1_resume = fs::read_to_string(cap_dir.join("pi-2.txt")).unwrap();
    let session_2 = cap1_resume
        .lines()
        .find_map(|l| l.strip_prefix("SESSION="))
        .unwrap();
    assert_eq!(session_2, session_1, "resume must reuse session file");
}

#[test]
fn tasks_pi_interactive_no_commit_on_open_task_marks_blocked() {
    let env = TestEnv::new("PI");
    env.create_task("Interactive no commit", "body");
    env.install_mock_pi("#!/bin/sh\nexit 0\n");

    let (code, pty_out) = env.run_tasks_in_pty(&["pi", "1"], &[]);
    assert_eq!(code, 1, "pty_out={pty_out:?}");
    assert!(
        pty_out.contains("without implementation commits"),
        "expected no-commits blocked error, got: {pty_out:?}"
    );
    assert_eq!(env.task_status(1), "blocked");
}

#[test]
fn tasks_pi_interactive_nonzero_exit_propagates_code_and_marks_blocked() {
    let env = TestEnv::new("PI");
    env.create_task("Interactive fail", "body");
    env.install_mock_pi("#!/bin/sh\nexit 4\n");

    let (code, pty_out) = env.run_tasks_in_pty(&["pi", "1"], &[]);
    assert_eq!(code, 4, "pty_out={pty_out:?}");
    assert!(pty_out.contains("exited with status 4"), "got: {pty_out:?}");
    assert_eq!(env.task_status(1), "blocked");
}

/// Covers foreground `tasks go`:
/// - default target branch (`main`) with resolved `--model` and custom `--prompt`
/// - custom `--topic` branch (deferred topic creation, merges into topic without touching `main`)
/// - emits OSC 7501 `working` -> `done` on stderr TTY inside tmux.
#[test]
fn tasks_go_foreground_default_topic_and_osc7501() {
    let env = TestEnv::new("GO");
    env.write_user_config(
        "models:\n  aliases:\n    fast: provider/mini:low\nterminal:\n  status: true\n",
    );

    let cap_dir = env.tmp.path().join("go-cap");
    fs::create_dir(&cap_dir).unwrap();
    env.install_mock_pi_with_session(&format!(
        r#"printf '%s\n' "$@" > "{cap}/go-${{TASKS_NUMBER}}.args"
cd "$wt"
printf 'go-%s\n' "${{TASKS_NUMBER}}" > "go-${{TASKS_NUMBER}}.txt"
git add "go-${{TASKS_NUMBER}}.txt"
git commit -q -m "feat: go task ${{TASKS_NUMBER}}"
echo '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"Completed go task '"${{TASKS_NUMBER}}"'"}}]}}}}'"#,
        cap = cap_dir.display()
    ));

    // 1. Default target branch (`main`) with `--model` and `--prompt`.
    let (code, out, err) = env.run_tasks(
        &[
            "go",
            "Ship widget",
            "--model",
            "fast",
            "--prompt",
            "Write unit tests",
        ],
        &[],
    );
    assert_eq!(code, 0, "tasks go failed:\nout={out}\nerr={err}");
    assert!(out.contains("GO-1 (Ship widget) merged into local main."));
    assert_eq!(env.task_status(1), "merged");
    assert_eq!(
        fs::read_to_string(env.repo_dir.join("go-1.txt")).unwrap(),
        "go-1\n"
    );
    let args1 = fs::read_to_string(cap_dir.join("go-1.args")).unwrap();
    assert!(args1.contains("--mode\njson\n"), "{args1}");
    assert!(args1.contains("--model\nprovider/mini:low\n"), "{args1}");
    assert!(args1.contains("Write unit tests"), "{args1}");

    // 2. Custom `--topic feature/go-stream` creates deferred branch & merges there, leaving `main` clean.
    let (code, out, err) =
        env.run_tasks(&["go", "Topic stream", "--topic", "feature/go-stream"], &[]);
    assert_eq!(code, 0, "tasks go --topic failed:\nout={out}\nerr={err}");
    assert!(out.contains("GO-2 (Topic stream) merged into local feature/go-stream."));
    assert_eq!(env.task_status(2), "merged");
    assert!(!env.repo_dir.join("go-2.txt").exists());
    let topic_blob = run_git(
        &env.repo_dir,
        &["show", "refs/heads/feature/go-stream:go-2.txt"],
    );
    assert_eq!(topic_blob, "go-2\n");

    // 3. Foreground `tasks go` in a real PTY inside tmux emits OSC 7501 working -> done.
    let (code, pty_out) = env.run_tasks_in_pty(
        &["go", "TTY osc check"],
        &[("TMUX", "/tmp/tmux-1000/default,1,0")],
    );
    assert_eq!(code, 0, "tasks go in PTY failed:\n{pty_out}");
    assert!(
        pty_out.contains("7501;state=working:") && pty_out.contains("7501;state=done:"),
        "expected working -> done OSC 7501 in PTY output: {pty_out:?}"
    );
    assert_eq!(env.task_status(3), "merged");
}

fn install_parallel_barrier_mock_pi(env: &TestEnv) {
    env.install_mock_pi_with_session(
        r#"cd "$wt"
printf 'parallel-%s\n' "${TASKS_NUMBER}" > "par-${TASKS_NUMBER}.txt"
git add "par-${TASKS_NUMBER}.txt"
git commit -q -m "feat: parallel ${TASKS_NUMBER}"
if [ -n "${BARRIER_DIR:-}" ] && [ -n "${BARRIER_COUNT:-}" ]; then
  : > "${BARRIER_DIR}/ready-${TASKS_NUMBER}"
  i=0
  while :; do
    set -- "${BARRIER_DIR}"/ready-*
    [ "$#" -ge "${BARRIER_COUNT}" ] && break
    i=$((i + 1))
    if [ "$i" -gt 400 ]; then
      echo "barrier timeout" >&2
      exit 1
    fi
    sleep 0.05
  done
fi
echo '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Done '"${TASKS_NUMBER}"'"}]}}'"#,
    );
}

#[test]
fn tasks_run_parallel_four_way_barrier_merges_all_without_corruption() {
    let env = TestEnv::new("PAR");
    for i in 1..=4 {
        env.create_task(&format!("Parallel task {i}"), &format!("body {i}"));
    }
    install_parallel_barrier_mock_pi(&env);

    let barrier_dir = env.tmp.path().join("barrier-4");
    fs::create_dir(&barrier_dir).unwrap();

    let (code, out, err) = env.run_tasks(
        &["run", "--parallel", "1", "2", "3", "4"],
        &[
            ("BARRIER_DIR", barrier_dir.to_str().unwrap()),
            ("BARRIER_COUNT", "4"),
        ],
    );
    assert_eq!(code, 0, "4-way parallel run failed:\nout={out}\nerr={err}");
    assert_eq!(
        out,
        "PAR-1  merged  Parallel task 1\n\
         PAR-2  merged  Parallel task 2\n\
         PAR-3  merged  Parallel task 3\n\
         PAR-4  merged  Parallel task 4\n"
    );
    for n in 1..=4 {
        assert_eq!(env.task_status(n), "merged");
        assert_eq!(
            fs::read_to_string(env.repo_dir.join(format!("par-{n}.txt"))).unwrap(),
            format!("parallel-{n}\n")
        );
        let wt_md = env
            .repo_dir
            .join("tasks")
            .join(format!("PAR-{n} Parallel task {n}.md"));
        assert!(
            fs::read_to_string(&wt_md)
                .unwrap()
                .contains("Status: merged"),
            "tasks/ worktree missing merged status for PAR-{n}"
        );
    }
    run_git(&env.repo_dir, &["fsck", "--strict"]);
}

#[test]
fn tasks_run_parallel_waits_for_merge_lock_contention() {
    let env = TestEnv::new("PAR");
    for i in 1..=3 {
        env.create_task(&format!("Parallel task {i}"), &format!("body {i}"));
    }
    install_parallel_barrier_mock_pi(&env);

    let state_dir = env.state_dir();
    let merge_lock_path = state_dir.join("merge.lock");
    let merge_barrier = env.tmp.path().join("barrier-merge-lock");
    fs::create_dir(&merge_barrier).unwrap();

    let held_merge_lock = StateLock::try_exclusive(&merge_lock_path).unwrap();
    let child = ChildGuard::new(
        env.base_cmd(
            &["run", "--parallel", "1", "2", "3"],
            &[
                ("BARRIER_DIR", merge_barrier.to_str().unwrap()),
                ("BARRIER_COUNT", "3"),
            ],
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn parallel merge-lock test"),
    );

    // Wait until all 3 mock pi workers have passed the barrier, exited,
    // recorded their summaries, and released their run locks while still
    // holding their task locks (blocked on `merge.lock`).
    wait_until(
        Duration::from_secs(20),
        "all 3 workers entering merge.lock contention",
        || {
            (1..=3).all(|n| {
                let summary_ready = read_task_session(&state_dir, n)
                    .ok()
                    .flatten()
                    .is_some_and(|rec| !rec.summary.is_empty());
                let run_released = !probe_lock_held(&run_lock_path(&state_dir, n)).unwrap_or(true);
                let task_held =
                    probe_lock_held(&task_lock_path(&state_dir, "PAR", n)).unwrap_or(false);
                summary_ready && run_released && task_held
            })
        },
    );
    assert!(
        !env.repo_dir.join("par-1.txt").exists()
            && !env.repo_dir.join("par-2.txt").exists()
            && !env.repo_dir.join("par-3.txt").exists(),
        "no worker may merge into main while merge.lock is exclusively held"
    );
    drop(held_merge_lock);

    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "merge.lock contention run failed:\nstdout={stdout}\nstderr={stderr}"
    );
    for n in 1..=3 {
        assert_eq!(env.task_status(n), "merged");
        assert_eq!(
            fs::read_to_string(env.repo_dir.join(format!("par-{n}.txt"))).unwrap(),
            format!("parallel-{n}\n")
        );
    }
    run_git(&env.repo_dir, &["fsck", "--strict"]);
}

#[test]
fn tasks_run_parallel_waits_for_metadata_lock_contention() {
    let env = TestEnv::new("PAR");
    for i in 1..=2 {
        env.create_task(&format!("Parallel task {i}"), &format!("body {i}"));
    }
    install_parallel_barrier_mock_pi(&env);

    let state_dir = env.state_dir();
    let metadata_lock_path = state_dir.join("lock");
    let held_meta_lock = StateLock::try_exclusive(&metadata_lock_path).unwrap();
    let child = ChildGuard::new(
        env.base_cmd(&["run", "--parallel", "1", "2"], &[])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn parallel metadata-lock test"),
    );

    // Wait until both workers have acquired their run locks and reached the
    // `commit_status_for_topic(..., "active")` call blocked on `metadata_lock_path`.
    wait_until(
        Duration::from_secs(20),
        "both workers reaching metadata lock contention",
        || {
            probe_lock_held(&run_lock_path(&state_dir, 1)).unwrap_or(false)
                && probe_lock_held(&run_lock_path(&state_dir, 2)).unwrap_or(false)
        },
    );
    assert_eq!(
        env.task_status(1),
        "open",
        "task 1 must not transition while metadata lock is held"
    );
    assert_eq!(
        env.task_status(2),
        "open",
        "task 2 must not transition while metadata lock is held"
    );
    drop(held_meta_lock);

    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "metadata lock contention run failed:\nstdout={stdout}\nstderr={stderr}"
    );
    for n in 1..=2 {
        assert_eq!(env.task_status(n), "merged");
        assert_eq!(
            fs::read_to_string(env.repo_dir.join(format!("par-{n}.txt"))).unwrap(),
            format!("parallel-{n}\n")
        );
    }
    run_git(&env.repo_dir, &["fsck", "--strict"]);
}

fn install_background_mock_pi(env: &TestEnv, cap_dir: Option<&Path>) {
    let cap_line = match cap_dir {
        Some(dir) => format!(
            "printf '%s\\n' \"$@\" > \"{cap}/bg-${{TASKS_NUMBER}}.args\"\n",
            cap = dir.display()
        ),
        None => String::new(),
    };
    env.install_mock_pi_with_session(&format!(
        r#"{cap_line}if [ -n "${{BG_GATE:-}}" ]; then
  i=0
  while [ ! -f "${{BG_GATE}}" ]; do
    i=$((i + 1))
    if [ "$i" -gt 400 ]; then
      echo "bg gate timeout" >&2
      exit 1
    fi
    sleep 0.02
  done
fi
cd "$wt"
printf 'bg-%s\n' "${{TASKS_NUMBER}}" > "bg-${{TASKS_NUMBER}}.txt"
git add "bg-${{TASKS_NUMBER}}.txt"
git commit -q -m "feat: background ${{TASKS_NUMBER}}"
echo '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"BG done '"${{TASKS_NUMBER}}"'"}}]}}}}'"#
    ));
}

#[test]
fn tasks_run_background_returns_immediately_and_forwards_model_and_prompt() {
    let env = TestEnv::new("BG");
    env.write_user_config(
        "models:\n  aliases:\n    fast: provider/bg-model:low\nterminal:\n  status: true\n",
    );
    env.create_task("Background task 1", "body 1");

    let cap_dir = env.tmp.path().join("bg-cap");
    fs::create_dir(&cap_dir).unwrap();
    let gate_file = env.tmp.path().join("bg-release");
    install_background_mock_pi(&env, Some(&cap_dir));

    let mut guard = ProcessGroupGuard::new();

    let start = Instant::now();
    let (code, out, err) = env.run_tasks(
        &[
            "run",
            "1",
            "--background",
            "--model",
            "fast",
            "--prompt",
            "BG custom",
        ],
        &[
            ("BG_GATE", gate_file.to_str().unwrap()),
            ("TMUX", "/tmp/tmux-1000/default,1,0"),
        ],
    );
    assert_eq!(code, 0, "run --background failed:\nout={out}\nerr={err}");
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "run --background should return immediately, took {:?}",
        start.elapsed()
    );
    assert!(
        out.contains("BG-1: Background task 1\n")
            && out.contains("Topic: main\n")
            && out.contains("Checkout: ")
            && out.contains("Session: ")
            && out.contains("Log: ")
            && out.contains("PID: "),
        "unexpected stdout: {out:?}"
    );
    assert!(!out.contains("7501;") && !err.contains("7501;"));
    let pid1 = parse_bg_pid(&out);
    guard.push(pid1);

    // Wait until detached runner reaches mock `pi` (args file created), proving it's running asynchronously.
    wait_until(
        Duration::from_secs(10),
        "background mock pi for task 1 to start",
        || cap_dir.join("bg-1.args").exists(),
    );
    assert!(!env.repo_dir.join("bg-1.txt").exists());
    // Release the gate and wait for background completion.
    fs::write(&gate_file, b"go").unwrap();
    wait_until(
        Duration::from_secs(15),
        "background task 1 to merge and exit",
        || env.task_status(1) == "merged" && !pid_alive(pid1),
    );
    assert_eq!(
        fs::read_to_string(env.repo_dir.join("bg-1.txt")).unwrap(),
        "bg-1\n"
    );
    let args1 = fs::read_to_string(cap_dir.join("bg-1.args")).unwrap();
    assert!(args1.contains("--mode\njson\n"), "{args1}");
    assert!(
        args1.contains("--model\nprovider/bg-model:low\n"),
        "{args1}"
    );
    assert!(args1.contains("BG custom"), "{args1}");
}

#[test]
fn tasks_run_background_no_merge_leaves_task_done() {
    let env = TestEnv::new("BG");
    env.create_task("Background no merge", "body");
    install_background_mock_pi(&env, None);

    let mut guard = ProcessGroupGuard::new();
    let (code, out, err) = env.run_tasks(&["run", "1", "--background", "--no-merge"], &[]);
    assert_eq!(code, 0, "run --background --no-merge failed: {err}");
    let pid = parse_bg_pid(&out);
    guard.push(pid);
    wait_until(
        Duration::from_secs(15),
        "background --no-merge task 1 to finish",
        || env.task_status(1) == "done" && !pid_alive(pid),
    );
    assert!(!env.repo_dir.join("bg-1.txt").exists());
}

#[test]
fn tasks_run_background_parallel_merges_all_tasks() {
    let env = TestEnv::new("BG");
    env.create_task("Background parallel 1", "body 1");
    env.create_task("Background parallel 2", "body 2");
    install_background_mock_pi(&env, None);

    let mut guard = ProcessGroupGuard::new();
    let (code, out, err) = env.run_tasks(&["run", "--background", "--parallel", "1", "2"], &[]);
    assert_eq!(code, 0, "run --background --parallel failed: {err}");
    let pids = parse_bg_pids(&out);
    assert_eq!(pids.len(), 2, "expected 2 detached PIDs, got: {out:?}");
    guard.extend(pids.iter().copied());
    wait_until(
        Duration::from_secs(15),
        "background parallel tasks 1 & 2 to merge and exit",
        || {
            env.task_status(1) == "merged"
                && env.task_status(2) == "merged"
                && pids.iter().all(|&p| !pid_alive(p))
        },
    );
    assert_eq!(
        fs::read_to_string(env.repo_dir.join("bg-1.txt")).unwrap(),
        "bg-1\n"
    );
    assert_eq!(
        fs::read_to_string(env.repo_dir.join("bg-2.txt")).unwrap(),
        "bg-2\n"
    );
    run_git(&env.repo_dir, &["fsck", "--strict"]);
}

/// Covers `tasks go --background` (including `--topic`, `--model`, `--prompt`):
/// commits the task immediately, returns the detached PID without waiting for
/// `pi`, and merges the resulting commit into the topic branch asynchronously.
#[test]
fn tasks_go_background_creates_task_immediately_and_merges_detached() {
    let env = TestEnv::new("GOBG");
    env.write_user_config("models:\n  aliases:\n    fast: provider/gobg:medium\n");

    let cap_dir = env.tmp.path().join("gobg-cap");
    fs::create_dir(&cap_dir).unwrap();
    let gate_file = env.tmp.path().join("gobg-release");
    env.install_mock_pi_with_session(&format!(
        r#"printf '%s\n' "$@" > "{cap}/gobg-${{TASKS_NUMBER}}.args"
i=0
while [ ! -f "{gate}" ]; do
  i=$((i + 1))
  if [ "$i" -gt 400 ]; then
    echo "gobg gate timeout" >&2
    exit 1
  fi
  sleep 0.02
done
cd "$wt"
printf 'gobg-impl\n' > "gobg-1.txt"
git add gobg-1.txt
git commit -q -m "feat: go background"
echo '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"Go background complete."}}]}}}}'"#,
        cap = cap_dir.display(),
        gate = gate_file.display()
    ));

    let mut guard = ProcessGroupGuard::new();
    let start = Instant::now();
    let (code, out, err) = env.run_tasks(
        &[
            "go",
            "Async feature",
            "--background",
            "--topic",
            "feature/async-go",
            "--model",
            "fast",
            "--prompt",
            "Run asynchronously",
        ],
        &[("TMUX", "/tmp/tmux-1000/default,1,0")],
    );
    assert_eq!(
        code, 0,
        "tasks go --background failed:\nout={out}\nerr={err}"
    );
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "tasks go --background should return promptly, took {:?}",
        start.elapsed()
    );
    assert!(
        out.contains("GOBG-1 Async feature.md\n")
            && out.contains("GOBG-1: Async feature\n")
            && out.contains("Topic: feature/async-go\n")
            && out.contains("Checkout: ")
            && out.contains("Session: ")
            && out.contains("Log: ")
            && out.contains("PID: "),
        "unexpected stdout: {out:?}"
    );
    assert!(!out.contains("7501;") && !err.contains("7501;"));
    let pid = parse_bg_pid(&out);
    guard.push(pid);

    // Task already exists on `refs/heads/tasks` immediately after `tasks go --background` returns.
    let (list_code, list_out, _) = env.run_tasks(&["list", "all"], &[]);
    assert_eq!(list_code, 0);
    assert!(list_out.contains("GOBG-1\t"), "list_out={list_out:?}");

    wait_until(
        Duration::from_secs(10),
        "detached go runner to invoke mock pi",
        || cap_dir.join("gobg-1.args").exists(),
    );
    fs::write(&gate_file, b"go").unwrap();

    wait_until(
        Duration::from_secs(15),
        "go --background task to merge into feature/async-go and exit",
        || env.task_status(1) == "merged" && !pid_alive(pid),
    );
    assert!(
        !env.repo_dir.join("gobg-1.txt").exists(),
        "commit should land on feature/async-go, not main"
    );
    let blob = run_git(
        &env.repo_dir,
        &["show", "refs/heads/feature/async-go:gobg-1.txt"],
    );
    assert_eq!(blob, "gobg-impl\n");

    let args = fs::read_to_string(cap_dir.join("gobg-1.args")).unwrap();
    assert!(args.contains("--mode\njson\n"), "{args}");
    assert!(args.contains("--model\nprovider/gobg:medium\n"), "{args}");
    assert!(args.contains("Run asynchronously"), "{args}");
}

#[test]
fn launch_pi_refreshes_stale_store_snapshot_after_task_lock() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    fs::write(repo_dir.join("README.md"), "# Demo\n").unwrap();
    run_git(&repo_dir, &["add", "README.md"]);
    run_git(&repo_dir, &["commit", "-m", "initial"]);

    let d_env = clean_env(tmp.path());
    let sig_env = SignatureEnv {
        fallback_unix_secs: 1_717_245_000,
        author_name: Some("Tester".into()),
        author_email: Some("tester@example.invalid".into()),
        committer_name: Some("Tester".into()),
        committer_email: Some("tester@example.invalid".into()),
        ..Default::default()
    };

    let opened = open_fail_closed(&repo_dir, &d_env, &OpenHooks::default()).unwrap();
    // Initialize WITHOUT checking out `tasks/` so `checked_out == false`.
    let mut init_store = TaskStore::init(&opened, &d_env, "REF", None, &sig_env, false).unwrap();
    init_store
        .create_task("First task", None, "Details 1", &sig_env, false)
        .unwrap();
    init_store
        .create_task("Second task", None, "Details 2", &sig_env, false)
        .unwrap();

    // Capture two stale snapshots BEFORE concurrent mutations to `refs/heads/tasks`
    // and `tasks/` checkout.
    let mut stale_store_1 = TaskStore::open(&opened, &d_env).unwrap();
    let mut stale_store_2 = TaskStore::open(&opened, &d_env).unwrap();
    let stale_head = stale_store_1.head_id;
    assert_eq!(stale_store_1.config.default_target_branch, "main");
    assert!(!stale_store_1.checked_out);

    // Concurrently advance `refs/heads/tasks`:
    // 1. Update `.tasks.yml` to change `default_target_branch` to `develop`.
    // 2. Archive REF-1 by moving it into its archive bucket so `read_working(1)` rejects it.
    // 3. Bootstrap the `tasks/` worktree so `checked_out` flips from `false` to `true`.
    let mut fresh = TaskStore::open(&opened, &d_env).unwrap();
    let t1 = fresh.read_working(1).unwrap();
    let t1_rel = fresh.relative_path(&t1);
    let t1_archived_rel = format!("{}/{t1_rel}", tasks::store::archive_bucket(1));
    fresh
        .commit_changes(
            &[
                (
                    ".tasks.yml",
                    b"prefix: REF\ndefault_target_branch: develop\n",
                ),
                (&t1_archived_rel, t1.content.as_bytes()),
            ],
            &[&t1_rel],
            "chore: archive REF-1 and update default target branch",
            &sig_env,
        )
        .unwrap();
    fresh
        .create_task("Third task", None, "Details 3", &sig_env, true)
        .unwrap();
    let latest_head = fresh.head_id;
    assert_ne!(latest_head, stale_head);
    assert!(fresh.checked_out);

    // Dirty REF-2 inside the newly checked-out `tasks/` worktree.
    let t2_file = fresh.worktree_path.join("REF-2 Second task.md");
    fs::write(
        &t2_file,
        "# REF-2: Second task\n\nStatus: open\n\n## Description\n\nUncommitted edit\n",
    )
    .unwrap();

    // 1. Launching REF-1 through `stale_store_1` must refresh `head_id`, `config`,
    //    and `checked_out` after acquiring `task_lock`, observing that REF-1 is now
    //    archived BEFORE touching `PATH` or spawning `pi`.
    let mut out = Vec::new();
    let mut err = Vec::new();
    let res1 = launch_pi_with_detached(
        &opened,
        &d_env,
        &mut stale_store_1,
        &repo_dir,
        &UserConfig::default(),
        1,
        false,
        None,
        None,
        None,
        true,
        &sig_env,
        Default::default(),
        &mut out,
        &mut err,
        Presentation::default(),
        Presentation::default(),
        None,
        None,
    );
    match res1 {
        Err(WorkflowError::Message(msg)) => {
            assert!(
                msg.contains("REF-1 is archived"),
                "expected archived error from refreshed TaskStore, got: {msg:?}"
            );
        }
        other => panic!("expected archived error for REF-1, got: {other:?}"),
    }
    assert_eq!(stale_store_1.head_id, latest_head);
    assert_eq!(stale_store_1.config.default_target_branch, "develop");
    assert!(stale_store_1.checked_out);

    // 2. Launching REF-2 through `stale_store_2` (which had `checked_out == false`)
    //    must refresh `checked_out` to `true` and reject the dirty ticket file in
    //    `tasks/` via `require_clean` BEFORE checking `pi` on `PATH`.
    let res2 = launch_pi_with_detached(
        &opened,
        &d_env,
        &mut stale_store_2,
        &repo_dir,
        &UserConfig::default(),
        2,
        false,
        None,
        None,
        None,
        true,
        &sig_env,
        Default::default(),
        &mut out,
        &mut err,
        Presentation::default(),
        Presentation::default(),
        None,
        None,
    );
    match res2 {
        Err(WorkflowError::Message(msg)) => {
            assert!(
                msg.contains("uncommitted changes"),
                "expected uncommitted-changes refusal from refreshed checked_out=true, got: {msg:?}"
            );
        }
        other => panic!("expected dirty-worktree refusal for REF-2, got: {other:?}"),
    }
    assert_eq!(stale_store_2.head_id, latest_head);
    assert_eq!(stale_store_2.config.default_target_branch, "develop");
    assert!(stale_store_2.checked_out);
}

fn install_pi_dir_capturing_mock_pi(env: &TestEnv, capture_dir: &Path) {
    // Emulates Pi's lexical path resolution (`resolvePath` / `normalizePath` +
    // `SessionManager.open`): resolves `--session` and directory env overrides
    // lexically against Pi's process cwd WITHOUT traversing symlinks before
    // `..`, then opens the lexically resolved session file and reads its
    // header `"cwd"` (which must be the task checkout, not Pi's launch cwd).
    env.install_mock_pi(&format!(
        r#"#!/bin/sh
set -e
raw_session=""
_pi_prev=""
for _pi_arg in "$@"; do
  if [ "$_pi_prev" = "--session" ]; then
    raw_session="$_pi_arg"
    _pi_prev=""
    continue
  fi
  case "$_pi_arg" in
    --) break ;;
    --session) _pi_prev="--session" ;;
  esac
done
if [ -z "$raw_session" ]; then
  echo "missing --session argument" >&2
  exit 1
fi

pi_resolve_path() {{
  _pi_input="$1" _pi_base="$2" awk '
BEGIN {{
  p = ENVIRON["_pi_input"]
  base = ENVIRON["_pi_base"]
  home = ENVIRON["HOME"]
  if (p == "~") {{
    p = home
  }} else if (substr(p, 1, 2) == "~/") {{
    p = home "/" substr(p, 3)
  }}
  if (substr(p, 1, 1) != "/") {{
    p = base "/" p
  }}
  n = split(p, parts, "/")
  depth = 0
  for (i = 1; i <= n; i++) {{
    seg = parts[i]
    if (seg == "" || seg == ".") {{
      continue
    }}
    if (seg == "..") {{
      if (depth > 0) depth--
      continue
    }}
    depth++
    stack[depth] = seg
  }}
  if (depth == 0) {{
    print "/"
  }} else {{
    out = ""
    for (i = 1; i <= depth; i++) {{
      out = out "/" stack[i]
    }}
    print out
  }}
}}'
}}

pi_cwd=$(pwd -P)
resolved_session=$(pi_resolve_path "$raw_session" "$pi_cwd")
if [ "$raw_session" != "$resolved_session" ]; then
  echo "tasks passed unnormalized --session: raw=$raw_session resolved=$resolved_session" >&2
  exit 1
fi

if [ -n "${{PI_CODING_AGENT_SESSION_DIR:-}}" ]; then
  store_root=$(pi_resolve_path "$PI_CODING_AGENT_SESSION_DIR" "$pi_cwd")
elif [ -n "${{PI_CODING_AGENT_DIR:-}}" ]; then
  agent_root=$(pi_resolve_path "$PI_CODING_AGENT_DIR" "$pi_cwd")
  store_root="$agent_root/sessions"
else
  home_root=$(pi_resolve_path "$HOME" "$pi_cwd")
  store_root="$home_root/.pi/agent/sessions"
fi
expected_dir="$store_root/dev.wincent.tasks"
session_parent=$(dirname "$resolved_session")
session_name=$(basename "$resolved_session")

legacy_ok=0
if [ -z "${{PI_CODING_AGENT_SESSION_DIR:-}}" ] && [ -n "${{PI_ALLOW_LEGACY_DIR:-}}" ]; then
  expected_legacy=$(pi_resolve_path "$PI_ALLOW_LEGACY_DIR" "$pi_cwd")
  if [ "$session_parent" = "$expected_legacy" ]; then
    legacy_ok=1
  fi
fi

if [ "$session_parent" != "$expected_dir" ] && [ "$legacy_ok" -ne 1 ]; then
  echo "session outside resolved store: resolved=$resolved_session expected_dir=$expected_dir" >&2
  exit 1
fi
case "$session_name" in
  *.jsonl) ;;
  *) echo "session is not a jsonl transcript: $resolved_session" >&2; exit 1 ;;
esac

if [ ! -f "$resolved_session" ]; then
  echo "Pi could not open lexically resolved session file: $resolved_session" >&2
  exit 1
fi
session_cwd=$(sed -n '1s/.*"cwd":"\([^"]*\)".*/\1/p' "$resolved_session")
if [ -z "$session_cwd" ] || [ ! -d "$session_cwd" ]; then
  echo "missing or invalid session header cwd in $resolved_session: $session_cwd" >&2
  exit 1
fi
if [ "$session_cwd" = "$pi_cwd" ]; then
  echo "session cwd fell back to Pi launch cwd instead of task checkout: $session_cwd" >&2
  exit 1
fi

cap="{cap}/task-${{TASKS_NUMBER}}.env"
if [ "${{PI_CODING_AGENT_DIR+set}}" = "set" ]; then
  printf 'SET=%s\n' "$PI_CODING_AGENT_DIR" > "$cap"
else
  printf 'UNSET\n' > "$cap"
fi
if [ -n "${{PI_CODING_AGENT_SESSION_DIR:-}}" ]; then
  printf 'SESSION_DIR=%s\n' "$PI_CODING_AGENT_SESSION_DIR" >> "$cap"
fi

res="{cap}/task-${{TASKS_NUMBER}}.resolved"
{{
  printf 'RAW_SESSION=%s\n' "$raw_session"
  printf 'RESOLVED_SESSION=%s\n' "$resolved_session"
  printf 'SESSION_CWD=%s\n' "$session_cwd"
  printf 'PI_CWD=%s\n' "$pi_cwd"
}} > "$res"

echo '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"Done"}}]}} }}'
"#,
        cap = capture_dir.display()
    ));
}

fn assert_pi_dir_session_and_capture(
    env: &TestEnv,
    capture_dir: &Path,
    task_number: usize,
    expected_session_dir: &Path,
    expected_capture: &str,
) {
    let claim = read_task_session(&env.state_dir(), task_number)
        .unwrap()
        .unwrap_or_else(|| panic!("missing claim for task {task_number}"));
    let expected_parent = lexically_clean(&expected_session_dir.join("dev.wincent.tasks"));
    assert_eq!(
        Path::new(&claim.session_file).parent(),
        Some(expected_parent.as_path()),
        "expected task {task_number} session directly under {}, got {}",
        expected_parent.display(),
        claim.session_file
    );
    assert_eq!(
        fs::read_to_string(capture_dir.join(format!("task-{task_number}.env"))).unwrap(),
        expected_capture
    );
    let resolved =
        fs::read_to_string(capture_dir.join(format!("task-{task_number}.resolved"))).unwrap();
    let field = |key: &str| {
        resolved
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .unwrap_or_else(|| panic!("missing {key} in:\n{resolved}"))
    };
    assert_eq!(field("RAW_SESSION="), claim.session_file);
    assert_eq!(field("RESOLVED_SESSION="), claim.session_file);
    assert_eq!(field("SESSION_CWD="), claim.worktree);
    assert_ne!(field("SESSION_CWD="), field("PI_CWD="));
}

#[test]
fn tasks_run_honors_pi_coding_agent_dir_from_process_env() {
    let env = TestEnv::new("PIDIR");
    env.create_task("Custom agent dir", "Verify PI_CODING_AGENT_DIR");
    let capture_dir = env.tmp.path().join("captures");
    fs::create_dir(&capture_dir).unwrap();
    install_pi_dir_capturing_mock_pi(&env, &capture_dir);

    let custom_agent_dir = env.tmp.path().join("custom-pi-agent");
    let custom_str = custom_agent_dir.to_string_lossy().into_owned();
    let (code, out, err) = env.run_tasks(
        &["run", "1", "--no-merge"],
        &[("PI_CODING_AGENT_DIR", &custom_str)],
    );
    assert_eq!(code, 0, "tasks run 1 failed:\nout={out}\nerr={err}");

    assert_pi_dir_session_and_capture(
        &env,
        &capture_dir,
        1,
        &custom_agent_dir.join("sessions"),
        &format!("SET={custom_str}\n"),
    );
    assert!(
        !env.tmp.path().join(".pi/agent/sessions").exists(),
        "default $HOME/.pi/agent/sessions must not be created when PI_CODING_AGENT_DIR is set"
    );
}

#[test]
fn tasks_run_switches_session_store_without_opening_previous_transcript() {
    let env = TestEnv::new("PISTORE");
    env.create_task("Switch Pi session store", "Resume in the same checkout");
    env.install_mock_pi("#!/bin/sh\nexit 1\n");
    let args = ["run", "1", "--no-merge"];
    let claim = || read_task_session(&env.state_dir(), 1).unwrap().unwrap();
    assert_eq!(env.run_tasks(&args, &[]).0, 1);
    let prior = claim();
    // Invalid contents make this fail if the old transcript is opened at all.
    fs::write(&prior.session_file, "old transcript\n").unwrap();

    let capture_dir = env.tmp.path().join("captures");
    fs::create_dir(&capture_dir).unwrap();
    install_pi_dir_capturing_mock_pi(&env, &capture_dir);
    let session_dir = env.tmp.path().join("isolated store");
    let session_str = session_dir.to_str().unwrap();
    let override_env = [("PI_CODING_AGENT_SESSION_DIR", session_str)];
    let (code, out, err) = env.run_tasks(&args, &override_env);
    assert_eq!(code, 0, "{out}\n{err}");
    let current = claim();
    assert_eq!(current.worktree, prior.worktree);
    assert_ne!(current.session_id, prior.session_id);
    assert_pi_dir_session_and_capture(
        &env,
        &capture_dir,
        1,
        &session_dir,
        &format!("UNSET\nSESSION_DIR={session_str}\n"),
    );
    let (code, out, err) = env.run_tasks(&args, &override_env);
    assert_eq!(code, 0, "{out}\n{err}");
    assert_eq!(claim().session_file, current.session_file);
    assert_eq!(
        fs::read_to_string(&prior.session_file).unwrap(),
        "old transcript\n"
    );

    // Switching back must not use a sandboxed transcript in a default launch.
    fs::write(&current.session_file, "sandbox transcript\n").unwrap();
    let (code, out, err) = env.run_tasks(&args, &[]);
    assert_eq!(code, 0, "{out}\n{err}");
    assert_ne!(claim().session_id, current.session_id);
    assert_pi_dir_session_and_capture(
        &env,
        &capture_dir,
        1,
        &env.tmp.path().join(".pi/agent/sessions"),
        "UNSET\n",
    );
    assert_eq!(
        fs::read_to_string(&current.session_file).unwrap(),
        "sandbox transcript\n"
    );
}

#[test]
fn tasks_run_background_honors_pi_directory_overrides() {
    let env = TestEnv::new("PIDIRBG");
    env.create_task("Background custom agent dir", "Verify PI_CODING_AGENT_DIR");

    let capture_dir = env.tmp.path().join("captures");
    fs::create_dir(&capture_dir).unwrap();
    install_pi_dir_capturing_mock_pi(&env, &capture_dir);

    let mut guard = ProcessGroupGuard::new();
    let custom = env.tmp.path().join("custom-bg-1");
    let custom_str = custom.to_str().unwrap();
    let session_dir = env.tmp.path().join("bg-sessions");
    let session_str = session_dir.to_str().unwrap();
    let (code, out, err) = env.run_tasks(
        &["run", "1", "--background", "--no-merge"],
        &[
            ("PI_CODING_AGENT_DIR", custom_str),
            ("PI_CODING_AGENT_SESSION_DIR", session_str),
        ],
    );
    assert_eq!(code, 0, "run 1 --background failed:\nout={out}\nerr={err}");
    let pid = parse_bg_pid(&out);
    guard.push(pid);
    wait_until(
        Duration::from_secs(15),
        "background task 1 to finish",
        || env.task_status(1) == "closed" && !pid_alive(pid),
    );
    assert_pi_dir_session_and_capture(
        &env,
        &capture_dir,
        1,
        &session_dir,
        &format!("SET={custom_str}\nSESSION_DIR={session_str}\n"),
    );
    assert!(!custom.join("sessions").exists());
}

#[test]
fn tasks_run_background_scrubs_pi_coding_agent_dir_when_unset() {
    let env = TestEnv::new("PIDIRBG");
    env.create_task(
        "Default home background",
        "Verify unset PI_CODING_AGENT_DIR",
    );

    let capture_dir = env.tmp.path().join("captures");
    fs::create_dir(&capture_dir).unwrap();
    install_pi_dir_capturing_mock_pi(&env, &capture_dir);

    let mut guard = ProcessGroupGuard::new();
    let (code, out, err) = env.run_tasks(&["run", "1", "--background", "--no-merge"], &[]);
    assert_eq!(code, 0, "run 1 --background failed:\nout={out}\nerr={err}");
    let pid = parse_bg_pid(&out);
    guard.push(pid);
    wait_until(
        Duration::from_secs(15),
        "background task 1 to finish",
        || env.task_status(1) == "closed" && !pid_alive(pid),
    );
    assert_pi_dir_session_and_capture(
        &env,
        &capture_dir,
        1,
        &env.tmp.path().join(".pi/agent/sessions"),
        "UNSET\n",
    );
}

#[test]
fn tasks_run_parallel_honors_pi_directory_overrides() {
    let env = TestEnv::new("PIDIRPAR");
    env.create_task("Parallel custom 1", "Verify PI_CODING_AGENT_DIR");
    env.create_task("Parallel custom 2", "Verify PI_CODING_AGENT_DIR");

    let capture_dir = env.tmp.path().join("captures");
    fs::create_dir(&capture_dir).unwrap();
    install_pi_dir_capturing_mock_pi(&env, &capture_dir);

    let custom = env.tmp.path().join("custom-parallel");
    let custom_str = custom.to_str().unwrap();
    let session_dir = env.tmp.path().join("parallel-sessions");
    let session_str = session_dir.to_str().unwrap();
    let (code, out, err) = env.run_tasks(
        &["run", "--parallel", "--no-merge", "1", "2"],
        &[
            ("PI_CODING_AGENT_DIR", custom_str),
            ("PI_CODING_AGENT_SESSION_DIR", session_str),
        ],
    );
    assert_eq!(code, 0, "run --parallel 1 2 failed:\nout={out}\nerr={err}");
    for n in [1usize, 2] {
        assert_pi_dir_session_and_capture(
            &env,
            &capture_dir,
            n,
            &session_dir,
            &format!("SET={custom_str}\nSESSION_DIR={session_str}\n"),
        );
    }
    assert!(!custom.join("sessions").exists());
}

#[test]
fn tasks_run_parallel_scrubs_pi_coding_agent_dir_when_unset() {
    let env = TestEnv::new("PIDIRPAR");
    env.create_task("Parallel default 1", "Verify unset PI_CODING_AGENT_DIR");
    env.create_task("Parallel default 2", "Verify unset PI_CODING_AGENT_DIR");

    let capture_dir = env.tmp.path().join("captures");
    fs::create_dir(&capture_dir).unwrap();
    install_pi_dir_capturing_mock_pi(&env, &capture_dir);

    let (code, out, err) = env.run_tasks(&["run", "--parallel", "--no-merge", "1", "2"], &[]);
    assert_eq!(code, 0, "run --parallel 1 2 failed:\nout={out}\nerr={err}");
    let default_session_dir = env.tmp.path().join(".pi/agent/sessions");
    for n in [1usize, 2] {
        assert_pi_dir_session_and_capture(&env, &capture_dir, n, &default_session_dir, "UNSET\n");
    }
}

#[test]
fn tasks_run_normalizes_symlink_parent_store_paths_with_pi_resolver() {
    let env = TestEnv::new("PINORM");
    env.create_task("Absolute symlink store", "Verify lexical normalization");
    env.create_task("Tilde symlink store", "Verify tilde normalization");

    let capture_dir = env.tmp.path().join("captures");
    fs::create_dir(&capture_dir).unwrap();
    install_pi_dir_capturing_mock_pi(&env, &capture_dir);

    let elsewhere_nested = env.tmp.path().join("elsewhere/nested");
    fs::create_dir_all(&elsewhere_nested).unwrap();

    // 1. Absolute PI_CODING_AGENT_SESSION_DIR with symlink + `..`.
    let abs_link = env.tmp.path().join("abs-link");
    symlink(&elsewhere_nested, &abs_link).unwrap();
    let raw_abs_store = abs_link.join("..").join("abs-store");
    let raw_abs_str = raw_abs_store.to_str().unwrap();
    let expected_abs_store = env.tmp.path().join("abs-store");
    let expected_abs_str = expected_abs_store.to_str().unwrap();

    let (code, out, err) = env.run_tasks(
        &["run", "1", "--no-merge"],
        &[("PI_CODING_AGENT_SESSION_DIR", raw_abs_str)],
    );
    assert_eq!(code, 0, "abs symlink+.. run failed:\nout={out}\nerr={err}");
    assert_pi_dir_session_and_capture(
        &env,
        &capture_dir,
        1,
        &expected_abs_store,
        &format!("UNSET\nSESSION_DIR={raw_abs_str}\n"),
    );
    assert!(
        !env.tmp.path().join("elsewhere/abs-store").exists(),
        "symlink-traversed sibling store must never be created"
    );
    let claim1 = read_task_session(&env.state_dir(), 1).unwrap().unwrap();
    assert!(!claim1.session_file.contains(".."), "{claim1:?}");

    // Same-store resume works with both the clean spelling and the symlink+.. spelling.
    for (spelling, expected_env_val) in [
        (expected_abs_str, expected_abs_str),
        (raw_abs_str, raw_abs_str),
    ] {
        let (code, out, err) = env.run_tasks(
            &["run", "1", "--no-merge"],
            &[("PI_CODING_AGENT_SESSION_DIR", spelling)],
        );
        assert_eq!(
            code, 0,
            "resume with {spelling} failed:\nout={out}\nerr={err}"
        );
        let resumed = read_task_session(&env.state_dir(), 1).unwrap().unwrap();
        assert_eq!(resumed.session_file, claim1.session_file);
        assert_eq!(resumed.session_id, claim1.session_id);
        assert_pi_dir_session_and_capture(
            &env,
            &capture_dir,
            1,
            &expected_abs_store,
            &format!("UNSET\nSESSION_DIR={expected_env_val}\n"),
        );
    }

    // 2. Tilde PI_CODING_AGENT_SESSION_DIR with symlink + `..`.
    let tilde_link = env.tmp.path().join("home-link");
    symlink(&elsewhere_nested, &tilde_link).unwrap();
    let raw_tilde = "~/home-link/../tilde-store";
    let expected_tilde_store = env.tmp.path().join("tilde-store");

    let (code, out, err) = env.run_tasks(
        &["run", "2", "--no-merge"],
        &[("PI_CODING_AGENT_SESSION_DIR", raw_tilde)],
    );
    assert_eq!(
        code, 0,
        "tilde symlink+.. run failed:\nout={out}\nerr={err}"
    );
    assert_pi_dir_session_and_capture(
        &env,
        &capture_dir,
        2,
        &expected_tilde_store,
        &format!("UNSET\nSESSION_DIR={raw_tilde}\n"),
    );
    assert!(
        !env.tmp.path().join("elsewhere/tilde-store").exists(),
        "symlink-traversed sibling store must never be created for tilde override"
    );
}

#[test]
fn tasks_run_relative_store_path_consistent_across_foreground_detached_and_parallel() {
    let env = TestEnv::new("PIREL");
    for i in 1..=4 {
        env.create_task(&format!("Relative store task {i}"), "Verify relative store");
    }

    let capture_dir = env.tmp.path().join("captures");
    fs::create_dir(&capture_dir).unwrap();
    install_pi_dir_capturing_mock_pi(&env, &capture_dir);

    let elsewhere_nested = env.tmp.path().join("elsewhere/nested");
    fs::create_dir_all(&elsewhere_nested).unwrap();
    symlink(&elsewhere_nested, env.repo_dir.join("store-link")).unwrap();
    let subdir = env.repo_dir.join("sub");
    fs::create_dir(&subdir).unwrap();
    fs::write(
        env.repo_dir.join(".git/info/exclude"),
        "/tasks/\n/.agent-worktrees/\n/store-link\n/rel-store/\n",
    )
    .unwrap();

    let rel_store = "store-link/../rel-store";
    let canonical_scope = fs::canonicalize(&env.repo_dir).unwrap();
    let expected_store = canonical_scope.join("rel-store");
    let expected_capture = format!("UNSET\nSESSION_DIR={rel_store}\n");

    let run_from_subdir = |args: &[&str]| {
        let out = env
            .base_cmd(args, &[("PI_CODING_AGENT_SESSION_DIR", rel_store)])
            .current_dir(&subdir)
            .stdin(Stdio::null())
            .output()
            .expect("spawn tasks from subdir");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    // Foreground launch from subdirectory.
    let (code, out, err) = run_from_subdir(&["run", "1", "--no-merge"]);
    assert_eq!(code, 0, "foreground run failed:\nout={out}\nerr={err}");

    // Detached launch from subdirectory.
    let mut guard = ProcessGroupGuard::new();
    let (code, out, err) = run_from_subdir(&["run", "2", "--background", "--no-merge"]);
    assert_eq!(code, 0, "detached run failed:\nout={out}\nerr={err}");
    let pid = parse_bg_pid(&out);
    guard.push(pid);
    wait_until(Duration::from_secs(15), "detached task 2 to finish", || {
        env.task_status(2) == "closed" && !pid_alive(pid)
    });

    // Parallel launch from subdirectory.
    let (code, out, err) = run_from_subdir(&["run", "--parallel", "--no-merge", "3", "4"]);
    assert_eq!(code, 0, "parallel run failed:\nout={out}\nerr={err}");

    for n in 1..=4 {
        assert_pi_dir_session_and_capture(
            &env,
            &capture_dir,
            n,
            &expected_store,
            &expected_capture,
        );
    }
    assert!(
        !env.tmp.path().join("elsewhere/rel-store").exists(),
        "symlink-traversed sibling store must never be created"
    );
    assert!(
        !subdir.join("rel-store").exists(),
        "relative store must resolve against repo container (Pi launch cwd), not subdirectory"
    );
}

#[test]
fn tasks_run_switch_back_to_default_store_ignores_legacy_pointer_and_preserves_legacy_fallback() {
    let env = TestEnv::new("PILEG");
    env.create_task(
        "Legacy fallback and store switch",
        "Verify legacy isolation",
    );

    let capture_dir = env.tmp.path().join("captures");
    fs::create_dir(&capture_dir).unwrap();
    install_pi_dir_capturing_mock_pi(&env, &capture_dir);

    // Provision the task checkout without creating a claim-<N>.json, and seed
    // a valid legacy transcript + session-<sha256>.launch pointer.
    let d_env = clean_env(env.tmp.path());
    let sig_env = SignatureEnv {
        fallback_unix_secs: 1_717_245_000,
        author_name: Some("Tester".into()),
        author_email: Some("tester@example.invalid".into()),
        committer_name: Some("Tester".into()),
        committer_email: Some("tester@example.invalid".into()),
        ..Default::default()
    };
    let opened = open_fail_closed(&env.repo_dir, &d_env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &d_env).unwrap();
    let task = store.read_working(1).unwrap();
    let wt_created = ensure_task_worktree(&opened, &d_env, &store, &task, None, &sig_env).unwrap();
    let canonical_wt = fs::canonicalize(&wt_created).unwrap();
    let wt_str = canonical_wt.to_string_lossy().into_owned();

    let state_dir = env.state_dir();
    let legacy_dir = state_dir.join("sessions");
    fs::create_dir_all(&legacy_dir).unwrap();
    let legacy_file = lexically_clean(&legacy_dir.join("legacy-1.jsonl"));
    let legacy_header = serde_json::json!({
        "type": "session",
        "version": 3,
        "id": "legacy-session-1",
        "cwd": wt_str,
        "timestamp": "2026-01-01T00:00:00.000000000Z",
    });
    let legacy_body = format!("{legacy_header}\n");
    fs::write(&legacy_file, &legacy_body).unwrap();
    let launch_path = legacy_session_launch_path(&state_dir, &wt_str, 1);
    fs::write(&launch_path, format!("{}\n", legacy_file.display())).unwrap();

    let args = ["run", "1", "--no-merge"];
    let claim = || read_task_session(&state_dir, 1).unwrap().unwrap();

    // 1. Intentional legacy fallback works when no saved transcript exists yet.
    let legacy_dir_str = legacy_dir.to_str().unwrap();
    let (code, out, err) = env.run_tasks(&args, &[("PI_ALLOW_LEGACY_DIR", legacy_dir_str)]);
    assert_eq!(
        code, 0,
        "intentional legacy fallback failed:\nout={out}\nerr={err}"
    );
    let after_legacy = claim();
    assert_eq!(after_legacy.worktree, wt_str);
    assert_eq!(after_legacy.session_file, legacy_file.to_string_lossy());

    // 2. Switching to an isolated store keeps the checkout and starts a fresh
    //    transcript without touching the legacy transcript.
    let isolated_dir = env.tmp.path().join("isolated-store");
    let isolated_str = isolated_dir.to_str().unwrap();
    let (code, out, err) = env.run_tasks(&args, &[("PI_CODING_AGENT_SESSION_DIR", isolated_str)]);
    assert_eq!(
        code, 0,
        "switch to isolated store failed:\nout={out}\nerr={err}"
    );
    let in_isolated = claim();
    assert_eq!(in_isolated.worktree, wt_str);
    assert_ne!(in_isolated.session_file, legacy_file.to_string_lossy());
    assert_pi_dir_session_and_capture(
        &env,
        &capture_dir,
        1,
        &isolated_dir,
        &format!("UNSET\nSESSION_DIR={isolated_str}\n"),
    );

    // Same-store resume inside the isolated store reuses the isolated transcript.
    let (code, out, err) = env.run_tasks(&args, &[("PI_CODING_AGENT_SESSION_DIR", isolated_str)]);
    assert_eq!(
        code, 0,
        "resume in isolated store failed:\nout={out}\nerr={err}"
    );
    assert_eq!(claim().session_file, in_isolated.session_file);

    // 3. Poison the isolated transcript, keep the valid legacy pointer + file
    //    intact, and switch back to the default store. Must NOT revive the
    //    legacy pointer and must NOT open or copy the rejected isolated transcript.
    fs::write(&in_isolated.session_file, "rejected isolated transcript\n").unwrap();
    let (code, out, err) = env.run_tasks(&args, &[]);
    assert_eq!(
        code, 0,
        "switch back to default store failed:\nout={out}\nerr={err}"
    );
    let back_default = claim();
    assert_eq!(back_default.worktree, wt_str);
    assert_ne!(back_default.session_id, in_isolated.session_id);
    assert_ne!(back_default.session_file, legacy_file.to_string_lossy());
    assert_pi_dir_session_and_capture(
        &env,
        &capture_dir,
        1,
        &env.tmp.path().join(".pi/agent/sessions"),
        "UNSET\n",
    );
    assert_eq!(
        fs::read_to_string(&in_isolated.session_file).unwrap(),
        "rejected isolated transcript\n"
    );
    assert_eq!(fs::read_to_string(&legacy_file).unwrap(), legacy_body);

    // Same-store resume in the default store reuses the fresh default transcript.
    let (code, out, err) = env.run_tasks(&args, &[]);
    assert_eq!(
        code, 0,
        "resume in default store failed:\nout={out}\nerr={err}"
    );
    assert_eq!(claim().session_file, back_default.session_file);
}

fn setup_mid_run_retarget_fixture(
    title: &str,
    commit_work: bool,
    emit_json_done: bool,
) -> (TestEnv, String, String) {
    let env = TestEnv::new("RTG");
    run_git(&env.repo_dir, &["branch", "topic/new", "main"]);
    env.create_task(title, "body");

    let before_main = run_git(&env.repo_dir, &["rev-parse", "main"])
        .trim()
        .to_owned();
    let before_topic = run_git(&env.repo_dir, &["rev-parse", "topic/new"])
        .trim()
        .to_owned();

    let commit_snippet = if commit_work {
        r#"printf 'work for 1\n' > "$wt/work-1.txt"
git -C "$wt" add work-1.txt
git -C "$wt" -c user.name=Pi -c user.email=pi@example.com commit -q -m "feat: task 1"
"#
    } else {
        ""
    };
    let json_snippet = if emit_json_done {
        r#"printf '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Done."}]}}\n'"#
    } else {
        ""
    };
    let tasks_dir = env.repo_dir.join("tasks");
    env.install_mock_pi_with_session(&format!(
        r#"{commit_snippet}task_file=$(ls '{tasks_dir}'/"${{TASKS_ID}} "*.md | head -n 1)
awk '{{ print; if ($0 == "Status: active") print "Topic: topic/new" }}' "$task_file" > "$task_file.tmp"
mv "$task_file.tmp" "$task_file"
git -C '{tasks_dir}' add .
git -C '{tasks_dir}' -c user.name=Pi -c user.email=pi@example.com commit -q -m "retarget ${{TASKS_ID}}"
{json_snippet}"#,
        tasks_dir = tasks_dir.display(),
    ));

    (env, before_main, before_topic)
}

#[test]
fn tasks_run_no_commit_rejects_mid_run_topic_retarget() {
    let (env, before_main, before_topic) =
        setup_mid_run_retarget_fixture("No commit retarget", false, true);

    let (code, out, err) = env.run_tasks(&["run", "1"], &[]);
    assert_ne!(
        code, 0,
        "mid-run retarget without new commits must fail:\nout={out}\nerr={err}"
    );
    assert!(
        err.contains(
            "RTG-1: topic changed during the run from \"main\" to \"topic/new\"; review and retry with `tasks merge 1`"
        ),
        "expected mid-run retarget error, got:\n{err}"
    );
    assert_eq!(
        env.task_status(1),
        "active",
        "retargeted task must not be silently closed or blocked"
    );
    assert_eq!(
        run_git(&env.repo_dir, &["rev-parse", "main"]).trim(),
        before_main
    );
    assert_eq!(
        run_git(&env.repo_dir, &["rev-parse", "topic/new"]).trim(),
        before_topic
    );
}

#[test]
fn tasks_run_no_merge_rejects_mid_run_topic_retarget() {
    let (env, before_main, before_topic) =
        setup_mid_run_retarget_fixture("No merge retarget", true, true);

    let (code, out, err) = env.run_tasks(&["run", "1", "--no-merge"], &[]);
    assert_ne!(
        code, 0,
        "mid-run retarget under --no-merge must fail:\nout={out}\nerr={err}"
    );
    assert!(
        err.contains(
            "RTG-1: topic changed during the run from \"main\" to \"topic/new\"; review and retry with `tasks merge 1`"
        ),
        "expected mid-run retarget error, got:\n{err}"
    );
    assert_eq!(
        env.task_status(1),
        "active",
        "retargeted --no-merge task must not be silently marked done"
    );
    assert_eq!(
        run_git(&env.repo_dir, &["rev-parse", "main"]).trim(),
        before_main
    );
    assert_eq!(
        run_git(&env.repo_dir, &["rev-parse", "topic/new"]).trim(),
        before_topic
    );
}

#[test]
fn tasks_pi_interactive_rejects_mid_run_topic_retarget() {
    let (env, before_main, before_topic) =
        setup_mid_run_retarget_fixture("Interactive no commit retarget", false, false);

    let (code, pty_out) = env.run_tasks_in_pty(&["pi", "1"], &[]);
    assert_ne!(
        code, 0,
        "interactive mid-run retarget without new commits must fail:\n{pty_out}"
    );
    assert!(
        pty_out.contains(
            "RTG-1: topic changed during the run from \"main\" to \"topic/new\"; review and retry with `tasks merge 1`"
        ),
        "expected mid-run retarget error, got:\n{pty_out}"
    );
    assert_eq!(
        env.task_status(1),
        "active",
        "retargeted interactive task must not be silently blocked"
    );
    assert_eq!(
        run_git(&env.repo_dir, &["rev-parse", "main"]).trim(),
        before_main
    );
    assert_eq!(
        run_git(&env.repo_dir, &["rev-parse", "topic/new"]).trim(),
        before_topic
    );
}

#[test]
fn tasks_run_auto_merge_rejects_mid_run_topic_retarget() {
    let (env, before_main, before_topic) =
        setup_mid_run_retarget_fixture("Auto merge retarget", true, true);

    let (code, out, err) = env.run_tasks(&["run", "1"], &[]);
    assert_ne!(
        code, 0,
        "mid-run topic change must abort auto-merge:\nout={out}\nerr={err}"
    );
    assert!(
        err.contains("topic changed during the run from \"main\" to \"topic/new\""),
        "expected mid-run topic change error, got:\n{err}"
    );
    assert_eq!(
        run_git(&env.repo_dir, &["rev-parse", "main"]).trim(),
        before_main,
        "old target branch main must NOT be mutated"
    );
    assert_eq!(
        run_git(&env.repo_dir, &["rev-parse", "topic/new"]).trim(),
        before_topic,
        "new target branch must NOT be mutated without review"
    );

    let log = run_git(&env.repo_dir, &["log", "--format=%s", "refs/heads/tasks"]);
    assert!(
        log.contains("chore: record active for RTG-1"),
        "expected chore: record active commit subject, got:\n{log}"
    );
}

#[test]
fn tasks_run_no_change_close_uses_run_result_heading() {
    let env = TestEnv::new("MRG");
    env.create_task("No changes", "b");
    env.install_mock_pi(
        "#!/bin/sh\nprintf '{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"Already satisfied.\"}]}}\\n'\n",
    );

    let (code, _, err) = env.run_tasks(&["run", "1"], &[]);
    assert_eq!(code, 0, "no-change run failed:\n{err}");
    let subj = run_git(
        &env.repo_dir,
        &["log", "-1", "--format=%s", "refs/heads/tasks"],
    );
    assert_eq!(subj.trim(), "chore: record closed for MRG-1");
    assert_eq!(env.task_status(1), "closed");
    let content = env.task_content(1);
    assert!(
        content.contains("## Run result (") && content.contains("Already satisfied."),
        "expected ## Run result heading on no-change close, got:\n{content}"
    );
}

#[test]
fn tasks_run_and_background_format_relative_and_home_paths() {
    let env = TestEnv::new("FMT");
    env.create_task("Foreground path formatting", "b1");
    env.create_task("Background path formatting", "b2");
    env.install_mock_pi_with_session(
        r#"cd "$wt"
echo "ok" > "fmt-${TASKS_NUMBER}.txt"
git add "fmt-${TASKS_NUMBER}.txt"
git commit -q -m "feat: implement $TASKS_ID"
echo '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Done."}]}}'"#,
    );

    // 1. Foreground `tasks run --no-merge`: startup banner (stderr) and summary (stdout).
    let (code, out, err) = env.run_tasks(&["run", "1", "--no-merge"], &[]);
    assert_eq!(code, 0, "run 1 failed:\nout={out}\nerr={err}");
    assert!(
        err.contains("Checkout: .agent-worktrees/fmt-1-")
            && err.contains("Session: ~/.pi/agent/sessions/dev.wincent.tasks/"),
        "expected relative Checkout and ~/ Session in startup banner, got:\n{err}"
    );
    assert!(
        out.contains("Checkout: .agent-worktrees/fmt-1-")
            && out.contains("; session: ~/.pi/agent/sessions/dev.wincent.tasks/"),
        "expected relative Checkout and ~/ session in completion summary, got:\n{out}"
    );

    // 2. Background `tasks run --background`: stdout launch block formats Checkout, Session, Log.
    let mut guard = ProcessGroupGuard::new();
    let (code, bg_out, bg_err) = env.run_tasks(&["run", "2", "--background"], &[]);
    assert_eq!(
        code, 0,
        "run 2 --background failed:\nout={bg_out}\nerr={bg_err}"
    );
    assert!(
        bg_out.contains("Checkout: .agent-worktrees/fmt-2-")
            && bg_out.contains("Session: ~/.pi/agent/sessions/dev.wincent.tasks/")
            && bg_out.contains("Log: .git/tasks/run-2.log\n"),
        "expected relative Checkout/Log and ~/ Session in detached launch block, got:\n{bg_out}"
    );
    let pid = parse_bg_pid(&bg_out);
    guard.push(pid);
    wait_until(
        Duration::from_secs(15),
        "background task 2 to finish",
        || env.task_status(2) == "merged" && !pid_alive(pid),
    );
}

#[test]
fn tasks_run_colocated_jj_passes_vcs_env_prompt_guard_and_post_merge_hint() {
    let env = TestEnv::new("JJ");
    let jj_dir = env.repo_dir.join(".jj");
    fs::create_dir(&jj_dir).unwrap();
    fs::write(jj_dir.join(".gitignore"), "/*\n").unwrap();
    let old_main = run_git(&env.repo_dir, &["rev-parse", "main"])
        .trim()
        .to_owned();
    run_git(&env.repo_dir, &["checkout", "--detach", &old_main]);
    env.create_task("Colocated run", "Implement under colocated jj");

    let capture_path = env.tmp.path().join("jj-run-capture.txt");
    env.install_mock_pi_with_session(&format!(
        r#"{{
  printf 'TASKS_ID=%s\n' "${{TASKS_ID:-}}"
  printf 'TASKS_NUMBER=%s\n' "${{TASKS_NUMBER:-}}"
  printf 'TASKS_VCS=%s\n' "${{TASKS_VCS:-}}"
  for a in "$@"; do
    printf 'ARG=%s\n' "$a"
  done
}} > "{cap}"
cd "$wt"
printf 'done\n' > "jj-run.txt"
git add "jj-run.txt"
git commit -q -m "feat: colocated run"
echo '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"Done"}}]}}}}'"#,
        cap = capture_path.display()
    ));

    let (code, out, err) = env.run_tasks(&["run", "1"], &[]);
    assert_eq!(code, 0, "tasks run 1 failed:\nout={out}\nerr={err}");
    assert_eq!(env.task_status(1), "merged");

    let cap = fs::read_to_string(&capture_path).unwrap();
    assert!(cap.contains("TASKS_ID=JJ-1\n"), "{cap}");
    assert!(cap.contains("TASKS_NUMBER=1\n"), "{cap}");
    assert!(cap.contains("TASKS_VCS=git\n"), "{cap}");
    assert!(
        cap.contains("Git linked worktree, not a Jujutsu workspace")
            && cap.contains("Use `git` -- never `jj` --"),
        "expected git-not-jj prompt guard in colocated repo, got:\n{cap}"
    );
    assert!(
        out.contains("without moving the Jujutsu working copy")
            && out.contains("jj new main")
            && out.contains("jj rebase -d main"),
        "expected post-merge jj hint after auto-merge, got:\n{out}"
    );
}

#[test]
fn tasks_run_plain_git_passes_vcs_env_without_jj_prompt_guard() {
    let env = TestEnv::new("GIT");
    env.create_task("Plain run", "Implement in plain git");

    let capture_path = env.tmp.path().join("plain-run-capture.txt");
    env.install_mock_pi_with_session(&format!(
        r#"{{
  printf 'TASKS_VCS=%s\n' "${{TASKS_VCS:-}}"
  for a in "$@"; do
    printf 'ARG=%s\n' "$a"
  done
}} > "{cap}"
cd "$wt"
printf 'done\n' > "plain-run.txt"
git add "plain-run.txt"
git commit -q -m "feat: plain run"
echo '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"Done"}}]}}}}'"#,
        cap = capture_path.display()
    ));

    let (code, out, err) = env.run_tasks(&["run", "1"], &[]);
    assert_eq!(code, 0, "tasks run 1 failed:\nout={out}\nerr={err}");

    let cap = fs::read_to_string(&capture_path).unwrap();
    assert!(cap.contains("TASKS_VCS=git\n"), "{cap}");
    assert!(
        !cap.contains("Jujutsu") && !cap.contains("`.jj/`"),
        "plain Git repo must omit jj prompt warning, got:\n{cap}"
    );
    assert!(
        !out.contains("Jujutsu") && !out.contains("jj new"),
        "plain Git repo must omit jj post-merge hint, got:\n{out}"
    );
}

#[test]
fn tasks_pi_interactive_colocated_jj_passes_vcs_env_and_prompt_guard() {
    let env = TestEnv::new("JJI");
    let jj_dir = env.repo_dir.join(".jj");
    fs::create_dir(&jj_dir).unwrap();
    fs::write(jj_dir.join(".gitignore"), "/*\n").unwrap();
    env.create_task("Interactive colocated", "Work interactively");

    let capture_path = env.tmp.path().join("jj-pi-capture.txt");
    env.install_mock_pi_with_session(&format!(
        r#"{{
  printf 'TASKS_VCS=%s\n' "${{TASKS_VCS:-}}"
  for a in "$@"; do
    printf 'ARG=%s\n' "$a"
  done
}} > "{cap}"
cd "$wt"
printf 'interactive\n' > "interactive.txt"
git add "interactive.txt"
git commit -q -m "feat: interactive commit""#,
        cap = capture_path.display()
    ));

    let (code, pty_out) = env.run_tasks_in_pty(&["pi", "1"], &[]);
    assert_eq!(code, 0, "tasks pi 1 failed:\n{pty_out}");
    assert_eq!(env.task_status(1), "done");

    let cap = fs::read_to_string(&capture_path).unwrap();
    assert!(cap.contains("TASKS_VCS=git\n"), "{cap}");
    assert!(
        cap.contains("Git linked worktree, not a Jujutsu workspace")
            && cap.contains("Use `git` -- never `jj` --"),
        "expected git-not-jj prompt guard in interactive launch, got:\n{cap}"
    );
}
