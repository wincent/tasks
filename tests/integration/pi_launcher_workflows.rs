use std::fs;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use crate::common::{ProcessGroupGuard, pid_alive};
use crate::fixtures::{
    ChildGuard, TestEnv, clean_env, mock_pi_session_script, parse_bg_pid, parse_bg_pids, run_git,
    wait_until,
};

use tasks::cli::workflow::{
    WorkflowError, launch_pi_with_detached, read_task_session, run_lock_path, task_lock_path,
};
use tasks::config::UserConfig;
use tasks::discovery::{OpenHooks, open_fail_closed};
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
    env.install_mock_pi_with_session(&format!(
        r#"cap="{cap}/task-${{TASKS_NUMBER}}.env"
if [ "${{PI_CODING_AGENT_DIR+set}}" = "set" ]; then
    printf 'SET=%s\n' "$PI_CODING_AGENT_DIR" > "$cap"
else
    printf 'UNSET\n' > "$cap"
fi
if [ -n "${{PI_CODING_AGENT_SESSION_DIR:-}}" ]; then
    case "$session" in
        "$PI_CODING_AGENT_SESSION_DIR"/dev.wincent.tasks/*.jsonl) ;;
        *) echo "session outside configured store: $session" >&2; exit 1 ;;
    esac
    printf 'SESSION_DIR=%s\n' "$PI_CODING_AGENT_SESSION_DIR" >> "$cap"
fi
test -n "$wt"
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
    let expected_prefix = expected_session_dir.join("dev.wincent.tasks");
    assert!(
        Path::new(&claim.session_file).starts_with(&expected_prefix),
        "expected task {task_number} session under {}, got {}",
        expected_prefix.display(),
        claim.session_file
    );
    assert_eq!(
        fs::read_to_string(capture_dir.join(format!("task-{task_number}.env"))).unwrap(),
        expected_capture
    );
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
