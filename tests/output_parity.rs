#![deny(unsafe_code)]

#[allow(unsafe_code)]
mod common;

use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

use common::{PtyOptions, PtySize, open_pty, pty_stdio_all, send_signal, set_nonblocking};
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
    let (mut master, slave) = open_pty(PtyOptions {
        size: Some(PtySize {
            rows: 24,
            cols: 100,
        }),
        disable_onlcr: false,
    });
    let (slave_in, slave_out, slave_err) = pty_stdio_all(slave);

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
        .stdin(slave_in)
        .stdout(slave_out)
        .stderr(slave_err);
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

fn run_in_pty_until(
    repo: &Path,
    home: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
    sentinel: &str,
) -> String {
    let (mut master, slave) = open_pty(PtyOptions {
        size: Some(PtySize {
            rows: 24,
            cols: 100,
        }),
        disable_onlcr: false,
    });
    let (slave_in, slave_out, slave_err) = pty_stdio_all(slave);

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
        .stdin(slave_in)
        .stdout(slave_out)
        .stderr(slave_err);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn tasks in pty");
    drop(cmd);

    let child_pid = child.id() as libc::pid_t;
    let sentinel = sentinel.to_owned();
    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        set_nonblocking(&master);
        loop {
            match master.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    if String::from_utf8_lossy(&buf).contains(&sentinel) {
                        let _ = send_signal(child_pid, libc::SIGINT);
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if std::time::Instant::now() >= deadline {
                        let _ = send_signal(child_pid, libc::SIGKILL);
                        break;
                    }
                    thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(_) => break,
            }
        }
        buf
    });
    let _ = child.wait();
    let bytes = reader.join().unwrap();
    String::from_utf8_lossy(&bytes).into_owned()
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

    // `help go`, `help create`, `help archive`, and `help list` stay aligned and accurate.
    let (code, out, _) = run_piped(&repo, &home, &["help", "go"], &[]);
    assert_eq!(code, 0);
    assert!(!out.contains("resume"), "{out}");
    assert!(
        out.contains("\n  --model MODEL    Override Pi's model for this launch.\n"),
        "{out}"
    );
    assert!(
        out.contains(
            "\n  --topic BRANCH   Record a local branch to start from and merge into.\n                   If missing, create it from the default target branch on\n                   first launch.\n"
        ),
        "{out}"
    );

    let (code, out, _) = run_piped(&repo, &home, &["help", "create"], &[]);
    assert_eq!(code, 0);
    assert!(
        out.contains("Without --body or --body-file, open your editor in an interactive terminal."),
        "{out}"
    );

    let (code, out, _) = run_piped(&repo, &home, &["help", "archive"], &[]);
    assert_eq!(code, 0);
    assert!(
        out.contains("Use `tasks unarchive NUMBER [NUMBER ...]` to restore tickets."),
        "{out}"
    );

    let (code, out, _) = run_piped(&repo, &home, &["help", "list"], &[]);
    assert_eq!(code, 0);
    assert!(
        out.contains(
            "Usage: tasks list [S|--status S] [--query EXPR --include-archived --json --verbose]\n"
        ),
        "{out}"
    );
    assert!(
        out.contains(
            "  -q, --query EXPR    Narrow these results. Use `list all` for all statuses.\n"
        ),
        "{out}"
    );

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

    // `tasks tail 1` prints Go-format stderr header and Go-format styled entries on PTY!
    let tail_pty = run_in_pty_until(&repo, &home, &["tail", "1"], &[], "[result bash: ok]");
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

    // `NO_COLOR=""` (present, even empty) disables ANSI color in `tasks tail` on a PTY.
    let tail_no_color = run_in_pty_until(
        &repo,
        &home,
        &["tail", "1"],
        &[("NO_COLOR", "")],
        "[result bash: ok]",
    );
    assert!(
        tail_no_color.contains("[user]")
            && tail_no_color.contains("[assistant]")
            && tail_no_color.contains("[result bash: ok]")
            && !tail_no_color.contains("\x1b["),
        "expected uncolored tail output with NO_COLOR=\"\", got: {tail_no_color:?}"
    );

    // Undocumented `--no-follow` flag is rejected with exit code 2 matching Go.
    let (code, out, err) = run_piped(&repo, &home, &["tail", "1", "--no-follow"], &[]);
    assert_eq!(code, 2, "stdout={out:?} stderr={err:?}");
    assert!(out.is_empty());
    assert!(
        err.contains("--no-follow"),
        "expected error mentioning --no-follow, got: {err:?}"
    );
}

