use std::fs;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::{FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

use tempfile::TempDir;

const TASKS_BIN: &str = env!("CARGO_BIN_EXE_tasks");

fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.invalid")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.invalid")
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn setup_repo() -> (TempDir, PathBuf) {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir(&root).unwrap();
    run_git(&root, &["init", "-b", "main"]);
    fs::write(root.join("README.md"), "hello\n").unwrap();
    run_git(&root, &["add", "README.md"]);
    run_git(&root, &["commit", "-m", "initial"]);

    let d_env = tasks::discovery::DiscoveryEnv {
        home: Some(tmp.path().to_path_buf()),
        ..tasks::discovery::DiscoveryEnv::default()
    };
    let opened =
        tasks::discovery::open_fail_closed(&root, &d_env, &tasks::discovery::OpenHooks::default())
            .unwrap();
    let sig_env = tasks::transactions::SignatureEnv {
        author_name: Some("Tester".to_string()),
        author_email: Some("tester@example.invalid".to_string()),
        committer_name: Some("Tester".to_string()),
        committer_email: Some("tester@example.invalid".to_string()),
        fallback_unix_secs: 1_700_000_000,
        ..Default::default()
    };
    tasks::store::TaskStore::init(&opened, &d_env, "EXAMPLE", None, &sig_env, true).unwrap();
    drop(opened);
    (tmp, root)
}

fn run_tasks_piped(
    cwd: &Path,
    home: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
    stdin_bytes: Option<&[u8]>,
) -> (i32, String, String) {
    let mut cmd = Command::new(TASKS_BIN);
    cmd.current_dir(cwd)
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.invalid")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.invalid")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if stdin_bytes.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn tasks");
    if let Some(data) = stdin_bytes {
        child.stdin.take().unwrap().write_all(data).unwrap();
    }
    let out = child.wait_with_output().expect("wait tasks");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// Run `tasks` with stdin and stderr attached to a real PTY and stdout piped
/// (matching `path=$(tasks create|edit|close|comment ...)`).
fn run_tasks_ui_pty(
    cwd: &Path,
    home: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
    remove_identity: bool,
) -> (i32, String, String) {
    let mut master_raw: libc::c_int = -1;
    let mut slave_raw: libc::c_int = -1;
    let mut ws = libc::winsize {
        ws_row: 40,
        ws_col: 120,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master_raw,
                &mut slave_raw,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut ws,
            )
        },
        0
    );
    let mut master_file = fs::File::from(unsafe { OwnedFd::from_raw_fd(master_raw) });
    let slave_in = unsafe { OwnedFd::from_raw_fd(slave_raw) };
    let slave_err = slave_in.try_clone().unwrap();

    let mut cmd = Command::new(TASKS_BIN);
    cmd.current_dir(cwd)
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("VISUAL")
        .env_remove("EDITOR")
        .stdin(Stdio::from(slave_in))
        .stdout(Stdio::piped())
        .stderr(Stdio::from(slave_err))
        .args(args);
    if remove_identity {
        cmd.env_remove("GIT_AUTHOR_NAME")
            .env_remove("GIT_AUTHOR_EMAIL")
            .env_remove("GIT_COMMITTER_NAME")
            .env_remove("GIT_COMMITTER_EMAIL")
            .env_remove("EMAIL");
    } else {
        cmd.env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.invalid")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.invalid");
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }

    let mut child = cmd.spawn().expect("spawn tasks");
    drop(cmd);

    let mut stdout_pipe = child.stdout.take().unwrap();
    let stdout_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    });
    let stderr_thread = thread::spawn(move || {
        let mut out = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match master_file.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&chunk[..n]),
                Err(e) if e.raw_os_error() == Some(libc::EIO) => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => panic!("read pty master failed: {e}"),
            }
        }
        String::from_utf8_lossy(&out).replace("\r\n", "\n")
    });

    let status = child.wait().expect("wait tasks");
    let stdout = stdout_thread.join().unwrap();
    let stderr = stderr_thread.join().unwrap();
    (status.code().unwrap_or(-1), stdout, stderr)
}

