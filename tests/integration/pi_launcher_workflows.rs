use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Stdio;
use std::time::{Duration, Instant};

use crate::common::{ProcessGroupGuard, is_root, pid_alive};
use crate::fixtures::{
    TestEnv, clean_env, parse_bg_pid, parse_bg_pids, run_git, tasks_cmd, wait_until,
    write_executable,
};

use tasks::cli::workflow::{
    WorkflowError, find_executable_in_path, launch_pi_with_detached, read_task_session,
    run_lock_path, task_lock_path,
};
use tasks::config::UserConfig;
use tasks::discovery::{OpenHooks, open_fail_closed};
use tasks::state::{StateLock, probe_lock_held};
use tasks::store::TaskStore;
use tasks::terminal::Presentation;
use tasks::transactions::SignatureEnv;
use tempfile::TempDir;

/// Covers foreground `tasks run`:
/// - resolves `--model` alias from user config and passes `--mode json`, `--session`,
///   `-- <prompt>`, `TASKS_ID`, `TASKS_NUMBER`
/// - executes mock `pi` with cwd = repository container while session header cwd = worktree
/// - streams `PiJsonProgress` tool/assistant events to stdout
/// - auto-merges into `main`, marks task `merged`, removes worktree
/// - `--no-merge` leaves task `done` with worktree intact
/// - sequential multi-task `tasks run 3 4` merges both in order.
#[test]
fn tasks_run_foreground_merge_model_alias_prompt_and_sequential_multi() {
    let env = TestEnv::new("DEMO");
    env.write_user_config("models:\n  aliases:\n    fast: provider/fast-model:medium\n");
    env.create_task("First task", "Implement first");
    env.create_task("No merge task", "Implement second");
    env.create_task("Seq one", "Implement third");
    env.create_task("Seq two", "Implement fourth");

    let capture_dir = env.tmp.path().join("captures");
    fs::create_dir(&capture_dir).unwrap();
    env.install_mock_pi(&format!(
        r#"#!/bin/sh
set -e
cap="{cap}/run-${{TASKS_NUMBER}}.txt"
{{
  printf 'PWD=%s\n' "$(pwd -P)"
  printf 'TASKS_ID=%s\n' "${{TASKS_ID:-}}"
  printf 'TASKS_NUMBER=%s\n' "${{TASKS_NUMBER:-}}"
  for a in "$@"; do
    printf 'ARG=%s\n' "$a"
  done
}} > "$cap"
session=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --session) session="$2"; shift 2 ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
wt=$(sed -n '1s/.*"cwd":"\([^"]*\)".*/\1/p' "$session")
cd "$wt"
printf 'work for %s\n' "${{TASKS_NUMBER}}" > "task-${{TASKS_NUMBER}}.txt"
git add "task-${{TASKS_NUMBER}}.txt"
git commit -q -m "feat: task ${{TASKS_NUMBER}}"
echo '{{"type":"tool_execution_start","toolName":"bash"}}'
echo '{{"type":"tool_execution_end","toolName":"bash","isError":true}}'
echo '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"Summary for task '"${{TASKS_NUMBER}}"'"}}]}}}}'
"#,
        cap = capture_dir.display()
    ));

    // 1. Foreground `tasks run 1 --model fast --prompt "Extra focus"` merges into `main`.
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

    // 2. `tasks run 2 --no-merge` leaves task `done` without merging into `main`.
    let (code, out, err) = env.run_tasks(&["run", "2", "--no-merge"], &[]);
    assert_eq!(code, 0, "tasks run 2 --no-merge failed:\n{out}\n{err}");
    assert!(out.contains("DEMO-2 (No merge task) ready for review."));
    assert_eq!(env.task_status(2), "done");
    assert!(!env.repo_dir.join("task-2.txt").exists());

    // 3. Sequential multi-task `tasks run 3 4` merges both tasks cleanly.
    let (code, out, err) = env.run_tasks(&["run", "3", "4"], &[]);
    assert_eq!(code, 0, "tasks run 3 4 failed:\n{out}\n{err}");
    assert_eq!(env.task_status(3), "merged");
    assert_eq!(env.task_status(4), "merged");
    assert!(env.repo_dir.join("task-3.txt").exists());
    assert!(env.repo_dir.join("task-4.txt").exists());
    run_git(&env.repo_dir, &["fsck", "--strict"]);
}

