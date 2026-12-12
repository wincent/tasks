use std::fs;
use std::io::{BufRead, BufReader, Write as _};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use crate::common::PidGuard;
use crate::fixtures::{
    PtyRunConfig, clean_env, init_tasks_repo_with, invoke_cli, prepend_path, run_git,
    run_tasks_pty_combined, run_tasks_pty_until, tasks_cmd, test_sig_env, wait_child_exit,
    write_executable,
};
use tasks::cli::workflow::{TaskSessionRecord, legacy_session_launch_path, write_task_session};
use tasks::discovery::{OpenHooks, open_fail_closed};
use tasks::state::repo_state_dir;
use tasks::store::TaskStore;
use tempfile::TempDir;

fn pty_cfg<'a>(extra_env: &'a [(&'a str, &'a str)]) -> PtyRunConfig<'a> {
    PtyRunConfig::with_env(extra_env)
        .with_cols(100)
        .with_disable_onlcr(false)
}

#[test]
fn tail_pty_header_styling_no_color_and_no_follow_flag() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo_with(&tmp, "TAIL", None, false);
    fs::write(repo.join(".gitignore"), ".agent-worktrees/\n").unwrap();
    run_git(&repo, &["add", ".gitignore"]);
    run_git(&repo, &["commit", "-m", "ignore worktrees"]);
    let (code, _, err) = invoke_cli(&repo, &home, &["init"]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Task one", "--body", "Do it"]);
    assert_eq!(code, 0, "{err}");

    let bin_dir = tmp.path().join("bin");
    fs::create_dir(&bin_dir).unwrap();
    let mock_pi = bin_dir.join("pi");
    write_executable(
        &mock_pi,
        r#"#!/bin/sh
session=""
prev=""
for a in "$@"; do
  if [ "$prev" = "--session" ]; then session="$a"; fi
  prev="$a"
done
printf '{"type":"message","message":{"role":"user","content":[{"type":"text","text":"Hello"}]}}\n' >> "$session"
printf '{"type":"message","message":{"role":"assistant","content":[{"type":"thinking","thinking":"Hmm"},{"type":"text","text":"Checking"},{"type":"toolCall","id":"c1","name":"bash","arguments":{"command":"echo ok"}}]}}\n' >> "$session"
printf '{"type":"message","message":{"role":"toolResult","toolCallId":"c1","toolName":"bash","content":[{"type":"text","text":"ok\\n"}],"isError":false}}\n' >> "$session"
printf '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"Needs attention: API key required."}]}}\n'
"#,
    );
    let path_env = prepend_path(&bin_dir);

    let (code, _) =
        run_tasks_pty_combined(&repo, &home, &["run", "1"], pty_cfg(&[("PATH", &path_env)]));
    assert_eq!(code, 1);

    // `tasks tail 1` prints stderr header and styled entries on PTY.
    let tail_pty = run_tasks_pty_until(
        &repo,
        &home,
        &["tail", "1"],
        pty_cfg(&[]),
        "[result bash: ok]",
    );
    assert!(
        tail_pty.contains("TAIL-1: Task one")
            && tail_pty.contains("Following ")
            && tail_pty.contains("(Ctrl-C stops the viewer)")
            && tail_pty.contains("\x1b[1;32m[user]\x1b[0m")
            && tail_pty.contains("\x1b[1;36m[assistant]\x1b[0m")
            && tail_pty.contains("\x1b[2;35m[thinking]\x1b[0m")
            && tail_pty.contains("\x1b[1;33m[tool bash → echo ok]\x1b[0m")
            && tail_pty.contains("\x1b[32m[result bash: ok]\x1b[0m"),
        "unexpected tail PTY output: {tail_pty:?}"
    );

    // `NO_COLOR=""` (present, even empty) disables ANSI color in `tasks tail` on a PTY.
    let tail_no_color = run_tasks_pty_until(
        &repo,
        &home,
        &["tail", "1"],
        pty_cfg(&[("NO_COLOR", "")]),
        "[result bash: ok]",
    );
    assert!(
        tail_no_color.contains("[user]")
            && tail_no_color.contains("[assistant]")
            && tail_no_color.contains("[result bash: ok]")
            && !tail_no_color.contains("\x1b["),
        "expected uncolored tail output with NO_COLOR=\"\", got: {tail_no_color:?}"
    );

    // Undocumented `--no-follow` flag is rejected with exit code 2.
    let (code, out, err) = invoke_cli(&repo, &home, &["tail", "1", "--no-follow"]);
    assert_eq!(code, 2, "stdout={out:?} stderr={err:?}");
    assert!(out.is_empty());
    assert!(
        err.contains("--no-follow"),
        "expected error mentioning --no-follow, got: {err:?}"
    );
}

struct LegacyTailFixture {
    _tmp: TempDir,
    repo: PathBuf,
    home: PathBuf,
    state_dir: PathBuf,
    sessions_dir: PathBuf,
    canonical_wt_str: String,
    header: serde_json::Value,
}