/// Run `tasks` with stdout attached to a real PTY and stderr piped.
fn run_tasks_stdout_pty(
    cwd: &Path,
    home: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> (i32, String, String) {
    let mut master_raw: libc::c_int = -1;
    let mut slave_raw: libc::c_int = -1;
    let mut ws = libc::winsize {
        ws_row: 40,
        ws_col: 120,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master_raw,
                &mut slave_raw,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut ws,
            )
        },
        0
    );
    let mut master_file = fs::File::from(unsafe { OwnedFd::from_raw_fd(master_raw) });
    let slave_out = unsafe { OwnedFd::from_raw_fd(slave_raw) };

    let mut cmd = Command::new(TASKS_BIN);
    cmd.current_dir(cwd)
        .env("HOME", home)
        .env("TERM", "dumb")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.invalid")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.invalid")
        .stdin(Stdio::null())
        .stdout(Stdio::from(slave_out))
        .stderr(Stdio::piped())
        .args(args);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }

    let mut child = cmd.spawn().expect("spawn tasks");
    drop(cmd);

    let mut stderr_pipe = child.stderr.take().unwrap();
    let stderr_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    });
    let stdout_thread = thread::spawn(move || {
        let mut out = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match master_file.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&chunk[..n]),
                Err(e) if e.raw_os_error() == Some(libc::EIO) => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => panic!("read pty master failed: {e}"),
            }
        }
        String::from_utf8_lossy(&out).replace("\r\n", "\n")
    });

    let status = child.wait().expect("wait tasks");
    let stdout = stdout_thread.join().unwrap();
    let stderr = stderr_thread.join().unwrap();
    (status.code().unwrap_or(-1), stdout, stderr)
}

fn write_executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn test_empty_body_rejection_and_fifo_body_file_across_commands() {
    let (tmp, root) = setup_repo();
    let home = tmp.path();

    // Seed task 1 so comment/close/edit have a target.
    let (code, _, err) = run_tasks_piped(
        &root,
        home,
        &["create", "Seed", "--body", "Initial"],
        &[],
        None,
    );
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
            let (code, out, err) = run_tasks_piped(&root, home, &argv, &[], stdin_data);
            assert_eq!(code, 1, "argv={argv:?} out={out:?} err={err:?}");
            assert_eq!(err, "tasks: task text must not be empty\n", "argv={argv:?}");
            assert!(out.is_empty(), "argv={argv:?} out={out:?}");
        }
    }

    // FIFO --body-file succeeds on comment and close as well as create.
    for (idx, op) in ["comment", "close"].iter().enumerate() {
        let fifo = home.join(format!("note-{idx}.fifo"));
        let mut c_fifo = fifo.as_os_str().as_bytes().to_vec();
        c_fifo.push(0);
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr().cast(), 0o600) }, 0);
        let fifo_writer = fifo.clone();
        let payload = format!("FIFO {op} note\n");
        let writer = thread::spawn(move || {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .open(&fifo_writer)
                .unwrap();
            f.write_all(payload.as_bytes()).unwrap();
        });
        let (code, _, err) = run_tasks_piped(
            &root,
            home,
            &[op, "1", "--body-file", fifo.to_str().unwrap()],
            &[],
            None,
        );
        writer.join().unwrap();
        assert_eq!(code, 0, "fifo {op} failed: {err}");
    }
    let (code, shown, _) = run_tasks_piped(&root, home, &["show", "1", "--raw"], &[], None);
    assert_eq!(code, 0);
    assert!(shown.contains("FIFO comment note"), "{shown}");
    assert!(shown.contains("FIFO close note"), "{shown}");
    assert!(shown.contains("Status: closed"), "{shown}");

    // Process substitution <(cmd) succeeds for comment on a fresh task.
    let (code, _, err) = run_tasks_piped(
        &root,
        home,
        &["create", "ProcSub", "--body", "Base"],
        &[],
        None,
    );
    assert_eq!(code, 0, "{err}");
    let ps_out = Command::new("bash")
        .current_dir(&root)
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.invalid")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.invalid")
        .args([
            "-c",
            r#""$1" comment 2 --body-file <(printf 'From proc sub\n')"#,
            "bash",
            TASKS_BIN,
        ])
        .output()
        .expect("run bash process substitution");
    assert_eq!(
        ps_out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&ps_out.stderr)
    );
    let (code, shown2, _) = run_tasks_piped(&root, home, &["show", "2", "--raw"], &[], None);
    assert_eq!(code, 0);
    assert!(shown2.contains("From proc sub"), "{shown2}");
}

