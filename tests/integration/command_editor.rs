use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use crate::common::{make_fifo, spawn_fifo_writer};
use crate::fixtures::{
    PtyRunConfig, TASKS_BIN, init_tasks_repo, init_tasks_repo_with, invoke_cli, invoke_cli_stdin,
    isolated_cmd, run_git, run_tasks_pty_combined, run_tasks_ui_pty, tasks_cmd, wait_until,
    write_executable,
};
use tempfile::TempDir;

const GIT_IDENTITY_VARS: &[&str] = &[
    "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL",
    "GIT_COMMITTER_NAME",
    "GIT_COMMITTER_EMAIL",
    "EMAIL",
];

fn setup_repo() -> (TempDir, PathBuf, PathBuf) {
    let tmp = TempDir::new().unwrap();
    let (root, home) = init_tasks_repo(&tmp, "EXAMPLE");
    (tmp, root, home)
}

fn setup_repo_with_target() -> (TempDir, PathBuf, PathBuf, PathBuf) {
    let (tmp, root, home) = setup_repo();
    let (code, out, err) = invoke_cli(&root, &home, &["create", "Target", "--body", "Orig"]);
    assert_eq!(code, 0, "{err}");
    (tmp, root, home, PathBuf::from(out.trim()))
}

fn write_sentinel_editor(home: &Path) -> (PathBuf, PathBuf) {
    let marker = home.join("editor-ran");
    let sentinel_editor = home.join("sentinel.sh");
    write_executable(
        &sentinel_editor,
        r#"#!/bin/sh
echo ran > "$TEST_MARKER"
"#,
    );
    (sentinel_editor, marker)
}

#[test]
fn empty_body_and_body_file_rejected_across_commands() {
    let (_tmp, root, home) = setup_repo();

    // Seed task 1 so comment/close/edit have a target.
    let (code, _, err) = invoke_cli(&root, &home, &["create", "Seed", "--body", "Initial"]);
    assert_eq!(code, 0, "{err}");

    let empty_file = home.join("empty.txt");
    let ws_file = home.join("ws.txt");
    fs::write(&empty_file, "").unwrap();
    fs::write(&ws_file, "   \n\t  \r\n").unwrap();

    // Empty / whitespace-only --body, --body-file, and --body-file - rejected across
    // create, comment, close, and edit.
    for cmd_prefix in [
        vec!["create", "Empty body"],
        vec!["comment", "1"],
        vec!["close", "1"],
        vec!["edit", "1"],
    ] {
        for (extra, stdin_data) in [
            (vec!["--body", ""], None),
            (vec!["--body", "   \n\t "], None),
            (vec!["--body-file", empty_file.to_str().unwrap()], None),
            (vec!["--body-file", ws_file.to_str().unwrap()], None),
            (vec!["--body-file", "-"], Some(&b""[..])),
            (vec!["--body-file", "-"], Some(&b" \t\n "[..])),
        ] {
            let mut argv = cmd_prefix.clone();
            argv.extend(extra);
            let (code, out, err) = match stdin_data {
                Some(bytes) => invoke_cli_stdin(&root, &home, &argv, bytes),
                None => invoke_cli(&root, &home, &argv),
            };
            assert_eq!(code, 1, "argv={argv:?} out={out:?} err={err:?}");
            assert_eq!(err, "tasks: task text must not be empty\n", "argv={argv:?}");
            assert!(out.is_empty(), "argv={argv:?} out={out:?}");
        }
    }
}

#[test]
fn body_file_supports_fifo_and_process_substitution_across_commands() {
    let (_tmp, root, home) = setup_repo();

    // Named pipe (FIFO) passed via --body-file succeeds on create, comment, and close.
    let create_fifo = home.join("create-body.fifo");
    make_fifo(&create_fifo);
    let writer = spawn_fifo_writer(&create_fifo, b"Description delivered via FIFO\n");
    let (code, _, err) = invoke_cli(
        &root,
        &home,
        &[
            "create",
            "FIFO Task",
            "--body-file",
            create_fifo.to_str().unwrap(),
        ],
    );
    writer.finish().unwrap();
    assert_eq!(code, 0, "FIFO create --body-file failed: {err}");

    for (idx, op) in ["comment", "close"].iter().enumerate() {
        let fifo = home.join(format!("note-{idx}.fifo"));
        make_fifo(&fifo);
        let writer = spawn_fifo_writer(&fifo, format!("FIFO {op} note\n"));
        let (code, _, err) = invoke_cli(
            &root,
            &home,
            &[op, "1", "--body-file", fifo.to_str().unwrap()],
        );
        writer.finish().unwrap();
        assert_eq!(code, 0, "fifo {op} failed: {err}");
    }
    let (code, shown, show_err) = invoke_cli(&root, &home, &["show", "1", "--raw"]);
    assert_eq!(code, 0, "{show_err}");
    assert!(shown.contains("Description delivered via FIFO"), "{shown}");
    assert!(shown.contains("FIFO comment note"), "{shown}");
    assert!(shown.contains("FIFO close note"), "{shown}");
    assert!(shown.contains("Status: closed"), "{shown}");

    // Shell process substitution <(cmd) succeeds for both create and comment.
    let ps_create = isolated_cmd("bash", &root, &home)
        .args([
            "-c",
            r#""$1" create "Proc Sub Task" --body-file <(printf 'From process substitution\n')"#,
            "bash",
            TASKS_BIN,
        ])
        .output()
        .expect("run bash process substitution for create");
    assert_eq!(
        ps_create.status.code(),
        Some(0),
        "process substitution create --body-file failed: {}",
        String::from_utf8_lossy(&ps_create.stderr)
    );
    let ps_comment = isolated_cmd("bash", &root, &home)
        .args([
            "-c",
            r#""$1" comment 2 --body-file <(printf 'From proc sub\n')"#,
            "bash",
            TASKS_BIN,
        ])
        .output()
        .expect("run bash process substitution for comment");
    assert_eq!(
        ps_comment.status.code(),
        Some(0),
        "process substitution comment --body-file failed: {}",
        String::from_utf8_lossy(&ps_comment.stderr)
    );
    let (code, shown2, show2_err) = invoke_cli(&root, &home, &["show", "2", "--raw"]);
    assert_eq!(code, 0, "{show2_err}");
    assert!(shown2.contains("From process substitution"), "{shown2}");
    assert!(shown2.contains("From proc sub"), "{shown2}");
}