/// Covers all blocked failure paths of `tasks run`:
/// non-zero exit, JSON `stopReason: "error"`, `Needs attention:`, uncommitted
/// changes in worktree, and switching away from the task branch.
#[test]
fn tasks_run_blocked_paths_and_status_reasons() {
    let env = TestEnv::new("BLK");
    for title in [
        "Nonzero exit",
        "Stop reason error",
        "Needs attention",
        "Dirty worktree",
        "Branch switch",
    ] {
        env.create_task(title, "body");
    }

    env.install_mock_pi(
        r#"#!/bin/sh
set -e
session=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --session) session="$2"; shift 2 ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
wt=$(sed -n '1s/.*"cwd":"\([^"]*\)".*/\1/p' "$session")
case "${TASKS_NUMBER}" in
  1)
    exit 9
    ;;
  2)
    echo '{"type":"message_end","message":{"role":"assistant","stopReason":"error","errorMessage":"upstream rate limit","content":[{"type":"text","text":"failed"}]}}'
    exit 0
    ;;
  3)
    echo '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Needs attention: missing fixture data"}]}}'
    exit 0
    ;;
  4)
    printf 'uncommitted\n' > "$wt/dirty.txt"
    echo '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Left dirty."}]}}'
    exit 0
    ;;
  5)
    git -C "$wt" checkout -q -b stray-branch
    echo '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Switched branch."}]}}'
    exit 0
    ;;
esac
"#,
    );

    let cases = [
        (1usize, 9i32, "exited with status 9"),
        (2, 1, "upstream rate limit"),
        (3, 1, "Needs attention: missing fixture data"),
        (4, 1, "worktree is dirty:"),
        (5, 1, "changed the task branch"),
    ];

    for (num, expected_code, expected_reason) in cases {
        let num_str = num.to_string();
        let (code, _, err) = env.run_tasks(&["run", &num_str], &[]);
        assert_eq!(
            code, expected_code,
            "task {num} should exit {expected_code}"
        );
        assert!(
            err.contains(expected_reason),
            "task {num} stderr missing {expected_reason:?}: {err:?}"
        );
        assert_eq!(
            env.task_status(num),
            "blocked",
            "task {num} must be marked blocked"
        );
    }

    // Verify `tasks status --json` surfaces the recorded claim reasons.
    let (code, status_json, err) = env.run_tasks(&["status", "--json"], &[]);
    assert_eq!(code, 0, "status --json failed: {err}");
    let v: serde_json::Value = serde_json::from_str(&status_json).unwrap();
    let tasks = v["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 5);
    for (num, _, expected_reason) in cases {
        let entry = tasks
            .iter()
            .find(|t| t["number"].as_u64() == Some(num as u64))
            .unwrap_or_else(|| panic!("missing task {num} in status --json: {status_json}"));
        assert_eq!(entry["status"], "blocked");
        assert!(
            entry["reason"]
                .as_str()
                .unwrap_or("")
                .contains(expected_reason),
            "task {num} reason mismatch: {entry}"
        );
    }
}