#[test]
fn test_interactive_editor_stdout_to_stderr_and_state_dir_draft_paths() {
    let (tmp, root) = setup_repo();
    let home = tmp.path();
    let state_dir = fs::canonicalize(&root).unwrap().join(".git/tasks");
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
        home,
        &["create", "Interactive task"],
        &[
            ("VISUAL", editor.to_str().unwrap()),
            ("TEST_RECORD", record_file.to_str().unwrap()),
            ("TEST_NEW_CONTENT", "Created body via editor\n"),
        ],
        false,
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
        home,
        &["edit", "1"],
        &[
            ("VISUAL", editor.to_str().unwrap()),
            ("TEST_RECORD", record_file.to_str().unwrap()),
            ("TEST_NEW_CONTENT", &edited_content),
        ],
        false,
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
            home,
            &[op, "1"],
            &[
                ("VISUAL", editor.to_str().unwrap()),
                ("TEST_RECORD", record_file.to_str().unwrap()),
                ("TEST_NEW_CONTENT", body),
            ],
            false,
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
fn test_preflights_before_editor_and_spawn_and_nonzero_exit_handling() {
    let (tmp, root) = setup_repo();
    let home = tmp.path();
    let state_dir = root.join(".git/tasks");
    let (code, out, err) = run_tasks_piped(
        &root,
        home,
        &["create", "Target", "--body", "Orig"],
        &[],
        None,
    );
    assert_eq!(code, 0, "{err}");
    let task_path = PathBuf::from(out.trim());

    let marker = home.join("editor-ran");
    let sentinel_editor = home.join("sentinel.sh");
    write_executable(
        &sentinel_editor,
        r#"#!/bin/sh
echo ran > "$TEST_MARKER"
"#,
    );

    // 1. Bad $VISUAL quoting fails BEFORE printing stderr prompt or creating draft dirs.
    for args in [
        vec!["create", "Quoted"],
        vec!["comment", "1"],
        vec!["close", "1"],
        vec!["edit", "1"],
    ] {
        let (code, stdout, stderr) =
            run_tasks_ui_pty(&root, home, &args, &[("VISUAL", "'unterminated")], false);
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

    // 2. Missing Git actor identity fails BEFORE launching the editor.
    for args in [
        vec!["create", "No identity"],
        vec!["comment", "1"],
        vec!["close", "1"],
        vec!["edit", "1"],
    ] {
        let (code, _, stderr) = run_tasks_ui_pty(
            &root,
            home,
            &args,
            &[
                ("VISUAL", sentinel_editor.to_str().unwrap()),
                ("TEST_MARKER", marker.to_str().unwrap()),
            ],
            true,
        );
        assert_eq!(code, 1, "missing identity args={args:?} stderr={stderr:?}");
        assert!(
            !marker.exists(),
            "editor ran despite missing identity for {args:?}"
        );
    }

    // 3. Dirty target task file fails BEFORE launching editor for comment/close/edit.
    let orig_bytes = fs::read(&task_path).unwrap();
    fs::write(
        &task_path,
        format!("{}dirty line\n", String::from_utf8_lossy(&orig_bytes)),
    )
    .unwrap();
    for args in [vec!["comment", "1"], vec!["close", "1"], vec!["edit", "1"]] {
        let (code, _, stderr) = run_tasks_ui_pty(
            &root,
            home,
            &args,
            &[
                ("VISUAL", sentinel_editor.to_str().unwrap()),
                ("TEST_MARKER", marker.to_str().unwrap()),
            ],
            false,
        );
        assert_eq!(code, 1, "dirty preflight args={args:?} stderr={stderr:?}");
        assert!(
            !marker.exists(),
            "editor ran despite dirty task file for {args:?}"
        );
    }
    fs::write(&task_path, &orig_bytes).unwrap();

    // 4. Ongoing Git operation in tasks/ fails BEFORE launching editor for create.
    let tasks_git_dir = root.join(".git/worktrees/tasks");
    fs::write(
        tasks_git_dir.join("MERGE_HEAD"),
        "0000000000000000000000000000000000000000\n",
    )
    .unwrap();
    let (code, _, stderr) = run_tasks_ui_pty(
        &root,
        home,
        &["create", "During merge"],
        &[
            ("VISUAL", sentinel_editor.to_str().unwrap()),
            ("TEST_MARKER", marker.to_str().unwrap()),
        ],
        false,
    );
    fs::remove_file(tasks_git_dir.join("MERGE_HEAD")).unwrap();
    assert_eq!(code, 1, "create mid-op stderr={stderr:?}");
    assert!(!marker.exists(), "editor ran despite mid-op tasks worktree");

    // 5. Editor spawn failure cleans up temp dirs and emits Go-aligned cancellation message.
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
            home,
            &args,
            &[("VISUAL", "/nonexistent/tasks-test-editor")],
            false,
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

    // 6. Non-zero editor exit: create/comment/close clean up; edit retains draft.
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
            home,
            &args,
            &[("VISUAL", fail_editor.to_str().unwrap())],
            false,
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
        home,
        &["edit", "1"],
        &[("VISUAL", fail_editor.to_str().unwrap())],
        false,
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
fn test_draft_retention_on_post_editor_failures() {
    let (tmp, root) = setup_repo();
    let home = tmp.path();
    let (code, out, err) = run_tasks_piped(
        &root,
        home,
        &["create", "Retain target", "--body", "Orig"],
        &[],
        None,
    );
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
        &[("VISUAL", bad_utf8_editor.to_str().unwrap())],
        false,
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
        &[("VISUAL", bad_heading_editor.to_str().unwrap())],
        false,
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
        &[("VISUAL", concurrent_editor.to_str().unwrap())],
        false,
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
        &[("VISUAL", break_signing_editor.to_str().unwrap())],
        false,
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
fn test_comment_close_edit_lock_scoping_and_concurrent_merge() {
    let (tmp, root) = setup_repo();
    let home = tmp.path();
    let state_dir = root.join(".git/tasks");

    let (code, _, err) = run_tasks_piped(
        &root,
        home,
        &["create", "Lock test", "--body", "Orig"],
        &[],
        None,
    );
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

    // 1. While task lock is held:
    // - `comment` (both non-interactive and interactive) MUST succeed!
    // - `close` MUST fail BEFORE launching editor!
    // - `edit` body-only MUST succeed, while rename / Topic: change MUST fail!
    let lock = tasks::cli::workflow::acquire_task_lock(&state_dir, "EXAMPLE", 1).unwrap();

    let (code, _, err) = run_tasks_piped(
        &root,
        home,
        &["comment", "1", "--body", "While locked"],
        &[],
        None,
    );
    assert_eq!(code, 0, "comment should ignore task lock: {err}");

    let (code, _, stderr) = run_tasks_ui_pty(
        &root,
        home,
        &["comment", "1"],
        &[("VISUAL", comment_editor.to_str().unwrap())],
        false,
    );
    assert_eq!(code, 0, "interactive comment while locked failed: {stderr}");
    let (code, shown, _) = run_tasks_piped(&root, home, &["show", "1", "--raw"], &[], None);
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
        &[
            ("VISUAL", marker_editor.to_str().unwrap()),
            ("TEST_MARKER", marker.to_str().unwrap()),
        ],
        false,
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
    let (code, _, err) = run_tasks_piped(
        &root,
        home,
        &["edit", "1", "--body", "Updated while locked"],
        &[],
        None,
    );
    assert_eq!(code, 0, "body-only edit should succeed while locked: {err}");
    let (code, _, err) = run_tasks_piped(
        &root,
        home,
        &["edit", "1", "--title", "Renamed while locked"],
        &[],
        None,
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
        &[("VISUAL", body_only_editor.to_str().unwrap())],
        false,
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
        &[("VISUAL", topic_change_editor.to_str().unwrap())],
        false,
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

    drop(lock);

    // 2. Unlocked `close` editor:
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
            &[
                ("VISUAL", editor_bg.to_str().unwrap()),
                ("TEST_READY", ready_bg.to_str().unwrap()),
                ("TEST_PROCEED", proceed_bg.to_str().unwrap()),
            ],
            false,
        )
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !close_ready.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for close editor to open"
        );
        thread::sleep(std::time::Duration::from_millis(10));
    }
    // Acquire the task lock while `close`'s editor is open — proves `close` does
    // NOT hold the lock across the editor session!
    let mid_lock = tasks::cli::workflow::acquire_task_lock(&state_dir, "EXAMPLE", 1)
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
        &[("VISUAL", close_concurrent_editor.to_str().unwrap())],
        false,
    );
    assert_eq!(code, 0, "close failed: {stderr}");
    let (code, shown, _) = run_tasks_piped(&root, home, &["show", "1", "--raw"], &[], None);
    assert_eq!(code, 0);
    assert!(shown.contains("Status: closed"), "{shown}");
    assert!(shown.contains("Concurrent during close editor"), "{shown}");
    assert!(shown.contains("Closing note from editor"), "{shown}");
}

#[test]
fn test_archived_rejection_and_conflict_marker_revalidation() {
    let (tmp, root) = setup_repo();
    let home = tmp.path();

    let (code, _, err) = run_tasks_piped(
        &root,
        home,
        &["create", "Archive target", "--body", "Orig"],
        &[],
        None,
    );
    assert_eq!(code, 0, "{err}");
    let art = home.join("evidence.txt");
    fs::write(&art, "data\n").unwrap();
    let (code, _, err) = run_tasks_piped(
        &root,
        home,
        &["store", "1", art.to_str().unwrap()],
        &[],
        None,
    );
    assert_eq!(code, 0, "{err}");

    let (code, _, err) = run_tasks_piped(&root, home, &["archive", "1"], &[], None);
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
        let (code, _, err) = run_tasks_piped(&root, home, &args, &[], None);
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
            &[
                ("VISUAL", editor.to_str().unwrap()),
                ("TEST_MARKER", marker.to_str().unwrap()),
            ],
            false,
        );
        assert_eq!(code, 1, "interactive archived args={args:?}");
        assert!(
            stderr.contains(want_archived),
            "args={args:?} stderr={stderr:?}"
        );
        assert!(!marker.exists(), "editor ran on archived task for {args:?}");
    }

    // Read-only `store 1` STILL works on archived tasks!
    let (code, out, err) = run_tasks_piped(&root, home, &["store", "1"], &[], None);
    assert_eq!(code, 0, "read-only store on archived task failed: {err}");
    assert_eq!(out, "tasks/storage/EXAMPLE-1/evidence.txt\n");

    // Unarchive and test conflict-marker re-validation in comment and close.
    let (code, _, err) = run_tasks_piped(&root, home, &["unarchive", "1"], &[], None);
    assert_eq!(code, 0, "{err}");

    let unfenced = "Before\n<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> incoming\nAfter";
    let fenced = "Example:\n```diff\n<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> incoming\n```";

    for op in ["comment", "close"] {
        let (code, _, err) =
            run_tasks_piped(&root, home, &[op, "1", "--body", unfenced], &[], None);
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
        &[("VISUAL", conflict_editor.to_str().unwrap())],
        false,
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
        let (code, _, err) = run_tasks_piped(&root, home, &[op, "1", "--body", fenced], &[], None);
        assert_eq!(code, 0, "{op} should allow fenced conflict markers: {err}");
    }
    let (code, _, err) = run_tasks_piped(&root, home, &["check"], &[], None);
    assert_eq!(code, 0, "tasks check failed after fenced markers: {err}");
}

