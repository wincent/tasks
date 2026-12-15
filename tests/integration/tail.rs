use std::fs;
use std::io::{BufRead, BufReader, Write as _};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use crate::common::PidGuard;
use crate::fixtures::{
    PtyRunConfig, TestEnv, clean_env, init_tasks_repo, init_tasks_repo_with, invoke_cli, run_git,
    run_tasks_pty_until, tasks_cmd, test_sig_env, wait_child_exit,
};
use tasks::cli::workflow::{TaskSessionRecord, legacy_session_launch_path, write_task_session};
use tasks::discovery::{OpenHooks, open_fail_closed};
use tasks::state::repo_state_dir;
use tasks::store::TaskStore;
use tempfile::TempDir;

#[test]
fn tail_pty_header_styling_no_color_and_no_follow_flag() {
    let env = TestEnv::new("TAIL");
    env.create_task("Task one", "Do it");
    env.install_mock_pi_with_session(
        r#"printf '{"type":"message","message":{"role":"user","content":[{"type":"text","text":"Hello"}]}}\n' >> "$session"
printf '{"type":"message","message":{"role":"assistant","content":[{"type":"thinking","thinking":"Hmm"},{"type":"text","text":"Checking"},{"type":"toolCall","id":"c1","name":"bash","arguments":{"command":"echo ok"}}]}}\n' >> "$session"
printf '{"type":"message","message":{"role":"toolResult","toolCallId":"c1","toolName":"bash","content":[{"type":"text","text":"ok\\n"}],"isError":false}}\n' >> "$session"
printf '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"Needs attention: API key required."}]}}\n'"#,
    );

    let (code, _) = env.run_tasks_in_pty_with_config(
        &["run", "1"],
        PtyRunConfig::default()
            .with_cols(100)
            .with_disable_onlcr(false),
    );
    assert_eq!(code, 1);

    // `tasks tail 1` prints stderr header and styled entries on PTY.
    let tail_pty = run_tasks_pty_until(
        &env.repo_dir,
        env.tmp.path(),
        &["tail", "1"],
        PtyRunConfig::default()
            .with_cols(100)
            .with_disable_onlcr(false),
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
        &env.repo_dir,
        env.tmp.path(),
        &["tail", "1"],
        PtyRunConfig::with_env(&[("NO_COLOR", "")])
            .with_cols(100)
            .with_disable_onlcr(false),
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
    let (code, out, err) = env.invoke_cli(&["tail", "1", "--no-follow"]);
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
        PtyRunConfig::default()
            .with_cols(100)
            .with_disable_onlcr(false),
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
        PtyRunConfig::default()
            .with_cols(100)
            .with_disable_onlcr(false),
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
        let out = run_tasks_pty_until(
            &repo,
            &home,
            &["tail", &num_str],
            PtyRunConfig::default()
                .with_cols(100)
                .with_disable_onlcr(false),
            marker,
        );
        assert!(
            out.contains(expected_header) && out.contains("Following ") && out.contains(marker),
            "case {n}: unexpected tail output: {out:?}"
        );
    }
}

#[test]
fn tail_formats_following_session_path_with_home_and_relative_rules() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "TAIL");
    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Home session", "--body", "b"]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Legacy session", "--body", "b"]);
    assert_eq!(code, 0, "{err}");

    let state_dir = repo.join(".git/tasks");
    let wt = repo.join(".agent-worktrees/tail-fmt");
    fs::create_dir_all(&wt).unwrap();
    let canon_wt = fs::canonicalize(&wt).unwrap();
    let wt_str = canon_wt.to_string_lossy().into_owned();

    // 1. Pi session under $HOME abbreviates to ~/.pi/...
    let pi_dir = home.join(".pi/agent/sessions/dev.wincent.tasks");
    fs::create_dir_all(&pi_dir).unwrap();
    let pi_sess = pi_dir.join("fmt-session.jsonl");
    let header1 = serde_json::json!({"type": "session", "id": "sid-1", "cwd": wt_str});
    let msg1 = serde_json::json!({"type": "message", "message": {"role": "assistant", "content": "HOME_SESSION_MARKER"}});
    fs::write(&pi_sess, format!("{header1}\n{msg1}\n")).unwrap();
    write_task_session(
        &state_dir,
        1,
        &TaskSessionRecord {
            worktree: wt_str.clone(),
            branch: "refs/heads/task/tail-1".to_string(),
            session_id: Some("sid-1".to_string()),
            session_file: pi_sess.to_string_lossy().into_owned(),
            ..Default::default()
        },
    )
    .unwrap();

    let out1 = run_tasks_pty_until(
        &repo,
        &home,
        &["tail", "1"],
        PtyRunConfig::default()
            .with_cols(120)
            .with_disable_onlcr(false),
        "HOME_SESSION_MARKER",
    );
    assert!(
        out1.contains("Following ~/.pi/agent/sessions/dev.wincent.tasks/fmt-session.jsonl (Ctrl-C stops the viewer)"),
        "expected ~/ session path in tail banner, got:\n{out1:?}"
    );

    // 2. Legacy session under .git/tasks/sessions/ formats relative to repo root.
    let legacy_dir = state_dir.join("sessions");
    fs::create_dir_all(&legacy_dir).unwrap();
    let legacy_sess = legacy_dir.join("legacy-2.jsonl");
    let header2 = serde_json::json!({"type": "session", "id": "sid-2", "cwd": wt_str});
    let msg2 = serde_json::json!({"type": "message", "message": {"role": "assistant", "content": "LEGACY_SESSION_MARKER"}});
    fs::write(&legacy_sess, format!("{header2}\n{msg2}\n")).unwrap();
    write_task_session(
        &state_dir,
        2,
        &TaskSessionRecord {
            worktree: wt_str,
            branch: "refs/heads/task/tail-2".to_string(),
            session_id: Some("sid-2".to_string()),
            session_file: legacy_sess.to_string_lossy().into_owned(),
            ..Default::default()
        },
    )
    .unwrap();

    let out2 = run_tasks_pty_until(
        &repo,
        &home,
        &["tail", "2"],
        PtyRunConfig::default()
            .with_cols(120)
            .with_disable_onlcr(false),
        "LEGACY_SESSION_MARKER",
    );
    assert!(
        out2.contains("Following .git/tasks/sessions/legacy-2.jsonl (Ctrl-C stops the viewer)"),
        "expected cwd-relative legacy session path in tail banner, got:\n{out2:?}"
    );
}