/// Covers interactive `tasks pi`:
/// - never passes `--mode json`; passes `--session`, resolved `--model`, `-- <prompt>`
/// - commit transitions task to `done` without merging into `main`
/// - subsequent `tasks pi` resumes the exact same session file and session ID
/// - clean exit without commits on an `open` task marks it `blocked` (unlike `tasks run`)
/// - non-zero exit marks task `blocked`
/// - never emits OSC 7501 even on a TTY inside tmux.
#[test]
fn tasks_pi_interactive_commit_resume_no_commit_nonzero_and_no_osc7501() {
    let env = TestEnv::new("PI");
    env.write_user_config(
        "models:\n  aliases:\n    smart: provider/opus:high\nterminal:\n  status: true\n",
    );
    env.create_task("Interactive commit", "body 1");
    env.create_task("Interactive no commit", "body 2");
    env.create_task("Interactive fail", "body 3");

    let cap_dir = env.tmp.path().join("pi-cap");
    fs::create_dir(&cap_dir).unwrap();
    env.install_mock_pi(&format!(
        r#"#!/bin/sh
set -e
log="{cap}/pi-${{TASKS_NUMBER}}-${{PI_CALL:-1}}.txt"
{{
  printf 'TASKS_ID=%s\n' "${{TASKS_ID:-}}"
  printf 'TASKS_NUMBER=%s\n' "${{TASKS_NUMBER:-}}"
  for a in "$@"; do
    printf 'ARG=%s\n' "$a"
  done
}} > "$log"
session=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --session) session="$2"; shift 2 ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
printf 'SESSION=%s\n' "$session" >> "$log"
wt=$(sed -n '1s/.*"cwd":"\([^"]*\)".*/\1/p' "$session")
case "${{TASKS_NUMBER}}" in
  1)
    if [ "${{PI_CALL:-1}}" = "1" ]; then
      printf 'interactive work\n' > "$wt/pi-1.txt"
      git -C "$wt" add pi-1.txt
      git -C "$wt" commit -q -m "feat: interactive pi 1"
    fi
    exit 0
    ;;
  2)
    exit 0
    ;;
  3)
    exit 4
    ;;