impl LegacyTailFixture {
    fn new(write_legacy_session: bool) -> Self {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_tasks_repo_with(&tmp, "TAIL", None, false);
        let (code, _, err) = invoke_cli(&repo, &home, &["create", "Tail target", "--body", "spec"]);
        assert_eq!(code, 0, "{err}");

        let common_dir = fs::canonicalize(repo.join(".git")).unwrap();
        let state_dir = repo_state_dir(&common_dir);
        let sessions_dir = state_dir.join("sessions");
        fs::create_dir_all(&sessions_dir).unwrap();

        let wt = repo.join(".agent-worktrees").join("tail-1-legacy");
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "task/tail-1-legacy",
                wt.to_str().unwrap(),
                "HEAD",
            ],
        );
        let canonical_wt = fs::canonicalize(&wt).unwrap();
        let canonical_wt_str = canonical_wt.to_string_lossy().into_owned();

        let header = serde_json::json!({
            "type": "session",
            "id": "legacy-id-1",
            "cwd": canonical_wt_str,
        });

        if write_legacy_session {
            let legacy_session_path = sessions_dir.join("legacy-1.jsonl");
            let mut body = format!("{header}\n");
            for i in 0..40 {
                // Make each record ~2 KiB so total output (> 80 KiB) exceeds pipe buffers for EPIPE testing.
                let msg = serde_json::json!({
                    "type": "message",
                    "message": {
                        "role": "assistant",
                        "content": format!("LEGACY_LINE_{i} {}", "x".repeat(2048))
                    }
                });
                body.push_str(&format!("{msg}\n"));
            }
            fs::write(&legacy_session_path, &body).unwrap();
            let launch_path = legacy_session_launch_path(&state_dir, &canonical_wt_str, 1);
            fs::write(&launch_path, format!("{}\n", legacy_session_path.display())).unwrap();
        }

        Self {
            _tmp: tmp,
            repo,
            home,
            state_dir,
            sessions_dir,
            canonical_wt_str,
            header,
        }
    }
}

#[test]
fn tail_legacy_launch_fallback_without_claim() {
    let fx = LegacyTailFixture::new(true);

    let pty_legacy = run_tasks_pty_until(
        &fx.repo,
        &fx.home,
        &["tail", "1"],
        pty_cfg(&[]),
        "LEGACY_LINE_39",
    );
    assert!(
        pty_legacy.contains("TAIL-1: Tail target") && pty_legacy.contains("LEGACY_LINE_0"),
        "expected legacy fallback output, got: {pty_legacy:?}"
    );
}

#[test]
fn tail_legacy_launch_fallback_with_empty_claim_session_file() {
    let fx = LegacyTailFixture::new(true);

    write_task_session(
        &fx.state_dir,
        1,
        &TaskSessionRecord {
            worktree: fx.canonical_wt_str.clone(),
            branch: "refs/heads/task/tail-1-legacy".to_string(),
            session_id: None,
            session_file: String::new(),
            ..Default::default()
        },
    )
    .unwrap();
    let pty_legacy_claim = run_tasks_pty_until(
        &fx.repo,
        &fx.home,
        &["tail", "1"],
        pty_cfg(&[]),
        "LEGACY_LINE_39",
    );
    assert!(
        pty_legacy_claim.contains("LEGACY_LINE_39"),
        "expected legacy fallback with empty session_file, got: {pty_legacy_claim:?}"
    );
}

#[test]
fn tail_exits_cleanly_on_broken_pipe() {
    let fx = LegacyTailFixture::new(true);

    let mut guard = PidGuard::new();
    let mut child = tasks_cmd(&fx.repo, &fx.home)
        .args(["tail", "1"])
        .env("TERM", "xterm-256color")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn tasks tail 1");
    guard.push(child.id() as libc::pid_t);
    {
        let stdout = child.stdout.take().unwrap();
        let mut reader = BufReader::new(stdout);
        let mut first_line = String::new();
        reader.read_line(&mut first_line).unwrap();
        assert_eq!(first_line.trim(), "[assistant]");
        // Dropping `reader` closes the read end of the pipe -> next write in child hits EPIPE!
    }
    let status = wait_child_exit(
        &mut child,
        Duration::from_secs(5),
        "tasks tail to exit after stdout pipe closed (EPIPE)",
    );
    assert_eq!(
        status.code(),
        Some(0),
        "expected clean exit 0 on broken pipe, got: {status:?}"
    );
}