#[test]
fn test_edit_self_heal_reserved_topic_and_noop_dirty_check() {
    let (tmp, root) = setup_repo();
    let home = tmp.path();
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

    let (code, _, err) = run_tasks_piped(&root, home, &["check"], &[], None);
    assert_eq!(code, 1);
    assert!(err.contains("does not match filename"), "err={err:?}");

    let (code, out, err) = run_tasks_piped(
        &root,
        home,
        &["edit", "1", "--title", "New/name"],
        &[],
        None,
    );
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

    let (code, out, err) = run_tasks_piped(
        &root,
        home,
        &["edit", "2", "--title", "Keep filename"],
        &[],
        None,
    );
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
        &[("VISUAL", repair_editor.to_str().unwrap())],
        false,
    );
    assert_eq!(code, 0, "interactive self-heal failed: {stderr}");
    assert!(
        out.trim()
            .ends_with("EXAMPLE-3 Canonical\u{2215}heading.md"),
        "out={out:?}"
    );
    assert!(!path3.exists());
    let (code, _, err) = run_tasks_piped(&root, home, &["check"], &[], None);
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

    let (code, _, err) =
        run_tasks_piped(&root, home, &["edit", "4", "--body", "New body"], &[], None);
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
        &[("VISUAL", reserved_topic_editor.to_str().unwrap())],
        false,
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
    let (code, _, err) = run_tasks_piped(
        &root,
        home,
        &["edit", "2", "--title", "Keep filename"],
        &[],
        None,
    );
    assert_eq!(code, 1, "no-op edit should fail on dirty tasks worktree");
    assert!(
        err.contains("uncommitted changes"),
        "expected dirty worktree error, got: {err:?}"
    );
}