esac
"#,
        cap = cap_dir.display()
    ));

    // 1. `tasks pi 1` commits -> marks `done` (does NOT merge into `main`) and emits no OSC 7501.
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

    let cap1 = fs::read_to_string(cap_dir.join("pi-1-1.txt")).unwrap();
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

    // 2. Resuming `tasks pi 1` on `done` task reuses the exact same session file and stays `done`.
    let (code, pty_out2) = env.run_tasks_in_pty(&["pi", "1"], &[("PI_CALL", "2")]);
    assert_eq!(code, 0, "resume tasks pi 1 failed:\n{pty_out2}");
    assert!(
        pty_out2.contains("PI-1 (Interactive commit) ready for review."),
        "unexpected resume output:\n{pty_out2:?}"
    );
    assert_eq!(env.task_status(1), "done");
    let cap1_resume = fs::read_to_string(cap_dir.join("pi-1-2.txt")).unwrap();
    let session_2 = cap1_resume
        .lines()
        .find_map(|l| l.strip_prefix("SESSION="))
        .unwrap();
    assert_eq!(session_2, session_1, "resume must reuse session file");

    // 3. `tasks pi 2` exiting cleanly without commits on an `open` task marks it `blocked`.
    let (code, pty_out3) = env.run_tasks_in_pty(&["pi", "2"], &[]);
    assert_eq!(code, 1, "pty_out3={pty_out3:?}");
    assert!(
        pty_out3.contains("without implementation commits"),
        "expected no-commits blocked error, got: {pty_out3:?}"
    );
    assert_eq!(env.task_status(2), "blocked");

    // 4. `tasks pi 3` non-zero exit propagates exit code 4 and marks it `blocked`.
    let (code, pty_out4) = env.run_tasks_in_pty(&["pi", "3"], &[]);
    assert_eq!(code, 4, "pty_out4={pty_out4:?}");
    assert!(
        pty_out4.contains("exited with status 4"),
        "got: {pty_out4:?}"
    );
    assert_eq!(env.task_status(3), "blocked");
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
    env.install_mock_pi(&format!(
        r#"#!/bin/sh
set -e
printf '%s\n' "$@" > "{cap}/go-${{TASKS_NUMBER}}.args"
session=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --session) session="$2"; shift 2 ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
wt=$(sed -n '1s/.*"cwd":"\([^"]*\)".*/\1/p' "$session")
cd "$wt"
printf 'go-%s\n' "${{TASKS_NUMBER}}" > "go-${{TASKS_NUMBER}}.txt"
git add "go-${{TASKS_NUMBER}}.txt"
git commit -q -m "feat: go task ${{TASKS_NUMBER}}"
echo '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"Completed go task '"${{TASKS_NUMBER}}"'"}}]}}}}'
"#,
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

/// Verifies `tasks run --parallel` serializes concurrent `merge.lock` and
/// metadata `lock` acquisitions without dropping commits, losing status
/// transitions, or corrupting refs:
/// 1. 4 concurrent workers synchronize on a barrier right before exiting so all
///    4 race simultaneously into `merge.lock` and `lock`.
/// 2. Explicit `merge.lock` contention: holding `merge.lock` while 3 parallel
///    workers are ready to merge causes them to wait cleanly and succeed once released.
/// 3. Explicit metadata `lock` contention: holding `lock` while 2 parallel
///    workers start causes them to wait cleanly and succeed once released.
#[test]
fn tasks_run_parallel_serializes_concurrent_merge_lock_and_metadata_lock() {
    let env = TestEnv::new("PAR");
    for i in 1..=9 {
        env.create_task(&format!("Parallel task {i}"), &format!("body {i}"));
    }

    // 1. Barrier-synchronized 4-way merge/metadata race.
    let barrier_dir = env.tmp.path().join("barrier-4");
    fs::create_dir(&barrier_dir).unwrap();
    env.install_mock_pi(
        r#"#!/bin/sh
set -e
session=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --session) session="$2"; shift 2 ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
wt=$(sed -n '1s/.*"cwd":"\([^"]*\)".*/\1/p' "$session")
cd "$wt"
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
echo '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Done '"${TASKS_NUMBER}"'"}]}}'
"#,
    );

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

    // 2. Explicit `merge.lock` contention while 3 parallel workers are ready to merge.
    let state_dir = env.state_dir();
    let merge_lock_path = state_dir.join("merge.lock");
    let merge_barrier = env.tmp.path().join("barrier-merge-lock");
    fs::create_dir(&merge_barrier).unwrap();

    let held_merge_lock = StateLock::try_exclusive(&merge_lock_path).unwrap();
    let child = env
        .base_cmd(
            &["run", "--parallel", "5", "6", "7"],
            &[
                ("BARRIER_DIR", merge_barrier.to_str().unwrap()),
                ("BARRIER_COUNT", "3"),
            ],
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn parallel merge-lock test");

    // Wait until all 3 mock pi workers have passed the barrier, exited,
    // recorded their summaries, and released their run locks while still
    // holding their task locks (blocked on `merge.lock`).
    wait_until(
        Duration::from_secs(20),
        "all 3 workers entering merge.lock contention",
        || {
            (5..=7).all(|n| {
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
        !env.repo_dir.join("par-5.txt").exists()
            && !env.repo_dir.join("par-6.txt").exists()
            && !env.repo_dir.join("par-7.txt").exists(),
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
    for n in 5..=7 {
        assert_eq!(env.task_status(n), "merged");
        assert_eq!(
            fs::read_to_string(env.repo_dir.join(format!("par-{n}.txt"))).unwrap(),
            format!("parallel-{n}\n")
        );
    }

    // 3. Explicit metadata `lock` contention while 2 parallel workers start & update status.
    let metadata_lock_path = state_dir.join("lock");
    let held_meta_lock = StateLock::try_exclusive(&metadata_lock_path).unwrap();
    let child2 = env
        .base_cmd(&["run", "--parallel", "8", "9"], &[])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn parallel metadata-lock test");

    // Wait until both workers have acquired their run locks and reached the
    // `commit_status_for_topic(..., "active")` call blocked on `metadata_lock_path`.
    wait_until(
        Duration::from_secs(20),
        "both workers reaching metadata lock contention",
        || {
            probe_lock_held(&run_lock_path(&state_dir, 8)).unwrap_or(false)
                && probe_lock_held(&run_lock_path(&state_dir, 9)).unwrap_or(false)
        },
    );
    assert_eq!(
        env.task_status(8),
        "open",
        "task 8 must not transition while metadata lock is held"
    );
    assert_eq!(
        env.task_status(9),
        "open",
        "task 9 must not transition while metadata lock is held"
    );
    drop(held_meta_lock);

    let out2 = child2.wait_with_output().unwrap();
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert!(
        out2.status.success(),
        "metadata lock contention run failed:\nstdout={stdout2}\nstderr={stderr2}"
    );
    for n in 8..=9 {
        assert_eq!(env.task_status(n), "merged");
        assert_eq!(
            fs::read_to_string(env.repo_dir.join(format!("par-{n}.txt"))).unwrap(),
            format!("parallel-{n}\n")
        );
    }

    run_git(&env.repo_dir, &["fsck", "--strict"]);
}

/// Covers `tasks run --background` (single task with forwarded `--model`/`--prompt`,
/// `--no-merge`, and `--background --parallel`).
#[test]
fn tasks_run_background_single_no_merge_and_parallel() {
    let env = TestEnv::new("BG");
    env.write_user_config(
        "models:\n  aliases:\n    fast: provider/bg-model:low\nterminal:\n  status: true\n",
    );
    for i in 1..=4 {
        env.create_task(&format!("Background task {i}"), &format!("body {i}"));
    }

    let cap_dir = env.tmp.path().join("bg-cap");
    fs::create_dir(&cap_dir).unwrap();
    let gate_file = env.tmp.path().join("bg-release");
    env.install_mock_pi(&format!(
        r#"#!/bin/sh
set -e
printf '%s\n' "$@" > "{cap}/bg-${{TASKS_NUMBER}}.args"
if [ -n "${{BG_GATE:-}}" ]; then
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
session=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --session) session="$2"; shift 2 ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
wt=$(sed -n '1s/.*"cwd":"\([^"]*\)".*/\1/p' "$session")
cd "$wt"
printf 'bg-%s\n' "${{TASKS_NUMBER}}" > "bg-${{TASKS_NUMBER}}.txt"
git add "bg-${{TASKS_NUMBER}}.txt"
git commit -q -m "feat: background ${{TASKS_NUMBER}}"
echo '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"BG done '"${{TASKS_NUMBER}}"'"}}]}}}}'
"#,
        cap = cap_dir.display()
    ));

    let mut guard = ProcessGroupGuard::new();

    // 1. `tasks run 1 --background --model fast --prompt "BG custom"` returns immediately
    //    even while mock `pi` is blocked on `gate_file`, and emits no OSC 7501.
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

    // 2. `tasks run 2 --background --no-merge` transitions to `done` without merging into `main`.
    let (code, out, err) = env.run_tasks(&["run", "2", "--background", "--no-merge"], &[]);
    assert_eq!(code, 0, "run --background --no-merge failed: {err}");
    let pid2 = parse_bg_pid(&out);
    guard.push(pid2);
    wait_until(
        Duration::from_secs(15),
        "background --no-merge task 2 to finish",
        || env.task_status(2) == "done" && !pid_alive(pid2),
    );
    assert!(!env.repo_dir.join("bg-2.txt").exists());

    // 3. `tasks run --background --parallel 3 4` runs both in parallel detached and merges both.
    let (code, out, err) = env.run_tasks(&["run", "--background", "--parallel", "3", "4"], &[]);
    assert_eq!(code, 0, "run --background --parallel failed: {err}");
    let pids34 = parse_bg_pids(&out);
    assert_eq!(pids34.len(), 2, "expected 2 detached PIDs, got: {out:?}");
    guard.extend(pids34.iter().copied());
    wait_until(
        Duration::from_secs(15),
        "background parallel tasks 3 & 4 to merge and exit",
        || {
            env.task_status(3) == "merged"
                && env.task_status(4) == "merged"
                && pids34.iter().all(|&p| !pid_alive(p))
        },
    );
    assert_eq!(
        fs::read_to_string(env.repo_dir.join("bg-3.txt")).unwrap(),
        "bg-3\n"
    );
    assert_eq!(
        fs::read_to_string(env.repo_dir.join("bg-4.txt")).unwrap(),
        "bg-4\n"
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
    env.install_mock_pi(&format!(
        r#"#!/bin/sh
set -e
printf '%s\n' "$@" > "{cap}/gobg-${{TASKS_NUMBER}}.args"
i=0
while [ ! -f "{gate}" ]; do
  i=$((i + 1))
  if [ "$i" -gt 400 ]; then
    echo "gobg gate timeout" >&2
    exit 1
  fi
  sleep 0.02
done
session=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --session) session="$2"; shift 2 ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
wt=$(sed -n '1s/.*"cwd":"\([^"]*\)".*/\1/p' "$session")
cd "$wt"
printf 'gobg-impl\n' > "gobg-1.txt"
git add gobg-1.txt
git commit -q -m "feat: go background"
echo '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"Go background complete."}}]}}}}'
"#,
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
        None,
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
        None,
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

#[test]
fn find_executable_in_path_skips_inaccessible_executable_bits() {
    let tmp = TempDir::new().unwrap();
    let dir_masked = tmp.path().join("bin-masked");
    let dir_valid = tmp.path().join("bin-valid");
    fs::create_dir(&dir_masked).unwrap();
    fs::create_dir(&dir_valid).unwrap();

    // A regular file with mode 0o601 has `mode & 0o111 != 0` (other execute bit),
    // yet for the non-root owner `access(X_OK)` fails with EACCES.
    let masked_pi = dir_masked.join("pi");
    fs::write(&masked_pi, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&masked_pi, fs::Permissions::from_mode(0o601)).unwrap();

    let valid_pi = dir_valid.join("pi");
    write_executable(&valid_pi, "#!/bin/sh\nexit 0\n");

    let path_both = std::env::join_paths([&dir_masked, &dir_valid]).unwrap();
    let path_masked_only = std::env::join_paths([&dir_masked]).unwrap();

    if !is_root() {
        assert_eq!(
            find_executable_in_path("pi", Some(&path_both), tmp.path()),
            Some(valid_pi),
            "inaccessible 0o601 file earlier in PATH must not mask valid executable later in PATH"
        );
        assert_eq!(
            find_executable_in_path("pi", Some(&path_masked_only), tmp.path()),
            None,
            "inaccessible 0o601 file must not be treated as executable"
        );
    }
}

/// Covers `tasks go` (foreground + `--background`) and `tasks run` launched from
/// a bare-in-`.git` container root (including under `safe.bareRepository=explicit`),
/// plus rejection from inside `<container>/.git`.
#[test]
fn tasks_go_and_run_from_bare_in_dot_git_container_root() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let bin_dir = tmp.path().join("bin");
    let cap_dir = tmp.path().join("captures");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();
    fs::create_dir_all(&cap_dir).unwrap();

    // Set up bare-in-.git container:
    //   <container>/.git      (bare repo, core.bare = true)
    //   <container>/main      (linked implementation worktree)
    let container = tmp.path().join("bare-container");
    fs::create_dir_all(&container).unwrap();
    let bare_git = container.join(".git");
    run_git(&container, &["init", "--bare", bare_git.to_str().unwrap()]);

    let seed = tmp.path().join("seed");
    fs::create_dir_all(&seed).unwrap();
    run_git(&seed, &["init", "-b", "main"]);
    run_git(&seed, &["config", "user.name", "Tester"]);
    run_git(&seed, &["config", "user.email", "tester@example.invalid"]);
    fs::write(seed.join("README.md"), b"bare\n").unwrap();
    run_git(&seed, &["add", "README.md"]);
    run_git(&seed, &["commit", "-m", "init"]);
    run_git(
        &seed,
        &[
            "push",
            bare_git.to_str().unwrap(),
            "refs/heads/main:refs/heads/main",
        ],
    );

    let main_wt = container.join("main");
    run_git(
        &bare_git,
        &["worktree", "add", main_wt.to_str().unwrap(), "main"],
    );
    run_git(&bare_git, &["config", "user.name", "Tester"]);
    run_git(
        &bare_git,
        &["config", "user.email", "tester@example.invalid"],
    );

    let d_env = clean_env(&home);
    let sig_env = SignatureEnv {
        author_name: Some("Tester".to_string()),
        author_email: Some("tester@example.invalid".to_string()),
        committer_name: Some("Tester".to_string()),
        committer_email: Some("tester@example.invalid".to_string()),
        fallback_unix_secs: 1_700_000_000,
        ..SignatureEnv::default()
    };
    let main_opened = open_fail_closed(&main_wt, &d_env, &OpenHooks::default()).unwrap();
    TaskStore::init(&main_opened, &d_env, "BARE", None, &sig_env, false).unwrap();

    write_executable(
        &bin_dir.join("pi"),
        &format!(
            r#"#!/bin/sh
set -e
session=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --session) session="$2"; shift 2 ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
wt=$(sed -n '1s/.*"cwd":"\([^"]*\)".*/\1/p' "$session")
{{
  printf 'PWD=%s\n' "$(pwd -P)"
  printf 'WT=%s\n' "$wt"
  printf 'TASKS_ID=%s\n' "${{TASKS_ID:-}}"
}} > "{cap}/task-${{TASKS_NUMBER}}.txt"
cd "$wt"
printf 'bare-work-%s\n' "${{TASKS_NUMBER}}" > "bare-${{TASKS_NUMBER}}.txt"
git add "bare-${{TASKS_NUMBER}}.txt"
git commit -q -m "feat: bare task ${{TASKS_NUMBER}}"
echo '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"Completed bare task '"${{TASKS_NUMBER}}"'"}}]}}}}'
"#,
            cap = cap_dir.display()
        ),
    );

    let base_path = std::env::var("PATH").unwrap_or_default();
    let path_val = format!("{}:{base_path}", bin_dir.display());
    let canon_container = fs::canonicalize(&container).unwrap();

    let run_in = |dir: &std::path::Path, args: &[&str]| -> (i32, String, String) {
        let mut cmd = tasks_cmd(dir, &home);
        cmd.args(args)
            .env("PATH", &path_val)
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "safe.bareRepository")
            .env("GIT_CONFIG_VALUE_0", "explicit");
        let out = cmd.output().expect("spawn tasks");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    // 1. Foreground `tasks go` from `<container>/` under `safe.bareRepository=explicit`.
    let (code, out, err) = run_in(&container, &["go", "Foreground bare go"]);
    assert_eq!(code, 0, "tasks go failed:\nout={out}\nerr={err}");
    assert!(
        out.contains("BARE-1 (Foreground bare go) merged into local main."),
        "out={out}"
    );
    assert!(container.join("tasks").is_dir());
    assert_eq!(
        fs::read_to_string(main_wt.join("bare-1.txt")).unwrap(),
        "bare-work-1\n"
    );
    let cap1 = fs::read_to_string(cap_dir.join("task-1.txt")).unwrap();
    assert!(
        cap1.contains(&format!("PWD={}\n", canon_container.display())),
        "expected pi cwd to be container root, got:\n{cap1}"
    );
    assert!(
        cap1.contains(&format!(
            "WT={}/.agent-worktrees/bare-1",
            canon_container.display()
        )),
        "expected worktree under container/.agent-worktrees, got:\n{cap1}"
    );
    assert!(
        !container.join(".agent-worktrees/bare-1").exists(),
        "merged task worktree should be auto-removed"
    );

    // 2. Background `tasks go --background` from `<container>/`.
    let (code, out, err) = run_in(&container, &["go", "--background", "Background bare go"]);
    assert_eq!(
        code, 0,
        "tasks go --background failed:\nout={out}\nerr={err}"
    );
    assert!(out.contains("BARE-2: Background bare go"), "out={out}");
    assert!(out.contains("Checkout: "), "out={out}");
    let bg_pid = parse_bg_pid(&out);
    wait_until(
        Duration::from_secs(15),
        "background bare go worker to finish and merge",
        || !pid_alive(bg_pid) && main_wt.join("bare-2.txt").is_file(),
    );
    assert_eq!(
        fs::read_to_string(main_wt.join("bare-2.txt")).unwrap(),
        "bare-work-2\n"
    );

    // 3. `tasks create` + `tasks run 3` from `<container>/`.
    let (code, _, err) = run_in(&container, &["create", "Run bare task", "--body", "Run it"]);
    assert_eq!(code, 0, "tasks create 3 failed: {err}");
    let (code, out, err) = run_in(&container, &["run", "3"]);
    assert_eq!(code, 0, "tasks run 3 failed:\nout={out}\nerr={err}");
    assert!(
        out.contains("BARE-3 (Run bare task) merged into local main."),
        "out={out}"
    );
    assert_eq!(
        fs::read_to_string(main_wt.join("bare-3.txt")).unwrap(),
        "bare-work-3\n"
    );

    // 4. `tasks go` from inside `<container>/.git` fails closed without creating a task.
    let (code, _, err) = run_in(&bare_git, &["go", "Blocked inside dot git"]);
    assert_eq!(code, 1, "tasks go inside .git/ must fail");
    assert!(
        err.contains("run task commands from an implementation worktree"),
        "got: {err}"
    );
    let opened_after = open_fail_closed(&main_wt, &d_env, &OpenHooks::default()).unwrap();
    let store_after = TaskStore::open(&opened_after, &d_env).unwrap();
    assert!(
        store_after.read(4).is_err(),
        "rejected tasks go inside .git/ must not create BARE-4"
    );
}

#[test]
fn tasks_run_honors_pi_coding_agent_dir_from_process_env() {
    let env = TestEnv::new("PIDIR");
    env.create_task("Custom agent dir", "Verify PI_CODING_AGENT_DIR");
    env.install_mock_pi(
        r#"#!/bin/sh
set -e
echo '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Done"}]}}'
"#,
    );

    let custom_agent_dir = env.tmp.path().join("custom-pi-agent");
    let custom_str = custom_agent_dir.to_string_lossy().into_owned();
    let (code, out, err) = env.run_tasks(
        &["run", "1", "--no-merge"],
        &[("PI_CODING_AGENT_DIR", &custom_str)],
    );
    assert_eq!(code, 0, "tasks run 1 failed:\nout={out}\nerr={err}");

    let expected_prefix = custom_agent_dir.join("sessions/dev.wincent.tasks");
    let claim = read_task_session(&env.state_dir(), 1)
        .unwrap()
        .expect("saved claim record");
    assert!(
        std::path::Path::new(&claim.session_file).starts_with(&expected_prefix),
        "expected session file under {}, got {}",
        expected_prefix.display(),
        claim.session_file
    );
    assert!(
        !env.tmp.path().join(".pi/agent/sessions").exists(),
        "default $HOME/.pi/agent/sessions must not be created when PI_CODING_AGENT_DIR is set"
    );
}
