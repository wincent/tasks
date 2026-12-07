use std::fs;
use std::io::Read;
use std::os::fd::FromRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

use tempfile::TempDir;

const TASKS_BIN: &str = env!("CARGO_BIN_EXE_tasks");

fn run_git(dir: &Path, home: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.com")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_CONFIG_GLOBAL")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn init_tasks_repo(tmp: &TempDir, prefix: &str) -> (PathBuf, PathBuf) {
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&repo).unwrap();
    run_git(&repo, &home, &["init", "-b", "main"]);
    fs::write(repo.join("README.md"), "hello\n").unwrap();
    fs::write(repo.join(".gitignore"), ".agent-worktrees/\n").unwrap();
    run_git(&repo, &home, &["add", "README.md", ".gitignore"]);
    run_git(&repo, &home, &["commit", "-m", "initial"]);

    // Commit `.tasks.yml` on orphan `refs/heads/tasks` matching Go setup.
    let blob = {
        let mut child = Command::new("git")
            .current_dir(&repo)
            .args(["hash-object", "-w", "--stdin"])
            .env("HOME", &home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_CONFIG_GLOBAL")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(format!("prefix: {prefix}\n").as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let tree = {
        let mut child = Command::new("git")
            .current_dir(&repo)
            .args(["mktree"])
            .env("HOME", &home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_CONFIG_GLOBAL")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(format!("100644 blob {blob}\t.tasks.yml\n").as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let commit = run_git(
        &repo,
        &home,
        &["commit-tree", &tree, "-m", "chore: initialize task store"],
    )
    .trim()
    .to_owned();
    run_git(
        &repo,
        &home,
        &["update-ref", "refs/heads/tasks", &commit, ""],
    );
    (repo, home)
}

fn run_piped(
    repo: &Path,
    home: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> (i32, String, String) {
    let mut cmd = Command::new(TASKS_BIN);
    cmd.current_dir(repo)
        .args(args)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("TERM", "xterm-256color")
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.com")
        .env_remove("NO_COLOR")
        .env_remove("GIT_CONFIG_GLOBAL")
        .env_remove("GIT_CONFIG_NOSYSTEM")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("run tasks");
    (
        out.status.code().unwrap_or(1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn run_in_pty(
    repo: &Path,
    home: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> (i32, String) {
    let mut master_fd: libc::c_int = -1;
    let mut slave_fd: libc::c_int = -1;
    let rc = unsafe {
        libc::openpty(
            &mut master_fd,
            &mut slave_fd,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(rc, 0, "openpty failed");
    let ws = libc::winsize {
        ws_row: 24,
        ws_col: 100,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe {
        libc::ioctl(slave_fd, libc::TIOCSWINSZ, &ws);
    }

    let slave = unsafe { fs::File::from_raw_fd(slave_fd) };
    let slave_in = slave.try_clone().unwrap();
    let slave_out = slave.try_clone().unwrap();
    let mut master = unsafe { fs::File::from_raw_fd(master_fd) };

    let mut cmd = Command::new(TASKS_BIN);
    cmd.current_dir(repo)
        .args(args)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("TERM", "xterm-256color")
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.com")
        .env_remove("NO_COLOR")
        .env_remove("GIT_CONFIG_GLOBAL")
        .env_remove("GIT_CONFIG_NOSYSTEM")
        .stdin(Stdio::from(slave_in))
        .stdout(Stdio::from(slave_out))
        .stderr(Stdio::from(slave));
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn tasks in pty");
    drop(cmd);

    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = master.read_to_end(&mut buf);
        buf
    });
    let status = child.wait().expect("wait tasks");
    let bytes = reader.join().unwrap();
    (
        status.code().unwrap_or(1),
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

#[test]
fn test_help_usage_exit_codes_and_typo_autocorrection_parity() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "PAR");
    let (code, out, err) = run_piped(&repo, &home, &["init"], &[]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        out.trim(),
        fs::canonicalize(repo.join("tasks"))
            .unwrap()
            .display()
            .to_string()
    );

    // `help <unknown>` exits 2.
    let (code, _, err) = run_piped(&repo, &home, &["help", "unknowncmd"], &[]);
    assert_eq!(code, 2);
    assert_eq!(err.trim(), "tasks: unknown command: unknowncmd");

    // `help comment` and `help close` retain 2-space option indentation and full editor note.
    for cmd in ["comment", "close"] {
        let (code, out, _) = run_piped(&repo, &home, &["help", cmd], &[]);
        assert_eq!(code, 0);
        assert!(
            out.contains("\n  --body TEXT       Use the given text.\n"),
            "{out}"
        );
        assert!(
            out.contains("Without either option, open your editor in an interactive terminal."),
            "{out}"
        );
    }

    // Unknown option, bad status, bad topic, missing search/sh/create args all exit 2 with Go messages.
    let (code, _, err) = run_piped(&repo, &home, &["list", "--unknown-flag"], &[]);
    assert_eq!(code, 2);
    assert_eq!(err.trim(), "tasks: unrecognized argument: --unknown-flag");

    let (code, _, err) = run_piped(&repo, &home, &["list", "bogus"], &[]);
    assert_eq!(code, 2);
    assert_eq!(err.trim(), "tasks: invalid status: bogus");

    let (code, _, err) = run_piped(&repo, &home, &["create", "--topic", "tasks", "Bad"], &[]);
    assert_eq!(code, 2);
    assert_eq!(
        err.trim(),
        "tasks: --topic requires a local implementation branch name; got \"tasks\""
    );

    let (code, _, err) = run_piped(&repo, &home, &["search"], &[]);
    assert_eq!(code, 2);
    assert_eq!(
        err.trim(),
        "tasks: `tasks search` requires one literal title pattern (PATTERN)"
    );

    let (code, _, err) = run_piped(&repo, &home, &["sh", "1"], &[]);
    assert_eq!(code, 2);
    assert_eq!(
        err.trim(),
        "tasks: `tasks sh` expects a task number and a command"
    );

    let (code, _, err) = run_piped(&repo, &home, &["config", "extra"], &[]);
    assert_eq!(code, 2);
    assert_eq!(
        err.trim(),
        "tasks: `tasks config` expects 0 positional argument(s)"
    );

    // Typo autocorrection: read-only `lst` executes with warning; mutating `clenaup --apply` and `mrege` refuse with exit 2.
    let (code, _, err) = run_piped(&repo, &home, &["lst"], &[]);
    assert_eq!(code, 0, "{err}");
    assert!(
        err.contains("warning: subcommand `lst` does not exist; using `list` instead."),
        "{err}"
    );
    let (code, _, err) = run_piped(&repo, &home, &["clenaup", "--apply"], &[]);
    assert_eq!(code, 2);
    assert_eq!(
        err.trim(),
        "tasks: subcommand `clenaup` does not exist; did you mean `cleanup`?"
    );
    let (code, _, err) = run_piped(&repo, &home, &["creat", "T", "--body", "b"], &[]);
    assert_eq!(code, 2);
    assert_eq!(
        err.trim(),
        "tasks: subcommand `creat` does not exist; did you mean `create`?"
    );
}

#[test]
fn test_show_archived_worktree_missing_check_multi_and_editor_banners_parity() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "PAR");
    let (code, _, err) = run_piped(&repo, &home, &["init"], &[]);
    assert_eq!(code, 0, "{err}");

    // Empty `show` diagnostic.
    let (code, _, err) = run_piped(&repo, &home, &["show"], &[]);
    assert_eq!(code, 1);
    assert_eq!(err.trim(), "tasks: no tasks in the shared store");

    // Non-TTY create/comment/close without --body fail closed.
    let (code, _, err) = run_piped(&repo, &home, &["create", "No body"], &[]);
    assert_eq!(code, 1);
    assert_eq!(
        err.trim(),
        "tasks: --body or --body-file is required outside an interactive terminal (use `--body-file -` for stdin)"
    );

    let (code, _, err) = run_piped(&repo, &home, &["create", "First", "--body", "Body"], &[]);
    assert_eq!(code, 0, "{err}");

    for cmd in ["comment", "close"] {
        let (code, _, err) = run_piped(&repo, &home, &[cmd, "1"], &[]);
        assert_eq!(code, 1);
        assert_eq!(
            err.trim(),
            "tasks: --body or --body-file is required outside an interactive terminal (use `--body-file -` for stdin)"
        );
    }

    // `worktree` on missing task exits 1; `sh` / `tail` / `merge` missing diagnostics match Go.
    let (code, _, err) = run_piped(&repo, &home, &["worktree", "99"], &[]);
    assert_eq!(code, 1);
    assert!(err.contains("PAR-99"), "{err}");

    let (code, _, err) = run_piped(&repo, &home, &["sh", "1", "true"], &[]);
    assert_eq!(code, 1);
    assert_eq!(err.trim(), "tasks: no checkout for PAR-1");

    let (code, _, err) = run_piped(&repo, &home, &["tail", "1"], &[]);
    assert_eq!(code, 1);
    assert_eq!(err.trim(), "tasks: no saved Pi session for PAR-1");

    let (code, _, err) = run_piped(&repo, &home, &["merge", "1"], &[]);
    assert_eq!(code, 1);
    assert_eq!(
        err.trim(),
        "tasks: no implementation branch for PAR-1; use `tasks run 1`"
    );

    // Archived `show`: prepends blockquote notice normally; prints notice to stderr with `--raw`.
    let (code, _, err) = run_piped(&repo, &home, &["archive", "1"], &[]);
    assert_eq!(code, 0, "{err}");

    let (code, out, err) = run_piped(&repo, &home, &["show", "1"], &[]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.starts_with("> PAR-1 is archived.\n\n# PAR-1: First\n"),
        "{out:?}"
    );
    assert!(err.is_empty());

    let (code, out, err) = run_piped(&repo, &home, &["show", "1", "--raw"], &[]);
    assert_eq!(code, 0, "{err}");
    assert!(out.starts_with("# PAR-1: First\n"), "{out:?}");
    assert_eq!(err.trim(), "PAR-1 is archived.");

    let (code, _, err) = run_piped(&repo, &home, &["unarchive", "1"], &[]);
    assert_eq!(code, 0, "{err}");

    // TTY editor banners + empty cancel messages for create, edit, comment, close.
    let noop_editor = tmp.path().join("ed_noop.sh");
    fs::write(&noop_editor, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&noop_editor, fs::Permissions::from_mode(0o755)).unwrap();
    let ed_str = noop_editor.to_str().unwrap();

    let (code, out) = run_in_pty(
        &repo,
        &home,
        &["create", "Cancelled"],
        &[("EDITOR", ed_str)],
    );
    assert_eq!(code, 1);
    assert!(
        out.contains("tasks: empty description; task creation cancelled"),
        "{out:?}"
    );

    let (code, out) = run_in_pty(&repo, &home, &["edit", "1"], &[("EDITOR", ed_str)]);
    assert_eq!(code, 0);
    assert!(
        out.contains("\x1b[1mEditing\x1b[0m \x1b[4mPAR-1\x1b[0m \x1b[3mFirst\x1b[0m. Save and quit to commit; leave unchanged to cancel."),
        "{out:?}"
    );
    assert!(out.contains("Unchanged:"), "{out:?}");

    let (code, out) = run_in_pty(&repo, &home, &["comment", "1"], &[("EDITOR", ed_str)]);
    assert_eq!(code, 1);
    assert!(
        out.contains("\x1b[4mPAR-1\x1b[0m: \x1b[3mFirst\x1b[0m")
            && out.contains("Write the comment, then save and quit. Leave it empty to cancel.")
            && out.contains("tasks: empty comment; task comment cancelled"),
        "{out:?}"
    );

    let (code, out) = run_in_pty(&repo, &home, &["close", "1"], &[("EDITOR", ed_str)]);
    assert_eq!(code, 1);
    assert!(
        out.contains("Write the comment, then save and quit. Leave it empty to cancel.")
            && out.contains("tasks: empty comment; task close cancelled"),
        "{out:?}"
    );

    // `check` reports ALL malformed files with full paths in one pass.
    let td = repo.join("tasks");
    fs::write(
        td.join("PAR-2 Bad status.md"),
        "# PAR-2: Bad status\n\nStatus: bogus\n",
    )
    .unwrap();
    fs::write(
        td.join("PAR-3 Bad heading.md"),
        "# PAR-99: Bad heading\n\nStatus: open\n",
    )
    .unwrap();
    run_git(&td, &home, &["add", "."]);
    run_git(&td, &home, &["commit", "-m", "add malformed tickets"]);

    let (code, _, err) = run_piped(&repo, &home, &["check"], &[]);
    assert_eq!(code, 1);
    let canon_td = fs::canonicalize(&td).unwrap();
    assert!(
        err.contains(&format!("{}/PAR-2 Bad status.md:", canon_td.display()))
            && err.contains(&format!("{}/PAR-3 Bad heading.md:", canon_td.display())),
        "expected both full-path errors, got: {err:?}"
    );
}

#[test]
fn test_run_missing_pi_needs_attention_styling_and_tail_header_parity() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "RUN");
    let (code, _, err) = run_piped(&repo, &home, &["init"], &[]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = run_piped(
        &repo,
        &home,
        &["create", "Task one", "--body", "Do it"],
        &[],
    );
    assert_eq!(code, 0, "{err}");

    // Missing `pi` on PATH fails cleanly BEFORE creating a worktree or printing launch header.
    let (code, out, err) = run_piped(&repo, &home, &["run", "1"], &[("PATH", "/usr/bin:/bin")]);
    assert_eq!(code, 1);
    assert!(out.is_empty(), "{out:?}");
    assert_eq!(err.trim(), "tasks: pi executable not found on PATH");
    assert!(!repo.join(".agent-worktrees").exists());

    // Mock `pi` returning `Needs attention:` on TTY highlights the label bold+underline and records session for `tail`.
    let bin_dir = tmp.path().join("bin");
    fs::create_dir(&bin_dir).unwrap();
    let mock_pi = bin_dir.join("pi");
    fs::write(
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
    )
    .unwrap();
    fs::set_permissions(&mock_pi, fs::Permissions::from_mode(0o755)).unwrap();
    let path_env = format!(
        "{}:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin",
        bin_dir.display()
    );

    let (code, pty_out) = run_in_pty(&repo, &home, &["run", "1"], &[("PATH", &path_env)]);
    assert_eq!(code, 1);
    assert!(
        pty_out.contains("\x1b[1;4mNeeds attention:\x1b[0m API key required."),
        "expected bold+underline Needs attention: label, got: {pty_out:?}"
    );

    // `tasks tail 1 --no-follow` prints Go-format stderr header and Go-format styled entries!
    let (code, tail_pty) = run_in_pty(&repo, &home, &["tail", "1", "--no-follow"], &[]);
    assert_eq!(code, 0, "{tail_pty:?}");
    assert!(
        tail_pty.contains("RUN-1: Task one")
            && tail_pty.contains("Following ")
            && tail_pty.contains("(Ctrl-C stops the viewer)")
            && tail_pty.contains("\x1b[1;32m[user]\x1b[0m")
            && tail_pty.contains("\x1b[1;36m[assistant]\x1b[0m")
            && tail_pty.contains("\x1b[2;35m[thinking]\x1b[0m")
            && tail_pty.contains("\x1b[1;33m[tool bash → echo ok]\x1b[0m")
            && tail_pty.contains("\x1b[32m[result bash: ok]\x1b[0m"),
        "unexpected tail PTY output: {tail_pty:?}"
    );
}