#[test]
fn body_file_rejects_directory_and_enforces_8_mib_limit() {
    let (_tmp, root, home) = setup_repo();
    let (code, _, err) = invoke_cli(&root, &home, &["create", "Seed", "--body", "Initial"]);
    assert_eq!(code, 0, "{err}");

    // Directory passed to --body-file is rejected.
    let body_dir = home.join("body-dir");
    fs::create_dir(&body_dir).unwrap();
    let (code, _, dir_err) = invoke_cli(
        &root,
        &home,
        &[
            "create",
            "Dir Task",
            "--body-file",
            body_dir.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 1);
    assert!(
        dir_err.to_ascii_lowercase().contains("is a directory"),
        "expected directory error, got: {dir_err}"
    );

    // --body-file exceeding 8 MiB is rejected with the byte limit.
    let huge_body = home.join("huge-body.txt");
    let oversized = vec![b'a'; (8 << 20) + 1];
    fs::write(&huge_body, &oversized).unwrap();
    let (code, _, huge_err) = invoke_cli(
        &root,
        &home,
        &[
            "create",
            "Huge Task",
            "--body-file",
            huge_body.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 1);
    assert!(
        huge_err.contains("file exceeds maximum size of 8388608 bytes"),
        "expected 8 MiB limit error, got: {huge_err}"
    );

    // --body-file - (stdin) exceeding 8 MiB is rejected with the same byte limit,
    // both via CliContext stdin (create and comment) and via the tasks binary's
    // real stdin stream.
    let (code, _, stdin_err) = invoke_cli_stdin(
        &root,
        &home,
        &["create", "Huge Stdin Task", "--body-file", "-"],
        &oversized,
    );
    assert_eq!(code, 1);
    assert!(
        stdin_err.contains("file exceeds maximum size of 8388608 bytes"),
        "expected 8 MiB limit error on stdin, got: {stdin_err}"
    );

    let (code, _, comment_stdin_err) = invoke_cli_stdin(
        &root,
        &home,
        &["comment", "1", "--body-file", "-"],
        &oversized,
    );
    assert_eq!(code, 1);
    assert!(
        comment_stdin_err.contains("file exceeds maximum size of 8388608 bytes"),
        "expected 8 MiB limit error on comment stdin, got: {comment_stdin_err}"
    );

    let bin_out = tasks_cmd(&root, &home)
        .args(["create", "Huge Stdin Binary Task", "--body-file", "-"])
        .stdin(std::process::Stdio::from(
            fs::File::open(&huge_body).unwrap(),
        ))
        .output()
        .expect("run tasks with oversized stdin");
    assert_eq!(bin_out.status.code(), Some(1));
    let bin_err = String::from_utf8_lossy(&bin_out.stderr);
    assert!(
        bin_err.contains("file exceeds maximum size of 8388608 bytes"),
        "expected 8 MiB limit error from binary stdin, got: {bin_err}"
    );

    // --body-file - (stdin) at exactly 8 MiB succeeds.
    let exact_limit = vec![b'b'; 8 << 20];
    let (code, _, exact_err) = invoke_cli_stdin(
        &root,
        &home,
        &["create", "Exact Limit Stdin Task", "--body-file", "-"],
        &exact_limit,
    );
    assert_eq!(code, 0, "exact 8 MiB stdin failed: {exact_err}");
}

#[test]
fn interactive_editor_stdout_to_stderr_and_state_dir_draft_paths() {
    let (_tmp, root, home) = setup_repo();
    let state_dir = root.join(".git/tasks");
    let record_file = home.join("editor-record.txt");
    let editor = home.join("editor.sh");
    write_executable(
        &editor,
        r#"#!/bin/sh
draft="$1"
tty_state="notty"
if [ -t 1 ]; then
    tty_state="tty"
fi
printf 'draft=%s\nstdout_tty=%s\n' "$draft" "$tty_state" > "$TEST_RECORD"
printf 'EDITOR_TUI_OUTPUT\n'
printf '%s' "$TEST_NEW_CONTENT" > "$draft"
"#,
    );

    // 1. create
    let (code, stdout, stderr) = run_tasks_ui_pty(
        &root,
        &home,
        &["create", "Interactive task"],
        PtyRunConfig::interactive(&[
            ("VISUAL", editor.to_str().unwrap()),
            ("TEST_RECORD", record_file.to_str().unwrap()),
            ("TEST_NEW_CONTENT", "Created body via editor\n"),
        ]),
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        !stdout.contains("EDITOR_TUI_OUTPUT"),
        "piped stdout captured editor output: {stdout:?}"
    );
    assert!(
        stderr.contains("EDITOR_TUI_OUTPUT"),
        "stderr missing editor output: {stderr:?}"
    );
    let created_path = stdout.trim().to_string();
    assert!(
        created_path.ends_with("EXAMPLE-1 Interactive task.md"),
        "stdout={stdout:?}"
    );
    let rec = fs::read_to_string(&record_file).unwrap();
    let draft_line = rec.lines().find(|l| l.starts_with("draft=")).unwrap();
    let draft_path = Path::new(draft_line.strip_prefix("draft=").unwrap());
    assert!(rec.contains("stdout_tty=tty"), "rec={rec}");
    assert!(
        draft_path.starts_with(&state_dir),
        "draft not in state_dir ({}): {}",
        state_dir.display(),
        draft_path.display()
    );
    assert_eq!(draft_path.file_name().unwrap(), "body.md");
    assert!(
        draft_path
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("task-")
    );
    assert!(!draft_path.exists(), "draft should be removed after commit");
    assert!(
        !draft_path.parent().unwrap().exists(),
        "draft dir should be removed after commit"
    );

    // 2. edit
    let orig_content = fs::read_to_string(&created_path).unwrap();
    let edited_content = orig_content.replace("Created body via editor", "Edited body via editor");
    let (code, stdout, stderr) = run_tasks_ui_pty(
        &root,
        &home,
        &["edit", "1"],
        PtyRunConfig::interactive(&[
            ("VISUAL", editor.to_str().unwrap()),
            ("TEST_RECORD", record_file.to_str().unwrap()),
            ("TEST_NEW_CONTENT", &edited_content),
        ]),
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(!stdout.contains("EDITOR_TUI_OUTPUT"), "stdout={stdout:?}");
    assert!(stderr.contains("EDITOR_TUI_OUTPUT"), "stderr={stderr:?}");
    assert_eq!(stdout.trim(), created_path);
    let rec = fs::read_to_string(&record_file).unwrap();
    let draft_path = Path::new(
        rec.lines()
            .find(|l| l.starts_with("draft="))
            .unwrap()
            .strip_prefix("draft=")
            .unwrap(),
    );
    assert!(
        draft_path.starts_with(&state_dir),
        "{}",
        draft_path.display()
    );
    assert_eq!(
        draft_path.file_name().unwrap(),
        "EXAMPLE-1 Interactive task.md"
    );
    assert!(
        draft_path
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("edit-")
    );
    assert!(!draft_path.parent().unwrap().exists());

    // 3. comment & 4. close
    for (op, body) in [("comment", "Editor comment\n"), ("close", "Editor close\n")] {
        let (code, stdout, stderr) = run_tasks_ui_pty(
            &root,
            &home,
            &[op, "1"],
            PtyRunConfig::interactive(&[
                ("VISUAL", editor.to_str().unwrap()),
                ("TEST_RECORD", record_file.to_str().unwrap()),
                ("TEST_NEW_CONTENT", body),
            ]),
        );
        assert_eq!(code, 0, "{op} stderr: {stderr}");
        assert!(
            !stdout.contains("EDITOR_TUI_OUTPUT"),
            "{op} stdout={stdout:?}"
        );
        assert!(
            stderr.contains("EDITOR_TUI_OUTPUT"),
            "{op} stderr={stderr:?}"
        );
        assert_eq!(stdout.trim(), created_path);
        let rec = fs::read_to_string(&record_file).unwrap();
        let draft_path = Path::new(
            rec.lines()
                .find(|l| l.starts_with("draft="))
                .unwrap()
                .strip_prefix("draft=")
                .unwrap(),
        );
        assert!(draft_path.starts_with(&state_dir));
        assert_eq!(draft_path.file_name().unwrap(), "body.md");
        assert!(!draft_path.parent().unwrap().exists());
    }
}

#[test]
fn invalid_visual_quoting_fails_before_editor_prompt() {
    let (_tmp, root, home, _task_path) = setup_repo_with_target();

    for args in [
        vec!["create", "Quoted"],
        vec!["comment", "1"],
        vec!["close", "1"],
        vec!["edit", "1"],
    ] {
        let (code, stdout, stderr) = run_tasks_ui_pty(
            &root,
            &home,
            &args,
            PtyRunConfig::interactive(&[("VISUAL", "'unterminated")]),
        );
        assert_eq!(code, 1, "args={args:?} stderr={stderr:?}");
        assert!(stdout.is_empty());
        assert!(
            stderr.contains("unterminated quote"),
            "args={args:?} stderr={stderr:?}"
        );
        assert!(
            !stderr.contains("Write the") && !stderr.contains("Save and quit"),
            "prompt printed before validating $VISUAL: args={args:?} stderr={stderr:?}"
        );
    }
}

#[test]
fn missing_git_identity_fails_before_launching_editor() {
    let (_tmp, root, home, _task_path) = setup_repo_with_target();
    let (sentinel_editor, marker) = write_sentinel_editor(&home);

    run_git(&root, &["config", "--unset-all", "user.name"]);
    run_git(&root, &["config", "--unset-all", "user.email"]);
    for args in [
        vec!["create", "No identity"],
        vec!["comment", "1"],
        vec!["close", "1"],
        vec!["edit", "1"],
    ] {
        let (code, _, stderr) = run_tasks_ui_pty(
            &root,
            &home,
            &args,
            PtyRunConfig::interactive(&[
                ("VISUAL", sentinel_editor.to_str().unwrap()),
                ("TEST_MARKER", marker.to_str().unwrap()),
            ])
            .with_remove_env(GIT_IDENTITY_VARS),
        );
        assert_eq!(code, 1, "missing identity args={args:?} stderr={stderr:?}");
        assert!(
            !marker.exists(),
            "editor ran despite missing identity for {args:?}"
        );
    }
}

#[test]
fn dirty_task_file_fails_before_launching_editor() {
    let (_tmp, root, home, task_path) = setup_repo_with_target();
    let (sentinel_editor, marker) = write_sentinel_editor(&home);

    let orig_bytes = fs::read(&task_path).unwrap();
    fs::write(
        &task_path,
        format!("{}dirty line\n", String::from_utf8_lossy(&orig_bytes)),
    )
    .unwrap();
    for args in [vec!["comment", "1"], vec!["close", "1"], vec!["edit", "1"]] {
        let (code, _, stderr) = run_tasks_ui_pty(
            &root,
            &home,
            &args,
            PtyRunConfig::interactive(&[
                ("VISUAL", sentinel_editor.to_str().unwrap()),
                ("TEST_MARKER", marker.to_str().unwrap()),
            ]),
        );
        assert_eq!(code, 1, "dirty preflight args={args:?} stderr={stderr:?}");
        assert!(
            !marker.exists(),
            "editor ran despite dirty task file for {args:?}"
        );
    }
}

#[test]
fn ongoing_git_operation_in_tasks_worktree_fails_before_launching_create_editor() {
    let (_tmp, root, home, _task_path) = setup_repo_with_target();
    let (sentinel_editor, marker) = write_sentinel_editor(&home);

    let tasks_git_dir = root.join(".git/worktrees/tasks");
    fs::write(
        tasks_git_dir.join("MERGE_HEAD"),
        "0000000000000000000000000000000000000000\n",
    )
    .unwrap();
    let (code, _, stderr) = run_tasks_ui_pty(
        &root,
        &home,
        &["create", "During merge"],
        PtyRunConfig::interactive(&[
            ("VISUAL", sentinel_editor.to_str().unwrap()),
            ("TEST_MARKER", marker.to_str().unwrap()),
        ]),
    );
    fs::remove_file(tasks_git_dir.join("MERGE_HEAD")).unwrap();
    assert_eq!(code, 1, "create mid-op stderr={stderr:?}");
    assert!(!marker.exists(), "editor ran despite mid-op tasks worktree");
}

#[test]
fn editor_spawn_failure_cleans_up_drafts_without_retaining() {
    let (_tmp, root, home, _task_path) = setup_repo_with_target();
    let state_dir = root.join(".git/tasks");

    for (args, expected_prefix) in [
        (
            vec!["create", "Spawn fail"],
            "task creation cancelled: editor failed (",
        ),
        (
            vec!["comment", "1"],
            "task comment cancelled: editor failed (",
        ),
        (vec!["close", "1"], "task close cancelled: editor failed ("),
        (vec!["edit", "1"], "editor failed ("),
    ] {
        let (code, _, stderr) = run_tasks_ui_pty(
            &root,
            &home,
            &args,
            PtyRunConfig::interactive(&[("VISUAL", "/nonexistent/tasks-test-editor")]),
        );
        assert_eq!(code, 1, "spawn fail args={args:?} stderr={stderr:?}");
        assert!(
            stderr.contains(expected_prefix) && stderr.contains("task edit cancelled"),
            "args={args:?} stderr={stderr:?}"
        );
        assert!(
            !stderr.contains("draft retained at"),
            "spawn fail should not retain draft: args={args:?} stderr={stderr:?}"
        );
    }
    if state_dir.exists() {
        for entry in fs::read_dir(&state_dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(
                !name.starts_with("task-") && !name.starts_with("edit-"),
                "leftover draft dir after spawn failure: {name}"
            );
        }
    }
}

#[test]
fn nonzero_editor_exit_cleans_up_body_drafts_and_retains_edit_draft() {
    let (_tmp, root, home, _task_path) = setup_repo_with_target();
    let fail_editor = home.join("fail-editor.sh");
    write_executable(
        &fail_editor,
        "#!/bin/sh\nprintf 'partial' > \"$1\"\nexit 7\n",
    );

    for (args, op) in [
        (vec!["create", "Fail exit"], "task creation"),
        (vec!["comment", "1"], "task comment"),
        (vec!["close", "1"], "task close"),
    ] {
        let (code, _, stderr) = run_tasks_ui_pty(
            &root,
            &home,
            &args,
            PtyRunConfig::interactive(&[("VISUAL", fail_editor.to_str().unwrap())]),
        );
        assert_eq!(code, 1, "fail exit args={args:?}");
        assert!(
            stderr.contains(&format!(
                "{op} cancelled: editor failed (exit status 7); task edit cancelled"
            )),
            "args={args:?} stderr={stderr:?}"
        );
        assert!(!stderr.contains("draft retained at"), "stderr={stderr:?}");
    }
    let (code, _, stderr) = run_tasks_ui_pty(
        &root,
        &home,
        &["edit", "1"],
        PtyRunConfig::interactive(&[("VISUAL", fail_editor.to_str().unwrap())]),
    );
    assert_eq!(code, 1);
    assert!(
        stderr.contains("editor failed (exit status 7); task edit cancelled"),
        "stderr={stderr:?}"
    );
    assert!(
        stderr.contains("Task edit was not completed; draft retained at "),
        "stderr={stderr:?}"
    );
}

#[test]
fn draft_retention_on_post_editor_failures() {
    let (_tmp, root, home) = setup_repo();
    let home = home.as_path();
    let (code, out, err) = invoke_cli(&root, home, &["create", "Retain target", "--body", "Orig"]);
    assert_eq!(code, 0, "{err}");
    let task_path = PathBuf::from(out.trim());

    // 1. Invalid UTF-8 in create draft retains draft.
    let bad_utf8_editor = home.join("bad-utf8.sh");
    write_executable(
        &bad_utf8_editor,
        "#!/bin/sh\nprintf '\\377\\376' > \"$1\"\n",
    );
    let (code, _, stderr) = run_tasks_ui_pty(
        &root,
        home,
        &["create", "Bad UTF8"],
        PtyRunConfig::interactive(&[("VISUAL", bad_utf8_editor.to_str().unwrap())]),
    );
    assert_eq!(code, 1);
    assert!(
        stderr.contains("editor body must be UTF-8"),
        "stderr={stderr:?}"
    );
    let retained_line = stderr
        .lines()
        .find(|l| l.contains("Task creation was not completed; draft retained at "))
        .expect("missing draft retained notice");
    let retained_path = Path::new(
        retained_line
            .split("draft retained at ")
            .nth(1)
            .unwrap()
            .trim(),
    );
    assert!(
        retained_path.exists(),
        "retained draft missing: {}",
        retained_path.display()
    );

    // 2. Invalid heading in edit retains draft.
    let bad_heading_editor = home.join("bad-heading.sh");
    write_executable(
        &bad_heading_editor,
        "#!/bin/sh\nprintf '# EXAMPLE-99: Wrong\\n\\nStatus: open\\n' > \"$1\"\n",
    );
    let (code, _, stderr) = run_tasks_ui_pty(
        &root,
        home,
        &["edit", "1"],
        PtyRunConfig::interactive(&[("VISUAL", bad_heading_editor.to_str().unwrap())]),
    );
    assert_eq!(code, 1);
    assert!(
        stderr.contains("expected '# EXAMPLE-1: <title>' heading"),
        "stderr={stderr:?}"
    );
    let retained_line = stderr
        .lines()
        .find(|l| l.contains("Task edit was not completed; draft retained at "))
        .expect("missing draft retained notice");
    let retained_path = Path::new(
        retained_line
            .split("draft retained at ")
            .nth(1)
            .unwrap()
            .trim(),
    );
    assert!(retained_path.exists());

    // 3. Concurrent edit while edit editor is open fails and retains draft.
    let concurrent_editor = home.join("concurrent-edit.sh");
    write_executable(
        &concurrent_editor,
        &format!(
            r#"#!/bin/sh
"{bin}" comment 1 --body "Concurrent note during edit" >/dev/null
printf '# EXAMPLE-1: Retain target\n\nStatus: open\n\n## Description\n\nMy local edit\n' > "$1"
"#,
            bin = TASKS_BIN
        ),
    );
    let (code, _, stderr) = run_tasks_ui_pty(
        &root,
        home,
        &["edit", "1"],
        PtyRunConfig::interactive(&[("VISUAL", concurrent_editor.to_str().unwrap())]),
    );
    assert_eq!(code, 1);
    assert!(
        stderr.contains("task changed while the editor was open; reconcile the draft and retry"),
        "stderr={stderr:?}"
    );
    let retained_line = stderr
        .lines()
        .find(|l| l.contains("Task edit was not completed; draft retained at "))
        .expect("missing draft retained notice");
    let retained_path = Path::new(
        retained_line
            .split("draft retained at ")
            .nth(1)
            .unwrap()
            .trim(),
    );
    assert!(
        fs::read_to_string(retained_path)
            .unwrap()
            .contains("My local edit")
    );
    assert!(
        fs::read_to_string(&task_path)
            .unwrap()
            .contains("Concurrent note during edit")
    );

    // 4. Signing failure introduced while create editor is open retains draft.
    let break_signing_editor = home.join("break-signing.sh");
    write_executable(
        &break_signing_editor,
        r#"#!/bin/sh
git config commit.gpgsign true
git config gpg.format ssh
git config user.signingkey /nonexistent/signing-key.pub
printf 'Body whose commit will fail signing\n' > "$1"
"#,
    );
    let (code, _, stderr) = run_tasks_ui_pty(
        &root,
        home,
        &["create", "Signing fails"],
        PtyRunConfig::interactive(&[("VISUAL", break_signing_editor.to_str().unwrap())]),
    );
    assert_eq!(code, 1, "expected signing failure");
    let retained_line = stderr
        .lines()
        .find(|l| l.contains("Task creation was not completed; draft retained at "))
        .unwrap_or_else(|| panic!("expected draft retained notice, got: {stderr:?}"));
    let retained_path = Path::new(
        retained_line
            .split("draft retained at ")
            .nth(1)
            .unwrap()
            .trim(),
    );
    assert_eq!(
        fs::read_to_string(retained_path).unwrap(),
        "Body whose commit will fail signing\n"
    );
}

#[test]
fn comment_close_and_edit_task_lock_scoping() {
    let (_tmp, root, home) = setup_repo();
    let home = home.as_path();
    let state_dir = root.join(".git/tasks");

    let (code, _, err) = invoke_cli(&root, home, &["create", "Lock test", "--body", "Orig"]);
    assert_eq!(code, 0, "{err}");

    let comment_editor = home.join("comment-concurrent.sh");
    write_executable(
        &comment_editor,
        &format!(
            r#"#!/bin/sh
"{bin}" comment 1 --body "Concurrent during comment editor" >/dev/null
printf 'Interactive comment body\n' > "$1"
"#,
            bin = TASKS_BIN
        ),
    );

    // While task lock is held:
    // - `comment` (both non-interactive and interactive) MUST succeed!
    // - `close` MUST fail BEFORE launching editor!
    // - `edit` body-only MUST succeed, while rename / Topic: change MUST fail!
    let _lock = tasks::cli::workflow::acquire_task_lock(
        &state_dir,
        "EXAMPLE",
        1,
        &tasks::cli::workflow::PathFormatter::default(),
    )
    .unwrap();

    let (code, _, err) = invoke_cli(&root, home, &["comment", "1", "--body", "While locked"]);
    assert_eq!(code, 0, "comment should ignore task lock: {err}");

    let (code, _, stderr) = run_tasks_ui_pty(
        &root,
        home,
        &["comment", "1"],
        PtyRunConfig::interactive(&[("VISUAL", comment_editor.to_str().unwrap())]),
    );
    assert_eq!(code, 0, "interactive comment while locked failed: {stderr}");
    let (code, shown, _) = invoke_cli(&root, home, &["show", "1", "--raw"]);
    assert_eq!(code, 0);
    assert!(shown.contains("While locked"), "{shown}");
    assert!(
        shown.contains("Concurrent during comment editor"),
        "{shown}"
    );
    assert!(shown.contains("Interactive comment body"), "{shown}");

    let marker = home.join("close-editor-ran");
    let marker_editor = home.join("close-marker.sh");
    write_executable(&marker_editor, "#!/bin/sh\necho ran > \"$TEST_MARKER\"\n");
    let (code, _, stderr) = run_tasks_ui_pty(
        &root,
        home,
        &["close", "1"],
        PtyRunConfig::interactive(&[
            ("VISUAL", marker_editor.to_str().unwrap()),
            ("TEST_MARKER", marker.to_str().unwrap()),
        ]),
    );
    assert_eq!(code, 1, "close should fail when locked");
    assert!(
        stderr.contains("already has a running agent"),
        "stderr={stderr:?}"
    );
    assert!(
        !marker.exists(),
        "close launched editor while lock was held"
    );

    // Non-interactive body-only edit succeeds while locked; rename fails!
    let (code, _, err) = invoke_cli(
        &root,
        home,
        &["edit", "1", "--body", "Updated while locked"],
    );
    assert_eq!(code, 0, "body-only edit should succeed while locked: {err}");
    let (code, _, err) = invoke_cli(
        &root,
        home,
        &["edit", "1", "--title", "Renamed while locked"],
    );
    assert_eq!(code, 1);
    assert!(err.contains("already has a running agent"), "err={err:?}");

    // Interactive edit: body-only succeeds while locked; Topic: change fails & retains draft!
    let body_only_editor = home.join("edit-body-only.sh");
    write_executable(
        &body_only_editor,
        r#"#!/bin/sh
sed 's/Updated while locked/Interactive body while locked/' "$1" > "$1.tmp" && mv "$1.tmp" "$1"
"#,
    );
    let (code, _, stderr) = run_tasks_ui_pty(
        &root,
        home,
        &["edit", "1"],
        PtyRunConfig::interactive(&[("VISUAL", body_only_editor.to_str().unwrap())]),
    );
    assert_eq!(
        code, 0,
        "interactive body-only edit while locked failed: {stderr}"
    );

    let topic_change_editor = home.join("edit-topic-change.sh");
    write_executable(
        &topic_change_editor,
        r#"#!/bin/sh
awk '{ print; if ($0 == "Status: open") print "Topic: feat/locked" }' "$1" > "$1.tmp" && mv "$1.tmp" "$1"
"#,
    );
    let (code, _, stderr) = run_tasks_ui_pty(
        &root,
        home,
        &["edit", "1"],
        PtyRunConfig::interactive(&[("VISUAL", topic_change_editor.to_str().unwrap())]),
    );
    assert_eq!(code, 1, "topic change should require task lock");
    assert!(
        stderr.contains("already has a running agent"),
        "stderr={stderr:?}"
    );
    assert!(
        stderr.contains("Task edit was not completed; draft retained at "),
        "stderr={stderr:?}"
    );
}

#[test]
fn close_editor_releases_lock_during_edit_and_preserves_concurrent_comment() {
    let (_tmp, root, home) = setup_repo();
    let home = home.as_path();
    let state_dir = root.join(".git/tasks");

    let (code, _, err) = invoke_cli(
        &root,
        home,
        &["create", "Close lock test", "--body", "Orig"],
    );
    assert_eq!(code, 0, "{err}");

    // (a) Does NOT hold the task lock while the editor is open; if another holder
    //     acquires it before the editor exits, `close` fails post-editor and retains draft.
    let close_ready = home.join("close-ready");
    let close_proceed = home.join("close-proceed");
    let close_wait_editor = home.join("close-wait.sh");
    write_executable(
        &close_wait_editor,
        r#"#!/bin/sh
printf 'Close note while lock grabbed\n' > "$1"
printf 'ready\n' > "$TEST_READY"
i=0
while [ ! -f "$TEST_PROCEED" ] && [ "$i" -lt 200 ]; do
    sleep 0.02
    i=$((i + 1))
done
"#,
    );
    let root_bg = root.clone();
    let home_bg = home.to_path_buf();
    let editor_bg = close_wait_editor.clone();
    let ready_bg = close_ready.clone();
    let proceed_bg = close_proceed.clone();
    let close_handle = thread::spawn(move || {
        run_tasks_ui_pty(
            &root_bg,
            &home_bg,
            &["close", "1"],
            PtyRunConfig::interactive(&[
                ("VISUAL", editor_bg.to_str().unwrap()),
                ("TEST_READY", ready_bg.to_str().unwrap()),
                ("TEST_PROCEED", proceed_bg.to_str().unwrap()),
            ]),
        )
    });
    wait_until(Duration::from_secs(5), "close editor to open", || {
        close_ready.exists()
    });
    // Acquire the task lock while `close`'s editor is open — proves `close` does
    // NOT hold the lock across the editor session!
    let mid_lock = tasks::cli::workflow::acquire_task_lock(
        &state_dir,
        "EXAMPLE",
        1,
        &tasks::cli::workflow::PathFormatter::default(),
    )
    .expect("close must not hold task lock across editor");
    fs::write(&close_proceed, "go\n").unwrap();
    let (code, _, stderr) = close_handle.join().unwrap();
    drop(mid_lock);
    assert_eq!(code, 1, "close should fail post-editor when lock is held");
    assert!(
        stderr.contains("already has a running agent"),
        "stderr={stderr:?}"
    );
    assert!(
        stderr.contains("Task close was not completed; draft retained at "),
        "stderr={stderr:?}"
    );

    // (b) Concurrent comment during close editor is preserved on re-read!
    let close_concurrent_editor = home.join("close-concurrent.sh");
    write_executable(
        &close_concurrent_editor,
        &format!(
            r#"#!/bin/sh
"{bin}" comment 1 --body "Concurrent during close editor" >/dev/null
printf 'Closing note from editor\n' > "$1"
"#,
            bin = TASKS_BIN
        ),
    );
    let (code, _, stderr) = run_tasks_ui_pty(
        &root,
        home,
        &["close", "1"],
        PtyRunConfig::interactive(&[("VISUAL", close_concurrent_editor.to_str().unwrap())]),
    );
    assert_eq!(code, 0, "close failed: {stderr}");
    let (code, shown, _) = invoke_cli(&root, home, &["show", "1", "--raw"]);
    assert_eq!(code, 0);
    assert!(shown.contains("Status: closed"), "{shown}");
    assert!(shown.contains("Concurrent during close editor"), "{shown}");
    assert!(shown.contains("Closing note from editor"), "{shown}");
}

#[test]
fn archived_rejection_and_conflict_marker_revalidation() {
    let (_tmp, root, home) = setup_repo();
    let home = home.as_path();

    let (code, _, err) = invoke_cli(&root, home, &["create", "Archive target", "--body", "Orig"]);
    assert_eq!(code, 0, "{err}");
    let art = home.join("evidence.txt");
    fs::write(&art, "data\n").unwrap();
    let (code, _, err) = invoke_cli(&root, home, &["store", "1", art.to_str().unwrap()]);
    assert_eq!(code, 0, "{err}");

    let (code, _, err) = invoke_cli(&root, home, &["archive", "1"]);
    assert_eq!(code, 0, "{err}");

    let want_archived = "EXAMPLE-1 is archived; run 'tasks unarchive EXAMPLE-1' first";
    let art2 = home.join("evidence2.txt");
    fs::write(&art2, "more\n").unwrap();

    // Non-interactive mutating commands reject archived task.
    for args in [
        vec!["edit", "1", "--title", "Nope"],
        vec!["edit", "1", "--body", "Nope"],
        vec!["comment", "1", "--body", "Nope"],
        vec!["close", "1", "--body", "Nope"],
        vec!["store", "1", art2.to_str().unwrap()],
    ] {
        let (code, _, err) = invoke_cli(&root, home, &args);
        assert_eq!(code, 1, "args={args:?} err={err:?}");
        assert!(err.contains(want_archived), "args={args:?} err={err:?}");
    }

    // Interactive edit/comment/close reject archived task BEFORE launching editor.
    let marker = home.join("archived-editor-ran");
    let editor = home.join("archived-editor.sh");
    write_executable(&editor, "#!/bin/sh\necho ran > \"$TEST_MARKER\"\n");
    for args in [vec!["edit", "1"], vec!["comment", "1"], vec!["close", "1"]] {
        let (code, _, stderr) = run_tasks_ui_pty(
            &root,
            home,
            &args,
            PtyRunConfig::interactive(&[
                ("VISUAL", editor.to_str().unwrap()),
                ("TEST_MARKER", marker.to_str().unwrap()),
            ]),
        );
        assert_eq!(code, 1, "interactive archived args={args:?}");
        assert!(
            stderr.contains(want_archived),
            "args={args:?} stderr={stderr:?}"
        );
        assert!(!marker.exists(), "editor ran on archived task for {args:?}");
    }

    // Read-only `store 1` STILL works on archived tasks!
    let (code, out, err) = invoke_cli(&root, home, &["store", "1"]);
    assert_eq!(code, 0, "read-only store on archived task failed: {err}");
    assert_eq!(out, "tasks/storage/EXAMPLE-1/evidence.txt\n");

    // Unarchive and test conflict-marker re-validation in comment and close.
    let (code, _, err) = invoke_cli(&root, home, &["unarchive", "1"]);
    assert_eq!(code, 0, "{err}");

    let unfenced = "Before\n<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> incoming\nAfter";
    let fenced = "Example:\n```diff\n<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> incoming\n```";

    for op in ["comment", "close"] {
        let (code, _, err) = invoke_cli(&root, home, &[op, "1", "--body", unfenced]);
        assert_eq!(code, 1, "{op} should reject unfenced conflict markers");
        assert!(
            err.contains("unresolved merge conflict markers"),
            "{op} err={err:?}"
        );
    }

    // Interactive comment with unfenced conflict markers rejects and retains draft.
    let conflict_editor = home.join("conflict-editor.sh");
    write_executable(
        &conflict_editor,
        "#!/bin/sh\nprintf '<<<<<<< HEAD\\nours\\n=======\\ntheirs\\n>>>>>>> incoming\\n' > \"$1\"\n",
    );
    let (code, _, stderr) = run_tasks_ui_pty(
        &root,
        home,
        &["comment", "1"],
        PtyRunConfig::interactive(&[("VISUAL", conflict_editor.to_str().unwrap())]),
    );
    assert_eq!(code, 1);
    assert!(
        stderr.contains("unresolved merge conflict markers"),
        "stderr={stderr:?}"
    );
    assert!(
        stderr.contains("Task comment was not completed; draft retained at "),
        "stderr={stderr:?}"
    );

    // Fenced conflict markers succeed in comment and close.
    for op in ["comment", "close"] {
        let (code, _, err) = invoke_cli(&root, home, &[op, "1", "--body", fenced]);
        assert_eq!(code, 0, "{op} should allow fenced conflict markers: {err}");
    }
    let (code, _, err) = invoke_cli(&root, home, &["check"]);
    assert_eq!(code, 0, "tasks check failed after fenced markers: {err}");
}

#[test]
fn edit_self_heal_reserved_topic_and_noop_dirty_check() {
    let (_tmp, root, home) = setup_repo();
    let home = home.as_path();
    let tasks_dir = root.join("tasks");

    // 1. Self-heal heading/filename mismatch via non-interactive `--title` (both directions).
    let path1 = tasks_dir.join("EXAMPLE-1 Old name.md");
    fs::write(
        &path1,
        "# EXAMPLE-1: New/name\n\nStatus: open\n\n## Description\n\nBody.\n",
    )
    .unwrap();
    run_git(&tasks_dir, &["add", "EXAMPLE-1 Old name.md"]);
    run_git(&tasks_dir, &["commit", "-m", "seed mismatch 1"]);

    let (code, _, err) = invoke_cli(&root, home, &["check"]);
    assert_eq!(code, 1);
    assert!(err.contains("does not match filename"), "err={err:?}");

    let (code, out, err) = invoke_cli(&root, home, &["edit", "1", "--title", "New/name"]);
    assert_eq!(code, 0, "self-heal rename failed: {err}");
    assert!(
        out.trim().ends_with("EXAMPLE-1 New\u{2215}name.md"),
        "out={out:?}"
    );
    assert!(!path1.exists());

    // Self-heal in the other direction (fix heading to match filename).
    let path2 = tasks_dir.join("EXAMPLE-2 Keep filename.md");
    fs::write(
        &path2,
        "# EXAMPLE-2: Wrong heading\n\nStatus: open\n\n## Description\n\nBody.\n",
    )
    .unwrap();
    run_git(&tasks_dir, &["add", "EXAMPLE-2 Keep filename.md"]);
    run_git(&tasks_dir, &["commit", "-m", "seed mismatch 2"]);

    let (code, out, err) = invoke_cli(&root, home, &["edit", "2", "--title", "Keep filename"]);
    assert_eq!(code, 0, "self-heal heading failed: {err}");
    assert!(
        out.trim().ends_with("EXAMPLE-2 Keep filename.md"),
        "out={out:?}"
    );

    // 2. Self-heal via interactive `edit`.
    let path3 = tasks_dir.join("EXAMPLE-3 Stale filename.md");
    fs::write(
        &path3,
        "# EXAMPLE-3: Canonical/heading\n\nStatus: open\n\n## Description\n\nOriginal.\n",
    )
    .unwrap();
    run_git(&tasks_dir, &["add", "EXAMPLE-3 Stale filename.md"]);
    run_git(&tasks_dir, &["commit", "-m", "seed mismatch 3"]);

    let repair_editor = home.join("repair-editor.sh");
    write_executable(
        &repair_editor,
        r#"#!/bin/sh
sed 's/Original\./Repaired./' "$1" > "$1.tmp" && mv "$1.tmp" "$1"
"#,
    );
    let (code, out, stderr) = run_tasks_ui_pty(
        &root,
        home,
        &["edit", "3"],
        PtyRunConfig::interactive(&[("VISUAL", repair_editor.to_str().unwrap())]),
    );
    assert_eq!(code, 0, "interactive self-heal failed: {stderr}");
    assert!(
        out.trim()
            .ends_with("EXAMPLE-3 Canonical\u{2215}heading.md"),
        "out={out:?}"
    );
    assert!(!path3.exists());
    let (code, _, err) = invoke_cli(&root, home, &["check"]);
    assert_eq!(code, 0, "tasks check failed after self-heal: {err}");

    // 3. Reserved `Topic: task/...` (case-insensitive) rejected in both non-interactive and interactive edit.
    let path4 = tasks_dir.join("EXAMPLE-4 Bad topic.md");
    fs::write(
        &path4,
        "# EXAMPLE-4: Bad topic\n\nStatus: open\nTopic: TASK/reserved\n\n## Description\n\nBody.\n",
    )
    .unwrap();
    run_git(&tasks_dir, &["add", "EXAMPLE-4 Bad topic.md"]);
    run_git(&tasks_dir, &["commit", "-m", "seed reserved topic"]);

    let (code, _, err) = invoke_cli(&root, home, &["edit", "4", "--body", "New body"]);
    assert_eq!(code, 1);
    assert!(err.contains("reserved task/"), "err={err:?}");

    let reserved_topic_editor = home.join("reserved-topic.sh");
    write_executable(
        &reserved_topic_editor,
        r#"#!/bin/sh
awk '{ print; if ($0 == "Status: open") print "Topic: Task/Sneaky" }' "$1" > "$1.tmp" && mv "$1.tmp" "$1"
"#,
    );
    let (code, _, stderr) = run_tasks_ui_pty(
        &root,
        home,
        &["edit", "2"],
        PtyRunConfig::interactive(&[("VISUAL", reserved_topic_editor.to_str().unwrap())]),
    );
    assert_eq!(code, 1);
    assert!(stderr.contains("reserved task/"), "stderr={stderr:?}");
    assert!(
        stderr.contains("Task edit was not completed; draft retained at "),
        "stderr={stderr:?}"
    );

    // 4. No-op (`Unchanged`) edit checks dirty `tasks/` worktree before returning early.
    let orig2 = fs::read_to_string(&path2).unwrap();
    fs::write(&path2, format!("{orig2}\nmanual uncommitted change\n")).unwrap();
    let (code, _, err) = invoke_cli(&root, home, &["edit", "2", "--title", "Keep filename"]);
    assert_eq!(code, 1, "no-op edit should fail on dirty tasks worktree");
    assert!(
        err.contains("uncommitted changes"),
        "expected dirty worktree error, got: {err:?}"
    );
}

#[test]
fn tty_editor_banners_and_empty_cancel_messages() {
    let (_tmp, root, home) = setup_repo();
    let home = home.as_path();
    let (code, _, err) = invoke_cli(&root, home, &["create", "First", "--body", "Body"]);
    assert_eq!(code, 0, "{err}");

    let noop_editor = home.join("ed_noop.sh");
    write_executable(&noop_editor, "#!/bin/sh\nexit 0\n");
    let env = [("EDITOR", noop_editor.to_str().unwrap())];
    let cfg = || {
        PtyRunConfig::with_env(&env)
            .with_cols(100)
            .with_disable_onlcr(false)
    };

    let (code, out) = run_tasks_pty_combined(&root, home, &["create", "Cancelled"], cfg());
    assert_eq!(code, 1);
    assert!(
        out.contains("tasks: empty description; task creation cancelled"),
        "{out:?}"
    );

    let (code, out) = run_tasks_pty_combined(&root, home, &["edit", "1"], cfg());
    assert_eq!(code, 0);
    assert!(
        out.contains("\x1b[1mEditing\x1b[0m \x1b[4mEXAMPLE-1\x1b[0m \x1b[3mFirst\x1b[0m. Save and quit to commit; leave unchanged to cancel."),
        "{out:?}"
    );
    assert!(out.contains("Unchanged:"), "{out:?}");

    let (code, out) = run_tasks_pty_combined(&root, home, &["comment", "1"], cfg());
    assert_eq!(code, 1);
    assert!(
        out.contains("\x1b[4mEXAMPLE-1\x1b[0m: \x1b[3mFirst\x1b[0m")
            && out.contains("Write the comment, then save and quit. Leave it empty to cancel.")
            && out.contains("tasks: empty comment; task comment cancelled"),
        "{out:?}"
    );

    let (code, out) = run_tasks_pty_combined(&root, home, &["close", "1"], cfg());
    assert_eq!(code, 1);
    assert!(
        out.contains("Write the comment, then save and quit. Leave it empty to cancel.")
            && out.contains("tasks: empty comment; task close cancelled"),
        "{out:?}"
    );
}

#[test]
fn edit_in_editor_creates_0700_dir_and_0600_draft_and_cleans_up() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo_with(&tmp, "T", Some("main"), true);
    let record_file = home.join("editor-record.txt");
    let fake_editor = home.join("fake-editor.sh");
    write_executable(
        &fake_editor,
        &format!(
            r#"#!/bin/sh
draft="$1"
dir=$(dirname "$draft")
if stat -f '%Lp' "$dir" >/dev/null 2>&1; then
    printf 'dir=%s file=%s path=%s\n' "$(stat -f '%Lp' "$dir")" "$(stat -f '%Lp' "$draft")" "$draft" > "{rec}"
else
    printf 'dir=%s file=%s path=%s\n' "$(stat -c '%a' "$dir")" "$(stat -c '%a' "$draft")" "$draft" > "{rec}"
fi
printf 'Edited body from test\n' > "$draft"
"#,
            rec = record_file.display()
        ),
    );

    // Open a PTY so `tasks create` runs interactive `edit_in_editor`.
    let (code, output) = run_tasks_pty_combined(
        &repo_dir,
        &home,
        &["create", "Editor permissions check"],
        PtyRunConfig {
            disable_onlcr: false,
            term: None,
            extra_env: &[("VISUAL", fake_editor.to_str().unwrap())],
            remove_env: &[],
            ..PtyRunConfig::default()
        },
    );
    assert_eq!(code, 0, "tasks create failed: {output}");

    let recorded = fs::read_to_string(&record_file).unwrap();
    let trimmed = recorded.trim();
    assert!(
        trimmed.starts_with("dir=700 file=600 path="),
        "expected 0o700 dir and 0o600 draft, got: {trimmed}"
    );
    let draft_path = Path::new(trimmed.strip_prefix("dir=700 file=600 path=").unwrap());
    assert!(!draft_path.exists(), "draft file should be cleaned up");
    assert!(
        !draft_path.parent().unwrap().exists(),
        "private draft tempdir should be cleaned up"
    );
}