#[test]
fn test_tail_epipe_invalid_header_legacy_launch_and_infer_wrapper() {
    use std::io::{BufRead, BufReader, Write as _};
    use tasks::cli::workflow::{TaskSessionRecord, legacy_session_launch_path, write_task_session};
    use tasks::state::repo_state_dir;

    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "TAIL");
    let (code, _, err) = run_piped(
        &repo,
        &home,
        &["create", "Tail target", "--body", "spec"],
        &[],
    );
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = run_piped(
        &repo,
        &home,
        &["create", "Second task", "--body", "spec"],
        &[],
    );
    assert_eq!(code, 0, "{err}");

    let common_dir = fs::canonicalize(repo.join(".git")).unwrap();
    let state_dir = repo_state_dir(&common_dir);
    let sessions_dir = state_dir.join("sessions");
    fs::create_dir_all(&sessions_dir).unwrap();

    // Create a linked task worktree for task 1 so legacy `.launch` fallback can resolve it
    // even when `claim-1.json` is absent.
    let wt = repo.join(".agent-worktrees").join("tail-1-legacy");
    run_git(
        &repo,
        &home,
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

    // 1. Legacy `.launch` fallback when `claim-1.json` is absent.
    let legacy_session_path = sessions_dir.join("legacy-1.jsonl");
    let header = serde_json::json!({
        "type": "session",
        "id": "legacy-id-1",
        "cwd": canonical_wt_str,
    });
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

    let pty_legacy = run_in_pty_until(&repo, &home, &["tail", "1"], &[], "LEGACY_LINE_39");
    assert!(
        pty_legacy.contains("TAIL-1: Tail target") && pty_legacy.contains("LEGACY_LINE_0"),
        "expected legacy fallback output, got: {pty_legacy:?}"
    );

    // 2. Legacy `.launch` fallback when `claim-1.json` exists with empty `session_file`.
    write_task_session(
        &state_dir,
        1,
        &TaskSessionRecord {
            worktree: canonical_wt_str.clone(),
            branch: "refs/heads/task/tail-1-legacy".to_string(),
            session_id: None,
            session_file: String::new(),
            ..Default::default()
        },
    )
    .unwrap();
    let pty_legacy_claim = run_in_pty_until(&repo, &home, &["tail", "1"], &[], "LEGACY_LINE_39");
    assert!(
        pty_legacy_claim.contains("LEGACY_LINE_39"),
        "expected legacy fallback with empty session_file, got: {pty_legacy_claim:?}"
    );

    // 3. Broken-pipe early exit: reading 1 line and closing stdout causes `tasks tail 1` to exit 0 immediately.
    let mut child = Command::new(TASKS_BIN)
        .current_dir(&repo)
        .args(["tail", "1"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("TERM", "xterm-256color")
        .env_remove("NO_COLOR")
        .env_remove("GIT_CONFIG_GLOBAL")
        .env_remove("GIT_CONFIG_NOSYSTEM")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn tasks tail 1");
    {
        let stdout = child.stdout.take().unwrap();
        let mut reader = BufReader::new(stdout);
        let mut first_line = String::new();
        reader.read_line(&mut first_line).unwrap();
        assert_eq!(first_line.trim(), "[assistant]");
        // Dropping `reader` closes the read end of the pipe -> next write in child hits EPIPE!
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "tasks tail hung after stdout pipe closed (EPIPE)"
        );
        thread::sleep(std::time::Duration::from_millis(20));
    };
    assert_eq!(
        status.code(),
        Some(0),
        "expected clean exit 0 on broken pipe, got: {status:?}"
    );

    // 4. Invalid header (missing trailing '\n' and wrong cwd) fails BEFORE printing `Following ` banner.
    let bad_session = sessions_dir.join("bad-header.jsonl");
    fs::write(&bad_session, header.to_string()).unwrap(); // no trailing '\n'
    write_task_session(
        &state_dir,
        1,
        &TaskSessionRecord {
            worktree: canonical_wt_str.clone(),
            branch: "refs/heads/task/tail-1-legacy".to_string(),
            session_id: Some("legacy-id-1".to_string()),
            session_file: bad_session.to_string_lossy().into_owned(),
            ..Default::default()
        },
    )
    .unwrap();
    let (code, out, err) = run_piped(&repo, &home, &["tail", "1"], &[]);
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

    // 5. Active-inference error wrapper when claim-2.json is corrupt.
    let mut corrupt_claim = fs::File::create(state_dir.join("claim-2.json")).unwrap();
    corrupt_claim.write_all(b"{not json").unwrap();
    let (code, out, err) = run_piped(&repo, &home, &["tail"], &[]);
    assert_eq!(code, 1, "stdout={out:?} stderr={err:?}");
    assert!(out.is_empty());
    assert!(
        err.contains("cannot infer active task; use `tasks tail NUMBER`:"),
        "expected active-inference wrapper, got: {err:?}"
    );
}