#[test]
fn test_store_symlinks_large_file_preopen_collision_and_tty_sanitization() {
    let (tmp, root) = setup_repo();
    let home = tmp.path();
    let (code, _, err) = run_tasks_piped(
        &root,
        home,
        &["create", "Artifacts", "--body", "Evidence"],
        &[],
        None,
    );
    assert_eq!(code, 0, "{err}");

    // 1. Symlink (regular target), dangling symlink, directory, and FIFO rejected.
    let secret = home.join("secret.txt");
    fs::write(&secret, "secret\n").unwrap();
    let symlink = home.join("link.txt");
    std::os::unix::fs::symlink(&secret, &symlink).unwrap();
    let dangling = home.join("dangling.txt");
    std::os::unix::fs::symlink(home.join("does-not-exist"), &dangling).unwrap();
    let dir = home.join("subdir");
    fs::create_dir(&dir).unwrap();
    let fifo = home.join("art.fifo");
    let mut c_fifo = fifo.as_os_str().as_bytes().to_vec();
    c_fifo.push(0);
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr().cast(), 0o600) }, 0);

    for bad in [&symlink, &dangling, &dir, &fifo] {
        let raw = bad.to_str().unwrap();
        let (code, out, err) = run_tasks_piped(&root, home, &["store", "1", raw], &[], None);
        assert_eq!(code, 1, "bad={raw} out={out:?} err={err:?}");
        assert_eq!(
            err,
            format!("tasks: artifact must be a regular file: {raw:?}\n")
        );
    }

    // 2. Regular file > 16 MiB (17 MiB) succeeds!
    let big = home.join("large-17m.bin");
    fs::write(&big, vec![0x5Au8; 17 << 20]).unwrap();
    let (code, out, err) = run_tasks_piped(
        &root,
        home,
        &["store", "1", big.to_str().unwrap()],
        &[],
        None,
    );
    assert_eq!(code, 0, ">16 MiB store failed: {err}");
    assert_eq!(out, "tasks/storage/EXAMPLE-1/large-17m.bin\n");

    // Store one more file so we can verify multi-artifact collision reporting.
    let alpha = home.join("alpha.txt");
    fs::write(&alpha, "alpha\n").unwrap();
    let (code, _, err) = run_tasks_piped(
        &root,
        home,
        &["store", "1", alpha.to_str().unwrap()],
        &[],
        None,
    );
    assert_eq!(code, 0, "{err}");

    // 3. Pre-open collision report: NONE of these input paths exist on disk, yet
    // collisions are checked across the whole batch BEFORE opening any file!
    let (code, out, err) = run_tasks_piped(
        &root,
        home,
        &[
            "store",
            "1",
            "missing/alpha.txt",
            "one/same",
            "two/same",
            "non-colliding-missing-file",
            "other/large-17m.bin",
        ],
        &[],
        None,
    );
    assert_eq!(code, 1);
    assert!(out.is_empty(), "out={out:?}");
    for expected in [
        "Colliding input: \"missing/alpha.txt\"\n",
        "Colliding input: \"one/same\"\n",
        "Colliding input: \"two/same\"\n",
        "Colliding input: \"other/large-17m.bin\"\n",
        "Stored artifacts for EXAMPLE-1:\n",
        "tasks/storage/EXAMPLE-1/alpha.txt\n",
        "tasks/storage/EXAMPLE-1/large-17m.bin\n",
        "tasks: artifact filenames collide; rename conflicting files and retry the whole batch\n",
    ] {
        assert!(
            err.contains(expected),
            "missing {expected:?} in stderr:\n{err}"
        );
    }
    assert!(
        !err.contains("non-colliding-missing-file"),
        "reported non-colliding input in stderr:\n{err}"
    );

    // 4. TTY stdout sanitization in both `store` listing and saving.
    // Commit a dirty artifact name directly in tasks/ for listing defense-in-depth.
    let dirty_name = "evil-\x1b]52;c;ZGF0YQ==\x07\u{009b}31m.txt";
    let tasks_dir = root.join("tasks");
    let dirty_path = tasks_dir.join("storage/EXAMPLE-1").join(dirty_name);
    fs::write(&dirty_path, "payload\n").unwrap();
    run_git(
        &tasks_dir,
        &["add", &format!("storage/EXAMPLE-1/{dirty_name}")],
    );
    run_git(&tasks_dir, &["commit", "-m", "seed control artifact"]);

    let (code, tty_list, err) = run_tasks_stdout_pty(&root, home, &["store", "1"], &[]);
    assert_eq!(code, 0, "err={err}");
    assert!(
        !tty_list.contains('\x1b') && !tty_list.contains('\x07') && !tty_list.contains('\u{009b}'),
        "TTY store listing leaked control chars: {tty_list:?}"
    );
    assert!(
        tty_list.contains("tasks/storage/EXAMPLE-1/evil-.txt\n"),
        "tty_list={tty_list:?}"
    );

    // Piped listing preserves raw bytes.
    let (code, piped_list, _) = run_tasks_piped(&root, home, &["store", "1"], &[], None);
    assert_eq!(code, 0);
    assert!(piped_list.contains(dirty_name), "piped_list={piped_list:?}");

    // Saving from a subdirectory whose relative path back to tasks/ traverses
    // a directory name containing ANSI/control bytes sanitizes TTY stdout!
    let ctrl_dir = root.join("sub-\x1b[31m\x07dir");
    fs::create_dir(&ctrl_dir).unwrap();
    let nested_art = ctrl_dir.join("clean.txt");
    fs::write(&nested_art, "ok\n").unwrap();
    // Run from a sibling whose relative path to the repo doesn't have it, vs
    // creating a task repo inside a path with control chars so relative path to
    // tasks/storage/... contains the control sequence:
    let (code, tty_save, err) =
        run_tasks_stdout_pty(&ctrl_dir, home, &["store", "1", "clean.txt"], &[]);
    assert_eq!(code, 0, "err={err}");
    assert_eq!(tty_save, "../tasks/storage/EXAMPLE-1/clean.txt\n");

    // Also test a repo rooted under a directory with ANSI/control chars so
    // `store 1 <file>` saving prints a path containing that directory name when
    // run from its parent, verifying saving sanitizes TTY stdout!
    let ctrl_repo = home.join("repo-\x1b[31m\x07ansi");
    fs::create_dir(&ctrl_repo).unwrap();
    run_git(&ctrl_repo, &["init", "-b", "main"]);
    fs::write(ctrl_repo.join("README.md"), "hi\n").unwrap();
    run_git(&ctrl_repo, &["add", "README.md"]);
    run_git(&ctrl_repo, &["commit", "-m", "init"]);
    let d_env = tasks::discovery::DiscoveryEnv {
        home: Some(home.to_path_buf()),
        ..tasks::discovery::DiscoveryEnv::default()
    };
    let opened = tasks::discovery::open_fail_closed(
        &ctrl_repo,
        &d_env,
        &tasks::discovery::OpenHooks::default(),
    )
    .unwrap();
    let sig_env = tasks::transactions::SignatureEnv {
        author_name: Some("Tester".to_string()),
        author_email: Some("tester@example.invalid".to_string()),
        committer_name: Some("Tester".to_string()),
        committer_email: Some("tester@example.invalid".to_string()),
        fallback_unix_secs: 1_700_000_000,
        ..Default::default()
    };
    tasks::store::TaskStore::init(&opened, &d_env, "CTRL", None, &sig_env, true).unwrap();
    drop(opened);
    let (code, _, err) =
        run_tasks_piped(&ctrl_repo, home, &["create", "T", "--body", "B"], &[], None);
    assert_eq!(code, 0, "{err}");
    // Create a linked worktree outside `ctrl_repo` so the relative path from the
    // linked worktree to `ctrl_repo/tasks/storage/CTRL-1/saved.txt` contains
    // `repo-\x1b[31m\x07ansi`!
    let linked = home.join("linked-wt");
    run_git(
        &ctrl_repo,
        &["worktree", "add", "-b", "feat", linked.to_str().unwrap()],
    );
    let saved_in = linked.join("saved.txt");
    fs::write(&saved_in, "hello\n").unwrap();
    let (code, tty_save_out, err) =
        run_tasks_stdout_pty(&linked, home, &["store", "1", "saved.txt"], &[]);
    assert_eq!(code, 0, "err={err}");
    assert!(
        !tty_save_out.contains('\x1b') && !tty_save_out.contains('\x07'),
        "TTY store save leaked control chars: {tty_save_out:?}"
    );
    assert_eq!(
        tty_save_out,
        "../repo-ansi/tasks/storage/CTRL-1/saved.txt\n"
    );
}