#[test]
fn tail_invalid_session_header_fails_before_printing_banner() {
    let fx = LegacyTailFixture::new(false);

    // Invalid header (missing trailing '\n') fails BEFORE printing `Following ` banner.
    let bad_session = fx.sessions_dir.join("bad-header.jsonl");
    fs::write(&bad_session, fx.header.to_string()).unwrap(); // no trailing '\n'
    write_task_session(
        &fx.state_dir,
        1,
        &TaskSessionRecord {
            worktree: fx.canonical_wt_str.clone(),
            branch: "refs/heads/task/tail-1-legacy".to_string(),
            session_id: Some("legacy-id-1".to_string()),
            session_file: bad_session.to_string_lossy().into_owned(),
            ..Default::default()
        },
    )
    .unwrap();
    let (code, out, err) = invoke_cli(&fx.repo, &fx.home, &["tail", "1"]);
    assert_eq!(code, 1, "stdout={out:?} stderr={err:?}");
    assert!(out.is_empty());
    assert!(
        err.contains("open saved Pi session bad-header.jsonl: invalid saved Pi session header"),
        "unexpected error: {err:?}"
    );
    assert!(
        !err.contains("Following ") && !err.contains("Ctrl-C stops the viewer"),
        "premature banner printed on invalid header: {err:?}"
    );
}

#[test]
fn tail_active_inference_wraps_corrupt_claim_error() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo_with(&tmp, "TAIL", None, false);
    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Tail target", "--body", "spec"]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Second task", "--body", "spec"]);
    assert_eq!(code, 0, "{err}");

    let common_dir = fs::canonicalize(repo.join(".git")).unwrap();
    let state_dir = repo_state_dir(&common_dir);
    fs::create_dir_all(&state_dir).unwrap();

    let mut corrupt_claim = fs::File::create(state_dir.join("claim-2.json")).unwrap();
    corrupt_claim.write_all(b"{not json").unwrap();
    let (code, out, err) = invoke_cli(&repo, &home, &["tail"]);
    assert_eq!(code, 1, "stdout={out:?} stderr={err:?}");
    assert!(out.is_empty());
    assert!(
        err.contains("cannot infer active task; use `tasks tail NUMBER`:"),
        "expected active-inference wrapper, got: {err:?}"
    );
}

#[test]
fn tail_follows_ticket_with_heading_filename_mismatch_invalid_status_or_conflicts() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo_with(&tmp, "TAIL", None, false);

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let mut store = TaskStore::open(&opened, &env).unwrap();

    store
        .commit_changes(
            &[
                (
                    "TAIL-1 Filename title.md",
                    b"# TAIL-1: Heading title\n\nStatus: open\n\n## Description\n\nBody.\n",
                ),
                (
                    "TAIL-2 Invalid status.md",
                    b"# TAIL-2: Invalid status\n\nStatus: bogus-status\n\n## Description\n\nBody.\n",
                ),
                (
                    "TAIL-3 Conflict task.md",
                    b"# TAIL-3: Conflict task\n\nStatus: open\n\n<<<<<<< HEAD\nfoo\n=======\nbar\n>>>>>>> theirs\n",
                ),
            ],
            &[],
            "seed relaxed-display tickets",
            &test_sig_env(),
        )
        .unwrap();

    // Confirm strict `read` rejects all three tickets.
    for n in [1, 2, 3] {
        assert!(
            store.read(n).is_err(),
            "expected strict store.read({n}) to reject ticket"
        );
    }

    let common_dir = fs::canonicalize(repo.join(".git")).unwrap();
    let state_dir = repo_state_dir(&common_dir);
    let sessions_dir = state_dir.join("sessions");
    fs::create_dir_all(&sessions_dir).unwrap();

    let cases = [
        (1usize, "TAIL-1: Heading title", "MISMATCH_OK"),
        (2usize, "TAIL-2: Invalid status", "INVALID_STATUS_OK"),
        (3usize, "TAIL-3: Conflict task", "CONFLICT_OK"),
    ];

    for (n, expected_header, marker) in cases {
        let wt = repo.join(".agent-worktrees").join(format!("tail-{n}"));
        fs::create_dir_all(&wt).unwrap();
        let canonical_wt = fs::canonicalize(&wt).unwrap();
        let canonical_wt_str = canonical_wt.to_string_lossy().into_owned();

        let session_path = sessions_dir.join(format!("session-{n}.jsonl"));
        let session_id = format!("session-id-{n}");
        let header = serde_json::json!({
            "type": "session",
            "id": session_id,
            "cwd": canonical_wt_str,
        });
        let msg = serde_json::json!({
            "type": "message",
            "message": {
                "role": "assistant",
                "content": marker,
            }
        });
        fs::write(&session_path, format!("{header}\n{msg}\n")).unwrap();

        write_task_session(
            &state_dir,
            n,
            &TaskSessionRecord {
                worktree: canonical_wt_str,
                branch: format!("refs/heads/task/tail-{n}"),
                session_id: Some(session_id),
                session_file: session_path.to_string_lossy().into_owned(),
                ..Default::default()
            },
        )
        .unwrap();

        let num_str = n.to_string();
        let out = run_tasks_pty_until(&repo, &home, &["tail", &num_str], pty_cfg(&[]), marker);
        assert!(
            out.contains(expected_header) && out.contains("Following ") && out.contains(marker),
            "case {n}: unexpected tail output: {out:?}"
        );
    }
}
