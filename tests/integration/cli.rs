use std::ffi::OsStr;
use std::fs;
use std::io::Cursor;
use std::os::unix::ffi::OsStrExt;
use std::time::Duration;

use crate::common::{make_fifo, spawn_fifo_writer};
use crate::fixtures::{
    CliOpts, PtyRunConfig, TASKS_BIN, clean_env, init_basic_repo, init_tasks_repo,
    init_tasks_repo_with, invoke_cli, invoke_cli_with as invoke, isolated_cmd, run_git,
    run_git_stdin, run_tasks_pty_combined, run_tasks_pty_prompt, tasks_cmd, test_sig_env,
};

use tasks::cli::workflow::{
    checkout_use_lock_path, ensure_task_worktree, prepare_pi_session, task_lock_path,
};
use tasks::cli::{CliContext, run_cli};
use tasks::discovery::{OpenHooks, open_fail_closed};
use tasks::state::{StateLock, repo_state_dir};
use tasks::store::TaskStore;
use tempfile::TempDir;

#[test]
fn end_to_end_cli_full_lifecycle() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_basic_repo(&tmp);

    // 1. Typo suggestion (mutating command refused with suggestion; read-only autocorrects with warning)
    let (code, _, err) = invoke_cli(&repo_dir, &home, &["mrege"]);
    assert_eq!(code, 2);
    assert!(err.contains("did you mean `merge`?"), "got: {err}");
    let (code, _, err) = invoke_cli(&repo_dir, &home, &["lsti"]);
    assert_eq!(code, 1); // autocorrected to `list`, which fails because tasks isn't initialized yet
    assert!(
        err.contains("warning: subcommand `lsti` does not exist; using `list` instead."),
        "got: {err}"
    );

    // 2. Bootstrap orphan `refs/heads/tasks` with `.tasks.yml` and run `tasks init`
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let sig_env = test_sig_env();
    TaskStore::init(&opened, &env, "DEMO", None, &sig_env, false).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);
    drop(opened);
    let (code, out, err) = invoke_cli(&repo_dir, &home, &["init"]);
    assert_eq!(code, 0, "init failed: {err}");
    assert!(out.contains("tasks"), "got: {out}");

    // 3. `tasks create` (with forward slash in title!)
    let (code, out, err) = invoke_cli(
        &repo_dir,
        &home,
        &[
            "create",
            "Fix internal/git bug",
            "--body",
            "Repro steps here.",
        ],
    );
    assert_eq!(code, 0, "create failed: {err}");
    assert!(
        out.contains("DEMO-1 Fix internal\u{2215}git bug.md"),
        "got: {out}"
    );

    // 4. `tasks list` + `tasks show` + `tasks search`
    let (code, out, _) = invoke_cli(&repo_dir, &home, &["list"]);
    assert_eq!(code, 0);
    assert_eq!(out.trim(), "DEMO-1\topen\tFix internal/git bug");

    let (code, out, _) = invoke_cli(&repo_dir, &home, &["show", "1"]);
    assert_eq!(code, 0);
    assert!(out.contains("# DEMO-1: Fix internal/git bug") && out.contains("Repro steps here."));

    let (code, out, _) = invoke_cli(&repo_dir, &home, &["search", "INTERNAL/GIT"]);
    assert_eq!(code, 0);
    assert!(out.contains("DEMO-1"));

    // 5. `tasks edit` (rename + update description)
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &[
            "edit",
            "DEMO-1",
            "--title",
            "Port to Rust",
            "--body",
            "Updated details.",
        ],
    );
    assert_eq!(code, 0, "edit failed: {err}");
    let (code, out, _) = invoke_cli(&repo_dir, &home, &["show", "1"]);
    assert_eq!(code, 0);
    assert!(out.contains("# DEMO-1: Port to Rust") && out.contains("Updated details."));

    // 6. `tasks comment`
    let (code, _, err) = invoke_cli(&repo_dir, &home, &["comment", "1", "--body", "Looks good!"]);
    assert_eq!(code, 0, "comment failed: {err}");
    let (code, out, _) = invoke_cli(&repo_dir, &home, &["show", "1"]);
    assert_eq!(code, 0);
    assert!(out.contains("## Comment (") && out.contains("Looks good!"));

    // 7. `tasks store` (save & list artifact)
    let art = tmp.path().join("bench.txt");
    fs::write(&art, "42ms\n").unwrap();
    let (code, _, err) = invoke_cli(&repo_dir, &home, &["store", "1", art.to_str().unwrap()]);
    assert_eq!(code, 0, "store failed: {err}");
    let (code, out, _) = invoke_cli(&repo_dir, &home, &["store", "1"]);
    assert_eq!(code, 0);
    assert!(out.contains("storage/DEMO-1/bench.txt"), "got: {out}");

    // 8. Simulate work on task branch `refs/heads/task/demo-1`, merge via `tasks merge 1`, then `tasks cleanup --apply`!
    run_git(&repo_dir, &["branch", "task/demo-1", "main"]);
    let wt_dir = tmp.path().join("wt-demo-1");
    run_git(
        &repo_dir,
        &["worktree", "add", wt_dir.to_str().unwrap(), "task/demo-1"],
    );
    fs::write(wt_dir.join("feature.rs"), "pub fn ok() {}\n").unwrap();
    run_git(&wt_dir, &["add", "feature.rs"]);
    run_git(&wt_dir, &["commit", "-m", "implement feature"]);

    let (code, out, err) = invoke_cli(&repo_dir, &home, &["worktree", "1"]);
    assert_eq!(code, 0, "worktree failed: {err}");
    assert!(out.contains("wt-demo-1"), "got: {out}");

    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &["sh", "1", "--", "test", "-f", "feature.rs"],
    );
    assert_eq!(code, 0, "sh failed: {err}");

    // Wait for any sibling test's `fork()`->`execve()` window to close its
    // inherited `FD_CLOEXEC` copy of the lent shared `checkout-use` lock
    // before `merge` attempts its non-blocking exclusive worktree-removal lock.
    let lease_path = checkout_use_lock_path(&state_dir, "DEMO-1");
    drop(StateLock::acquire_with_timeout(&lease_path, Duration::from_secs(2)).unwrap());

    let (code, out, err) = invoke_cli(&repo_dir, &home, &["merge", "1"]);
    assert_eq!(code, 0, "merge failed: {err}");
    assert!(
        out.contains("DEMO-1 (Port to Rust) merged into local main."),
        "got: {out}"
    );
    assert!(
        repo_dir.join("feature.rs").exists(),
        "main checkout should have merged feature.rs"
    );
    assert!(
        !wt_dir.exists(),
        "clean task worktree should be removed after merge"
    );

    // Cleanup preview + apply removes the merged `task/demo-1` branch!
    let (code, out, err) = invoke_cli(&repo_dir, &home, &["cleanup"]);
    assert_eq!(code, 0, "cleanup preview failed: {err}");
    assert!(
        out.contains("Would remove branch task/demo-1"),
        "got: {out}"
    );
    let (code, out, err) = invoke_cli(&repo_dir, &home, &["cleanup", "--apply"]);
    assert_eq!(code, 0, "cleanup apply failed: {err}");
    assert!(out.contains("Removed branch task/demo-1"), "got: {out}");

    // 9. `tasks archive 1` & `tasks unarchive 1` & `tasks check`
    let (code, _, err) = invoke_cli(&repo_dir, &home, &["archive", "1"]);
    assert_eq!(code, 0, "archive failed: {err}");
    let (code, out, _) = invoke_cli(&repo_dir, &home, &["list", "all"]);
    assert_eq!(code, 0);
    assert!(
        out.trim().is_empty(),
        "archived task must be hidden by default: {out}"
    );
    let (code, out, _) = invoke_cli(&repo_dir, &home, &["list", "all", "--include-archived"]);
    assert_eq!(code, 0);
    assert!(out.contains("Port to Rust (archived)"), "got: {out}");

    let (code, _, err) = invoke_cli(&repo_dir, &home, &["unarchive", "1"]);
    assert_eq!(code, 0, "unarchive failed: {err}");
    let (code, out, err) = invoke_cli(&repo_dir, &home, &["check"]);
    assert_eq!(code, 0, "check failed: {err}");
    assert_eq!(out.trim(), "Checked 1 task(s): OK");

    // 10. `tasks config` with XDG_CONFIG_HOME
    let xdg = tmp.path().join("xdg");
    fs::create_dir_all(xdg.join("tasks")).unwrap();
    fs::write(xdg.join("tasks/config.yml"), "terminal:\n  status: false\n").unwrap();
    let (code, out, err) = invoke(
        &repo_dir,
        &["config"],
        CliOpts {
            xdg: Some(&xdg),
            ..CliOpts::piped(&home)
        },
    );
    assert_eq!(code, 0, "config failed: {err}");
    assert_eq!(out, "terminal:\n  status: false\n");
}

#[test]
fn init_on_empty_orphan_tasks_branch_without_tasks_yml() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_basic_repo(&tmp);

    // Exact docs/usage/getting-started.md recipe: empty root commit on orphan refs/heads/tasks.
    let tree_oid = run_git_stdin(
        &repo_dir,
        &["hash-object", "-w", "-t", "tree", "--stdin"],
        b"",
    )
    .trim()
    .to_owned();
    let commit_oid = run_git(
        &repo_dir,
        &[
            "commit-tree",
            &tree_oid,
            "-m",
            "chore: initialize task store",
        ],
    )
    .trim()
    .to_owned();
    run_git(
        &repo_dir,
        &["update-ref", "refs/heads/tasks", &commit_oid, ""],
    );

    // 1. `tasks init` succeeds without `--prefix` even though `.tasks.yml` is not yet committed.
    let (code, out, err) = invoke_cli(&repo_dir, &home, &["init"]);
    assert_eq!(code, 0, "tasks init on empty orphan failed: {err}");
    assert_eq!(
        out.trim(),
        fs::canonicalize(repo_dir.join("tasks"))
            .unwrap()
            .display()
            .to_string(),
        "got: {out}"
    );
    assert!(repo_dir.join("tasks").is_dir());
    assert!(repo_dir.join("tasks/.git").is_file());

    // Primary repo stays clean because `/tasks/` was added to `.git/info/exclude`.
    assert!(
        run_git(&repo_dir, &["status", "--porcelain"])
            .trim()
            .is_empty(),
        "primary worktree should ignore /tasks/"
    );

    // 2. Running `tasks init` again is idempotent.
    let (code, _, err) = invoke_cli(&repo_dir, &home, &["init"]);
    assert_eq!(code, 0, "second tasks init failed: {err}");

    // 3. Committing `tasks/.tasks.yml` enables normal task creation and listing.
    fs::write(repo_dir.join("tasks/.tasks.yml"), "prefix: DEMO\n").unwrap();
    run_git(&repo_dir.join("tasks"), &["add", ".tasks.yml"]);
    run_git(
        &repo_dir.join("tasks"),
        &["commit", "-m", "chore: configure tasks"],
    );
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &["create", "First task", "--body", "Body"],
    );
    assert_eq!(code, 0, "create failed: {err}");
    let (code, out, _) = invoke_cli(&repo_dir, &home, &["list"]);
    assert_eq!(code, 0);
    assert!(out.contains("DEMO-1\topen\tFirst task"), "got: {out}");

    // 4. Non-orphan `refs/heads/tasks` without `.tasks.yml` is rejected by `tasks init`.
    let bad_tmp = TempDir::new().unwrap();
    let (bad_repo, bad_home) = init_basic_repo(&bad_tmp);
    run_git(&bad_repo, &["branch", "tasks", "main"]);
    let (code, _, err) = invoke_cli(&bad_repo, &bad_home, &["init"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("orphan"),
        "expected orphan history rejection, got: {err}"
    );
    assert!(!bad_repo.join("tasks").exists());
}

#[test]
fn init_rejects_undocumented_flags_and_uninitialized_repo_guidance() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_basic_repo(&tmp);

    // 1. Undocumented `--prefix` and `--default-target-branch` rejected with exit 2.
    for (flag, val) in [("--prefix", "FOO"), ("--default-target-branch", "develop")] {
        let (code, _, err) = invoke_cli(&repo_dir, &home, &["init", flag, val]);
        assert_eq!(code, 2, "init {flag} {val}: {err}");
        assert_eq!(err.trim(), format!("tasks: unrecognized argument: {flag}"));
    }

    // 2. Uninitialized repo emits Go's full manual fetch/orphan-branch guidance on init, list, show, check.
    for argv in [&["init"][..], &["list"][..], &["show"][..], &["check"][..]] {
        let (code, _, err) = invoke_cli(&repo_dir, &home, argv);
        assert_eq!(code, 1, "{argv:?}: {err}");
        assert!(
            err.contains("local refs/heads/tasks is missing; task initialization never probes or fetches remotes"),
            "{argv:?} got: {err}"
        );
        assert!(
            err.contains("git fetch REMOTE refs/heads/tasks:refs/heads/tasks"),
            "{argv:?} got: {err}"
        );
        assert!(
            err.contains("git update-ref refs/heads/tasks \"$commit\" \"\""),
            "{argv:?} got: {err}"
        );
        assert!(
            !err.contains("--prefix"),
            "{argv:?} must not contain stale --prefix hint: {err}"
        );
    }
}

#[test]
fn archive_query_tty_prompt_and_numbered_task_locking() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo(&tmp, "ARC");
    let env = clean_env(&home);

    for title in ["Task One", "Task Two", "Task Three"] {
        let (code, _, err) = invoke_cli(&repo_dir, &home, &["create", title, "--body", "Body"]);
        assert_eq!(code, 0, "{err}");
    }

    // 1. Non-TTY `archive --query` only previews and makes no changes.
    let (code, out, err) = invoke_cli(&repo_dir, &home, &["archive", "--query", "status:open"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("Tasks to archive (3):"), "got: {out}");
    assert!(
        out.contains("No changes made; confirmation requires a terminal."),
        "got: {out}"
    );

    // 2. TTY `archive --query` with "no\n" cancels without archiving.
    let mut tty_no = CliOpts::piped(&home);
    tty_no.stdin_is_tty = true;
    tty_no.stdout_is_tty = true;
    tty_no.stdin_data = Some(b"no\n");
    let (code, out, err) = invoke(&repo_dir, &["archive", "--query", "status:open"], tty_no);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("Archive these tasks? Type yes to confirm: "));
    assert!(
        out.contains("Archive cancelled; no changes made."),
        "got: {out}"
    );

    // 3. Numbered `tasks archive 1 2` holds `<prefix>-<n>.lock`: if task 2 is locked, NEITHER is archived!
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);
    let lock2 = StateLock::try_exclusive(&task_lock_path(&state_dir, "ARC", 2)).unwrap();
    let (code, _, err) = invoke_cli(&repo_dir, &home, &["archive", "1", "2"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("ARC-2 already has a running agent or task operation"),
        "got: {err}"
    );
    let (_, list_out, _) = invoke_cli(&repo_dir, &home, &["list"]);
    assert!(
        list_out.contains("ARC-1") && list_out.contains("ARC-2"),
        "neither task should be archived when one lock is held: {list_out}"
    );

    // 4. TTY `archive --query` with "yes\n" also respects `<prefix>-<n>.lock`!
    let mut tty_yes_locked = CliOpts::piped(&home);
    tty_yes_locked.stdin_is_tty = true;
    tty_yes_locked.stdout_is_tty = true;
    tty_yes_locked.stdin_data = Some(b"yes\n");
    let (code, _, err) = invoke(
        &repo_dir,
        &["archive", "--query", "status:open"],
        tty_yes_locked,
    );
    assert_eq!(code, 1);
    assert!(
        err.contains("ARC-2 already has a running agent or task operation"),
        "got: {err}"
    );
    drop(lock2);

    // 5. Duplicate task numbers rejected cleanly without self-deadlock (usage exit code 2).
    let (code, _, err) = invoke_cli(&repo_dir, &home, &["archive", "1", "1"]);
    assert_eq!(code, 2);
    assert!(err.contains("duplicate task number"), "got: {err}");

    // 6. TTY `archive --query` with "yes\n" archives all matching tasks in a single commit.
    let mut tty_yes = CliOpts::piped(&home);
    tty_yes.stdin_is_tty = true;
    tty_yes.stdout_is_tty = true;
    tty_yes.stdin_data = Some(b"yes\n");
    let (code, out, err) = invoke(&repo_dir, &["archive", "--query", "status:open"], tty_yes);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("Archived 3 task(s)."), "got: {out}");
    let (_, list_out, _) = invoke_cli(&repo_dir, &home, &["list"]);
    assert!(
        list_out.trim().is_empty(),
        "all 3 should be archived: {list_out}"
    );

    // 7. Query matching zero tasks prints message without prompting.
    let (code, out, err) = invoke_cli(&repo_dir, &home, &["archive", "--query", "status:open"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("No unarchived tasks match the query."),
        "got: {out}"
    );
}

#[test]
fn list_rejects_dual_status_and_verbose_includes_checkout_and_session() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo(&tmp, "LS");
    let env = clean_env(&home);

    let (code, _, err) = invoke_cli(&repo_dir, &home, &["create", "First", "--body", "Body"]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = invoke_cli(&repo_dir, &home, &["create", "Second", "--body", "Body"]);
    assert_eq!(code, 0, "{err}");

    // 1. Passing both positional status and `--status` is rejected with exit code 2.
    let (code, _, err) = invoke_cli(&repo_dir, &home, &["list", "open", "--status", "done"]);
    assert_eq!(
        code, 2,
        "expected usage error exit code 2, got {code}: {err}"
    );
    assert!(
        err.contains("mutually exclusive"),
        "expected mutual exclusion message, got: {err}"
    );

    // `search PATTERN --status open` still works!
    let (code, out, err) = invoke_cli(&repo_dir, &home, &["search", "First", "--status", "open"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("LS-1"));

    // 2. `--verbose` includes checkout and Pi session info in text and `--json`.
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);

    let wt1 = ensure_task_worktree(
        &opened,
        &env,
        &store,
        &store.read(1).unwrap(),
        None,
        &test_sig_env(),
    )
    .unwrap();
    let rec1 = prepare_pi_session(
        &state_dir,
        &repo_dir,
        &wt1,
        "refs/heads/task/ls-1",
        1,
        Some(&home),
        None,
    )
    .unwrap();
    // Task 2 has a worktree without a saved claim file.
    let wt2 = ensure_task_worktree(
        &opened,
        &env,
        &store,
        &store.read(2).unwrap(),
        None,
        &test_sig_env(),
    )
    .unwrap();

    let (code, out, err) = invoke_cli(&repo_dir, &home, &["list", "--verbose"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("  Worktree: .agent-worktrees/")
            && out.contains(&format!("; Pi session: {}", rec1.session_file)),
        "expected worktree and Pi session in verbose output, got:\n{out}"
    );
    let wt2_name = wt2.file_name().unwrap().to_str().unwrap();
    assert!(
        !out.contains(wt2_name),
        "task 2 without saved claim file must not fall back to worktree scanning in verbose output:\n{out}"
    );

    let (code, json_out, err) = invoke_cli(&repo_dir, &home, &["list", "--verbose", "--json"]);
    assert_eq!(code, 0, "{err}");
    let arr: serde_json::Value = serde_json::from_str(&json_out).unwrap();
    let act0 = &arr[0]["activity"][0];
    assert!(
        act0["worktree"]
            .as_str()
            .unwrap()
            .starts_with(".agent-worktrees/")
    );
    assert_eq!(act0["session"], rec1.session_file.as_str());
    assert_eq!(act0["session_id"], rec1.session_id.as_deref().unwrap());
}

#[test]
fn non_utf8_argv_returns_clean_exit_1_without_panic() {
    let tmp = TempDir::new().unwrap();

    // Non-UTF-8 value for --body
    let out = tasks_cmd(tmp.path(), tmp.path())
        .arg("create")
        .arg("Valid Title")
        .arg("--body")
        .arg(OsStr::from_bytes(b"invalid \xff utf8"))
        .output()
        .expect("run tasks");
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr, "tasks: task text must be UTF-8\n");
    assert!(out.stdout.is_empty());

    // Non-UTF-8 positional argument
    let out2 = tasks_cmd(tmp.path(), tmp.path())
        .arg(OsStr::from_bytes(b"\xfe\xff"))
        .output()
        .expect("run tasks");
    assert_eq!(out2.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&out2.stderr),
        "tasks: task text must be UTF-8\n"
    );
}

#[test]
fn body_file_supports_fifo_and_process_substitution_and_rejects_dir_and_oversized() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo(&tmp, "DEMO");

    // 1. Named pipe (FIFO) passed via --body-file succeeds.
    let fifo = tmp.path().join("task-body.fifo");
    make_fifo(&fifo);
    let writer = spawn_fifo_writer(&fifo, b"Description delivered via FIFO\n");
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &["create", "FIFO Task", "--body-file", fifo.to_str().unwrap()],
    );
    writer.finish().unwrap();
    assert_eq!(code, 0, "FIFO --body-file failed: {err}");
    let (code, show_out, show_err) = invoke_cli(&repo_dir, &home, &["show", "1", "--raw"]);
    assert_eq!(code, 0, "{show_err}");
    assert!(
        show_out.contains("Description delivered via FIFO"),
        "expected FIFO body in task, got:\n{show_out}"
    );

    // 2. Shell process substitution (<(...)) passed via --body-file succeeds.
    let ps_out = isolated_cmd("bash", &repo_dir, &home)
        .args([
            "-c",
            r#""$1" create "Proc Sub Task" --body-file <(printf 'From process substitution\n')"#,
            "bash",
            TASKS_BIN,
        ])
        .output()
        .expect("run bash process substitution");
    assert_eq!(
        ps_out.status.code(),
        Some(0),
        "process substitution --body-file failed: {}",
        String::from_utf8_lossy(&ps_out.stderr)
    );
    let (code, show2_out, show2_err) = invoke_cli(&repo_dir, &home, &["show", "2", "--raw"]);
    assert_eq!(code, 0, "{show2_err}");
    assert!(
        show2_out.contains("From process substitution"),
        "expected process substitution body in task, got:\n{show2_out}"
    );

    // 3. Directory passed to --body-file is rejected.
    let body_dir = tmp.path().join("body-dir");
    fs::create_dir(&body_dir).unwrap();
    let (code, _, dir_err) = invoke_cli(
        &repo_dir,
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

    // 4. --body-file exceeding 8 MiB is rejected with the byte limit.
    let huge_body = tmp.path().join("huge-body.txt");
    let oversized = vec![b'a'; (8 << 20) + 1];
    fs::write(&huge_body, &oversized).unwrap();
    let (code, _, huge_err) = invoke_cli(
        &repo_dir,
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

    // 5. --body-file - (stdin) exceeding 8 MiB is rejected with the same byte limit,
    //    both via CliContext stdin and via the tasks binary's real stdin stream.
    let mut oversized_stdin = CliOpts::piped(&home);
    oversized_stdin.stdin_data = Some(&oversized);
    let (code, _, stdin_err) = invoke(
        &repo_dir,
        &["create", "Huge Stdin Task", "--body-file", "-"],
        oversized_stdin,
    );
    assert_eq!(code, 1);
    assert!(
        stdin_err.contains("file exceeds maximum size of 8388608 bytes"),
        "expected 8 MiB limit error on stdin, got: {stdin_err}"
    );

    let mut oversized_comment_stdin = CliOpts::piped(&home);
    oversized_comment_stdin.stdin_data = Some(&oversized);
    let (code, _, comment_stdin_err) = invoke(
        &repo_dir,
        &["comment", "1", "--body-file", "-"],
        oversized_comment_stdin,
    );
    assert_eq!(code, 1);
    assert!(
        comment_stdin_err.contains("file exceeds maximum size of 8388608 bytes"),
        "expected 8 MiB limit error on comment stdin, got: {comment_stdin_err}"
    );

    let bin_out = tasks_cmd(&repo_dir, &home)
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

    // 6. --body-file - (stdin) at exactly 8 MiB succeeds.
    let exact_limit = vec![b'b'; 8 << 20];
    let mut exact_stdin = CliOpts::piped(&home);
    exact_stdin.stdin_data = Some(&exact_limit);
    let (code, _, exact_err) = invoke(
        &repo_dir,
        &["create", "Exact Limit Stdin Task", "--body-file", "-"],
        exact_stdin,
    );
    assert_eq!(code, 0, "exact 8 MiB stdin failed: {exact_err}");
}

#[test]
fn help_trailing_option_validation_version_guard_and_hidden_help() {
    let tmp = TempDir::new().unwrap();
    let non_repo = tmp.path();

    // 1. Every command (all 25) rejects `--help --bogus` and `-h --bogus` with exit 2.
    for spec in tasks::cli::args::all_commands() {
        for help_flag in ["--help", "-h"] {
            let (code, out, err) =
                invoke_cli(non_repo, tmp.path(), &[spec.name, help_flag, "--bogus"]);
            assert_eq!(
                code, 2,
                "{} {help_flag} --bogus should exit 2 (out={out:?}, err={err:?})",
                spec.name
            );
            assert!(
                err.contains("unrecognized argument: --bogus"),
                "{} {help_flag} --bogus err={err:?}",
                spec.name
            );
            assert!(
                out.is_empty(),
                "{} {help_flag} --bogus should not print help to stdout: {out:?}",
                spec.name
            );
        }
    }

    // 2. Typo-corrected `lsti --help --bogus` fails with exit 2 and emits NO correction warning.
    let (code, out, err) = invoke_cli(non_repo, tmp.path(), &["lsti", "--help", "--bogus"]);
    assert_eq!(code, 2);
    assert!(out.is_empty(), "got stdout: {out:?}");
    assert!(err.contains("unrecognized argument: --bogus"), "got: {err}");
    assert!(
        !err.contains("warning: subcommand"),
        "must not emit autocorrect warning on parse failure: {err}"
    );

    // 3. Valid typo-corrected `lsti --help` warns and prints `list` help (exit 0).
    let (code, out, err) = invoke_cli(non_repo, tmp.path(), &["lsti", "--help"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        err.contains("warning: subcommand `lsti` does not exist; using `list` instead."),
        "got: {err}"
    );
    assert!(out.starts_with("Usage: tasks list "), "got: {out}");

    // 4. `clenaup --apply --help` prints help before auto-correct restriction check (matches Go).
    let (code, out, err) = invoke_cli(non_repo, tmp.path(), &["clenaup", "--apply", "--help"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.starts_with("Usage: tasks cleanup "), "got: {out}");

    // 5. Top-level `--version` only dispatches when it is the sole argument.
    let (code, out, err) = invoke_cli(non_repo, tmp.path(), &["--version"]);
    assert_eq!(code, 0, "{err}");
    assert!(!out.trim().is_empty());

    for bad_ver in [&["--version", "extra"][..], &["--version", "--help"][..]] {
        let (code, out, err) = invoke_cli(non_repo, tmp.path(), bad_ver);
        assert_eq!(code, 2, "for {bad_ver:?}, got out={out:?}, err={err:?}");
        assert_eq!(err.trim(), "tasks: unknown command: --version");
        assert!(out.is_empty());
    }

    // 6. Hidden command `--help` / `-h` falls back to general help; `help __run-detached` exits 2.
    for help_flag in ["--help", "-h"] {
        let (code, out, err) = invoke_cli(non_repo, tmp.path(), &["__run-detached", help_flag]);
        assert_eq!(code, 0, "{err}");
        assert!(
            out.starts_with("Usage: tasks [COMMAND]\n"),
            "expected general help for __run-detached {help_flag}, got: {out}"
        );
        assert!(!out.contains("__run-detached"));
    }
    let (code, _, err) = invoke_cli(non_repo, tmp.path(), &["help", "__run-detached"]);
    assert_eq!(code, 2);
    assert_eq!(err.trim(), "tasks: unknown command: __run-detached");
}

const NUMBERED_CMDS: &[&str] = &[
    "archive",
    "unarchive",
    "close",
    "comment",
    "edit",
    "merge",
    "pi",
    "run",
    "sh",
    "show",
    "store",
    "tail",
    "worktree",
    "cleanup",
];

#[test]
fn parse_time_validation_exits_2_before_repo_discovery() {
    let tmp = TempDir::new().unwrap();
    let non_repo = tmp.path();

    // 1. Invalid ticket numbers exit 2 BEFORE repo discovery across all 14 numbered commands.
    let bad_numbers = [
        "0",
        "-1",
        "abc",
        "01",
        "+1",
        "9223372036854775808",
        "99999999999999999999",
    ];
    for &cmd in NUMBERED_CMDS {
        for bad in bad_numbers {
            let argv: Vec<&str> = if cmd == "sh" {
                vec![cmd, bad, "/bin/true"]
            } else {
                vec![cmd, bad]
            };
            let (code, _, err) = invoke_cli(non_repo, tmp.path(), &argv);
            assert_eq!(
                code, 2,
                "{argv:?} outside repo must exit 2 before open_repo, got err={err:?}"
            );
            assert!(
                err.contains("positive ticket number")
                    || err.contains("exceeds supported integer range"),
                "unexpected error for {argv:?}: {err}"
            );
        }
    }

    // Typo-corrected invalid number emits NO autocorrect warning.
    for argv in [
        &["sohw", "0"][..],
        &["arcihve", "-1"][..],
        &["taill", "abc"][..],
    ] {
        let (code, _, err) = invoke_cli(non_repo, tmp.path(), argv);
        assert_eq!(code, 2, "{argv:?}: {err}");
        assert!(
            !err.contains("warning: subcommand"),
            "must not warn before validation for {argv:?}: {err}"
        );
    }

    // 2. `--query` syntax & validation exit 2 BEFORE repo discovery for list, search, archive.
    for argv in [
        &["list", "--query", ""][..],
        &["list", "--query", "status:bogus"][..],
        &["search", "foo", "-q", "((("][..],
        &["archive", "--query", "updated:notadate"][..],
        &["lsti", "--query", "status:bogus"][..],
    ] {
        let (code, _, err) = invoke_cli(non_repo, tmp.path(), argv);
        assert_eq!(code, 2, "{argv:?}: {err}");
        assert!(
            !err.contains("warning: subcommand"),
            "must not warn before query validation for {argv:?}: {err}"
        );
    }

    // 3. Empty literal pattern `tasks search ""` exits 2 before repo discovery.
    let (code, _, err) = invoke_cli(non_repo, tmp.path(), &["search", ""]);
    assert_eq!(code, 2);
    assert_eq!(
        err.trim(),
        "tasks: `tasks search` requires a nonempty literal title pattern (PATTERN)"
    );

    // 4. Task-reference titles in `tasks go` exit 2 before repo discovery.
    for (title, expected_substr) in [
        ("13", "use `tasks run 13` instead"),
        ("TASK-13", "use `tasks run 13` instead"),
        ("013", "use `tasks run 13` instead"),
        ("  13  ", "use `tasks run 13` instead"),
        (
            "0",
            "use `tasks run NUMBER` with a valid positive task number",
        ),
        (
            "TASK-0",
            "use `tasks run NUMBER` with a valid positive task number",
        ),
        (
            "99999999999999999999",
            "use `tasks run NUMBER` with a valid positive task number",
        ),
    ] {
        let (code, _, err) = invoke_cli(non_repo, tmp.path(), &["go", title]);
        assert_eq!(code, 2, "go {title:?}: {err}");
        assert!(
            err.contains(expected_substr),
            "go {title:?} expected {expected_substr:?}, got: {err}"
        );
    }

    // 5. Empty command for `sh` and empty `--worktree` across sh/merge/pi/run exit 2 before repo discovery.
    for argv in [&["sh", "1", ""][..], &["sh", "1", "--", ""][..]] {
        let (code, _, err) = invoke_cli(non_repo, tmp.path(), argv);
        assert_eq!(code, 2, "{argv:?}: {err}");
        assert_eq!(err.trim(), "tasks: command must not be empty");
    }
    for argv in [
        &["sh", "--worktree=", "1", "/bin/pwd"][..],
        &["merge", "--worktree="][..],
        &["pi", "1", "--worktree="][..],
        &["run", "1", "--worktree="][..],
    ] {
        let (code, _, err) = invoke_cli(non_repo, tmp.path(), argv);
        assert_eq!(code, 2, "{argv:?}: {err}");
        assert_eq!(err.trim(), "tasks: --worktree requires a nonempty path");
    }

    // 6. `run` multi-task validation exits 2 before repo discovery.
    let (code, _, err) = invoke_cli(non_repo, tmp.path(), &["run", "1", "2", "--no-merge"]);
    assert_eq!(code, 2);
    assert!(
        err.contains("--no-merge cannot be used with multiple task numbers"),
        "got: {err}"
    );
    for argv in [
        &["run", "1", "2", "--worktree", "/tmp/wt"][..],
        &["run", "1", "2", "--parallel", "--worktree", "/tmp/wt"][..],
    ] {
        let (code, _, err) = invoke_cli(non_repo, tmp.path(), argv);
        assert_eq!(code, 2, "{argv:?}: {err}");
        assert_eq!(
            err.trim(),
            "tasks: --worktree cannot be used with multiple task numbers"
        );
    }
}

#[test]
fn wrong_prefix_duplicate_numbers_and_empty_status_normalization() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo(&tmp, "DEMO");
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &["create", "First open task", "--body", "Body"],
    );
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &["create", "Second closed task", "--body", "Body"],
    );
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = invoke_cli(&repo_dir, &home, &["close", "2", "--body", "Done"]);
    assert_eq!(code, 0, "{err}");

    // 1. Wrong prefix exits 2 across all numbered commands.
    for &cmd in NUMBERED_CMDS {
        let argv: Vec<&str> = if cmd == "sh" {
            vec![cmd, "OTHER-1", "/bin/true"]
        } else {
            vec![cmd, "OTHER-1"]
        };
        let (code, _, err) = invoke_cli(&repo_dir, &home, &argv);
        assert_eq!(code, 2, "{argv:?}: {err}");
        assert_eq!(
            err.trim(),
            "tasks: unexpected task prefix OTHER; use DEMO-1 or 1",
            "wrong prefix wording for {argv:?}"
        );
    }

    // 2. Duplicate numbers exit 2 across archive/unarchive/run.
    for argv in [
        &["archive", "1", "1"][..],
        &["archive", "DEMO-1", "1"][..],
        &["unarchive", "1", "1"][..],
        &["run", "1", "1"][..],
        &["run", "1", "1", "--parallel"][..],
        &["run", "1", "1", "--background"][..],
        &["run", "1", "1", "--parallel", "--background"][..],
        &["run", "DEMO-1", "1"][..],
    ] {
        let (code, _, err) = invoke_cli(&repo_dir, &home, argv);
        assert_eq!(code, 2, "{argv:?}: {err}");
        assert_eq!(err.trim(), "tasks: duplicate task number: DEMO-1");
    }

    // 3. Single-task `run 1 --parallel --worktree <p>` is allowed (does NOT fail with cannot-combine).
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &["run", "1", "--parallel", "--worktree", "/nonexistent/wt"],
    );
    assert_ne!(
        code, 2,
        "single-task run --parallel --worktree must not be a usage error: {err}"
    );
    assert!(
        !err.contains("cannot combine --parallel with --worktree"),
        "got: {err}"
    );

    // 4. Empty `--status ""` and `list ""` normalize to omitted/default.
    let (code, out_pos, err) = invoke_cli(&repo_dir, &home, &["list", ""]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out_pos.contains("DEMO-1\topen\tFirst open task"),
        "{out_pos}"
    );
    assert!(
        !out_pos.contains("DEMO-2"),
        "default list hides closed: {out_pos}"
    );

    let (code, out_opt, err) = invoke_cli(&repo_dir, &home, &["list", "--status", ""]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out_opt, out_pos);

    let (code, out_search, err) = invoke_cli(&repo_dir, &home, &["search", "task", "--status", ""]);
    assert_eq!(code, 0, "{err}");
    assert!(out_search.contains("DEMO-1"), "{out_search}");
    assert!(
        out_search.contains("DEMO-2\tclosed\tSecond closed task"),
        "search --status '' should default to all statuses: {out_search}"
    );

    let (code, _, err) = invoke_cli(&repo_dir, &home, &["list", "", "--status", ""]);
    assert_eq!(code, 2);
    assert!(
        err.contains("positional status and --status are mutually exclusive"),
        "got: {err}"
    );
}

#[test]
fn autocorrected_archive_confirmation_guard_piped_and_pty() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo(&tmp, "ARC");

    for title in ["Task One", "Task Two", "Task Three"] {
        let (code, _, err) = invoke_cli(&repo_dir, &home, &["create", title, "--body", "Body"]);
        assert_eq!(code, 0, "{err}");
    }

    // 1. Piped `tasks arcihve 1` refuses without a terminal and leaves task 1 unarchived.
    let (code, out, err) = invoke_cli(&repo_dir, &home, &["arcihve", "1"]);
    assert_eq!(code, 1);
    assert!(out.is_empty(), "got stdout: {out:?}");
    assert!(
        err.contains("warning: subcommand `arcihve` does not exist; using `archive` instead."),
        "got: {err}"
    );
    assert!(
        err.contains("tasks: confirmation requires a terminal; use `tasks archive` explicitly"),
        "got: {err}"
    );
    let (_, list_out, _) = invoke_cli(&repo_dir, &home, &["list"]);
    assert!(list_out.contains("ARC-1"), "ARC-1 must remain unarchived");

    // 2. Wrong prefix on autocorrected `arcihve OTHER-1` exits 2 before terminal check.
    let (code, _, err) = invoke_cli(&repo_dir, &home, &["arcihve", "OTHER-1"]);
    assert_eq!(code, 2);
    assert!(
        err.contains("tasks: unexpected task prefix OTHER; use ARC-1 or 1"),
        "got: {err}"
    );

    // 3. TTY `tasks arcihve 1` cancelled with "no\n" prints prompt & cancel, leaves ARC-1 unarchived.
    let mut tty_no = CliOpts::piped(&home);
    tty_no.stdin_is_tty = true;
    tty_no.stdout_is_tty = true;
    tty_no.stdin_data = Some(b"no\n");
    let (code, out, err) = invoke(&repo_dir, &["arcihve", "1"], tty_no);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("Archive ARC-1? Type yes to confirm: "),
        "got: {out}"
    );
    assert!(
        out.contains("Archive cancelled; no changes made."),
        "got: {out}"
    );
    let (_, list_out, _) = invoke_cli(&repo_dir, &home, &["list"]);
    assert!(list_out.contains("ARC-1"), "ARC-1 must remain unarchived");

    // 4. Real PTY test of `tasks arcihve 1` with "yes\n" archives ARC-1.
    let (pty_code, pty_out) = run_tasks_pty_prompt(
        &repo_dir,
        &home,
        &["arcihve", "1"],
        PtyRunConfig {
            disable_onlcr: false,
            extra_env: &[("NO_COLOR", "1")],
            ..PtyRunConfig::default()
        },
        b"Type yes to confirm: ",
        b"yes\n",
    );
    assert_eq!(pty_code, 0, "real PTY arcihve 1 failed:\n{pty_out}");
    assert!(
        pty_out.contains("Archive ARC-1? Type yes to confirm:"),
        "got: {pty_out}"
    );
    let (_, list_out, _) = invoke_cli(&repo_dir, &home, &["list"]);
    assert!(
        !list_out.contains("ARC-1"),
        "ARC-1 should now be archived: {list_out}"
    );

    // 5. TTY `tasks arcihve 2 3` lists both IDs in the confirmation prompt.
    let mut tty_yes = CliOpts::piped(&home);
    tty_yes.stdin_is_tty = true;
    tty_yes.stdout_is_tty = true;
    tty_yes.stdin_data = Some(b"yes\n");
    let (code, out, err) = invoke(&repo_dir, &["arcihve", "2", "3"], tty_yes);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("Archive ARC-2, ARC-3? Type yes to confirm: "),
        "got: {out}"
    );
    let (_, list_out, _) = invoke_cli(&repo_dir, &home, &["list"]);
    assert!(
        list_out.trim().is_empty(),
        "all 3 tasks should be archived: {list_out}"
    );
}

#[test]
fn piped_vs_pty_stderr_sanitization() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo(&tmp, "IO");

    // Piped stderr preserves raw escape sequences; PTY stderr strips them.
    let ansi_cmd = "\x1b[31mbadcmd\x1b[0m";
    let ansi_flag = "--\x1b[31mbogus\x1b[0m";

    let (code, _, piped_err) = invoke_cli(&repo_dir, &home, &[ansi_cmd]);
    assert_eq!(code, 2);
    assert_eq!(
        piped_err,
        format!("tasks: unknown command: {ansi_cmd}\n"),
        "piped stderr must preserve raw bytes"
    );

    let tty_stderr_opts = || {
        let mut o = CliOpts::piped(&home);
        o.stderr_is_tty = true;
        o
    };
    let (code, _, tty_err) = invoke(&repo_dir, &[ansi_cmd], tty_stderr_opts());
    assert_eq!(code, 2);
    assert_eq!(
        tty_err, "tasks: unknown command: badcmd\n",
        "TTY stderr must strip escape sequences"
    );

    let (code, _, piped_flag_err) = invoke_cli(&repo_dir, &home, &["list", ansi_flag]);
    assert_eq!(code, 2);
    assert_eq!(
        piped_flag_err,
        format!("tasks: unrecognized argument: {ansi_flag}\n")
    );

    let (code, _, tty_flag_err) = invoke(&repo_dir, &["list", ansi_flag], tty_stderr_opts());
    assert_eq!(code, 2);
    assert_eq!(tty_flag_err, "tasks: unrecognized argument: --bogus\n");

    // Verify real binary piped vs real PTY stderr sanitization as well.
    let piped_out = tasks_cmd(&repo_dir, &home)
        .arg(ansi_cmd)
        .output()
        .expect("spawn tasks");
    assert_eq!(piped_out.status.code(), Some(2));
    assert_eq!(
        String::from_utf8_lossy(&piped_out.stderr),
        format!("tasks: unknown command: {ansi_cmd}\n")
    );
    let (pty_code, pty_output) = run_tasks_pty_combined(
        &repo_dir,
        &home,
        &[ansi_cmd],
        PtyRunConfig {
            disable_onlcr: false,
            extra_env: &[("NO_COLOR", "1")],
            ..PtyRunConfig::default()
        },
    );
    assert_eq!(pty_code, 2);
    assert!(
        pty_output.contains("tasks: unknown command: badcmd"),
        "PTY output should strip ANSI from command name: {pty_output:?}"
    );
    assert!(
        !pty_output.contains("\x1b[31m"),
        "PTY output must not contain raw red SGR escape: {pty_output:?}"
    );
}

#[test]
fn stdout_write_error_propagation_in_process_and_closed_pipe() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo(&tmp, "IO");
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &["create", "Sample task", "--body", "Body"],
    );
    assert_eq!(code, 0, "{err}");

    // 1. Stdout write error propagation (BrokenPipe & WriteZero) across commands in-process.
    struct FailingWriter(std::io::ErrorKind);
    impl std::io::Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(self.0, "simulated stdout failure"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::new(
                self.0,
                "simulated stdout flush failure",
            ))
        }
    }

    let xdg = tmp.path().join("xdg");
    fs::create_dir_all(xdg.join("tasks")).unwrap();
    fs::write(
        xdg.join("tasks/config.yml"),
        "models:\n  aliases:\n    fast: openai/gpt-4o\n",
    )
    .unwrap();

    for argv in [
        &["--version"][..],
        &["version"][..],
        &["--help"][..],
        &["help"][..],
        &["list", "--help"][..],
        &["__run-detached", "--help"][..],
        &["config"][..],
        &["show", "1"][..],
        &["list"][..],
        &["search", "Sample"][..],
        &["check"][..],
        &["status"][..],
        &["init"][..],
        &[][..],
    ] {
        for kind in [
            std::io::ErrorKind::BrokenPipe,
            std::io::ErrorKind::WriteZero,
        ] {
            let mut stdin = Cursor::new(Vec::<u8>::new());
            let mut stdout = FailingWriter(kind);
            let mut stderr = Vec::<u8>::new();
            let mut ctx = CliContext {
                cwd: repo_dir.clone(),
                env: clean_env(&home),
                sig_env: test_sig_env(),
                xdg_config_home: Some(xdg.clone()),
                pi_coding_agent_dir: None,
                stdin_is_tty: false,
                stdout_is_tty: false,
                stderr_is_tty: false,
                stdout_columns: 0,
                stderr_columns: 0,
                tmux: None,
                term: Some("xterm-256color".to_string()),
                no_color: None,
                terminal_status_env: None,
                stdin: Some(&mut stdin),
                stdout: &mut stdout,
                stderr: &mut stderr,
                detached_ready_file: None,
            };
            let args: Vec<String> = argv.iter().map(|s| (*s).to_string()).collect();
            let code = run_cli(&args, &mut ctx);
            let err_str = String::from_utf8_lossy(&stderr);
            assert_eq!(
                code, 1,
                "{argv:?} ({kind:?}) must propagate stdout write error as exit 1, got err={err_str:?}"
            );
            assert!(
                err_str.contains("tasks:") && err_str.contains("simulated stdout"),
                "{argv:?} ({kind:?}) expected stdout error on stderr, got: {err_str:?}"
            );
        }
    }

    // 2. Real compiled binary with closed stdout pipe returns exit 1 with broken pipe on stderr.
    for argv in [&["--version"][..], &["--help"][..], &["show", "1"][..]] {
        let (read_pipe, write_pipe) = std::io::pipe().expect("create stdout pipe");
        // Close read end immediately so any write to the write end fails with EPIPE.
        drop(read_pipe);
        let out = tasks_cmd(&repo_dir, &home)
            .args(argv)
            .stdout(std::process::Stdio::from(write_pipe))
            .stderr(std::process::Stdio::piped())
            .output()
            .expect("spawn tasks with closed stdout pipe");
        let err_str = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(1),
            "binary {argv:?} with closed stdout pipe should exit 1, stderr={err_str:?}"
        );
        assert!(
            err_str.to_ascii_lowercase().contains("broken pipe"),
            "binary {argv:?} expected broken pipe on stderr, got: {err_str:?}"
        );
    }
}

#[test]
fn help_usage_exit_codes_and_mutating_typo_refusal() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo_with(&tmp, "DEMO", None, false);
    let (code, out, err) = invoke_cli(&repo, &home, &["init"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        out.trim(),
        fs::canonicalize(repo.join("tasks"))
            .unwrap()
            .display()
            .to_string()
    );

    // `help <unknown>` exits 2.
    let (code, _, err) = invoke_cli(&repo, &home, &["help", "unknowncmd"]);
    assert_eq!(code, 2);
    assert_eq!(err.trim(), "tasks: unknown command: unknowncmd");

    // `help comment` and `help close` retain 2-space option indentation and full editor note.
    for cmd in ["comment", "close"] {
        let (code, out, _) = invoke_cli(&repo, &home, &["help", cmd]);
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
    let (code, out, _) = invoke_cli(&repo, &home, &["help", "go"]);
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

    let (code, out, _) = invoke_cli(&repo, &home, &["help", "create"]);
    assert_eq!(code, 0);
    assert!(
        out.contains("Without --body or --body-file, open your editor in an interactive terminal."),
        "{out}"
    );

    let (code, out, _) = invoke_cli(&repo, &home, &["help", "archive"]);
    assert_eq!(code, 0);
    assert!(
        out.contains("Use `tasks unarchive NUMBER [NUMBER ...]` to restore tickets."),
        "{out}"
    );

    let (code, out, _) = invoke_cli(&repo, &home, &["help", "list"]);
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

    // General help and `search --help` leave standalone flags unquoted.
    let (code, out, _) = invoke_cli(&repo, &home, &["--help"]);
    assert_eq!(code, 0);
    assert!(
        out.contains("Use --topic BRANCH with create or go to target another branch.\n"),
        "{out}"
    );
    assert!(!out.contains("`--topic BRANCH`"), "{out}");

    let (code, out, _) = invoke_cli(&repo, &home, &["search", "--help"]);
    assert_eq!(code, 0);
    assert!(
        out.contains("put -- before it (for example, `tasks search -- \"-draft\"`).\n"),
        "{out}"
    );
    assert!(!out.contains("`--`"), "{out}");

    // `status --help` and `st --help` document the partial-output exit-1 contract.
    for cmd in ["status", "st"] {
        let (code, out, _) = invoke_cli(&repo, &home, &[cmd, "--help"]);
        assert_eq!(code, 0);
        assert!(
            out.contains(
                "If any task or state files are invalid, valid results still appear on standard\noutput, errors go to standard error, and the command exits with status 1."
            ),
            "{cmd} --help: {out}"
        );
    }

    // Distinct usage error wording assertions (exit 2).
    let (code, _, err) = invoke_cli(&repo, &home, &["list", "bogus"]);
    assert_eq!(code, 2);
    assert_eq!(err.trim(), "tasks: invalid status: bogus");

    let (code, _, err) = invoke_cli(&repo, &home, &["search"]);
    assert_eq!(code, 2);
    assert_eq!(
        err.trim(),
        "tasks: `tasks search` requires one literal title pattern (PATTERN)"
    );

    let (code, _, err) = invoke_cli(&repo, &home, &["sh", "1"]);
    assert_eq!(code, 2);
    assert_eq!(
        err.trim(),
        "tasks: `tasks sh` expects a task number and a command"
    );

    let (code, _, err) = invoke_cli(&repo, &home, &["config", "extra"]);
    assert_eq!(code, 2);
    assert_eq!(
        err.trim(),
        "tasks: `tasks config` expects 0 positional argument(s)"
    );

    // Flag-gated mutating typo (`cleanup --apply`) refuses with exit 2.
    let (code, _, err) = invoke_cli(&repo, &home, &["clenaup", "--apply"]);
    assert_eq!(code, 2);
    assert_eq!(
        err.trim(),
        "tasks: subcommand `clenaup` does not exist; did you mean `cleanup`?"
    );
}

#[test]
fn show_archived_missing_diagnostics_and_check_multi_errors() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo_with(&tmp, "DEMO", None, false);
    let (code, _, err) = invoke_cli(&repo, &home, &["init"]);
    assert_eq!(code, 0, "{err}");

    // Empty `show` diagnostic.
    let (code, _, err) = invoke_cli(&repo, &home, &["show"]);
    assert_eq!(code, 1);
    assert_eq!(err.trim(), "tasks: no tasks in the shared store");

    // Non-TTY create/comment/close without --body fail closed.
    let (code, _, err) = invoke_cli(&repo, &home, &["create", "No body"]);
    assert_eq!(code, 1);
    assert_eq!(
        err.trim(),
        "tasks: --body or --body-file is required outside an interactive terminal (use `--body-file -` for stdin)"
    );

    let (code, _, err) = invoke_cli(&repo, &home, &["create", "First", "--body", "Body"]);
    assert_eq!(code, 0, "{err}");

    for cmd in ["comment", "close"] {
        let (code, _, err) = invoke_cli(&repo, &home, &[cmd, "1"]);
        assert_eq!(code, 1);
        assert_eq!(
            err.trim(),
            "tasks: --body or --body-file is required outside an interactive terminal (use `--body-file -` for stdin)"
        );
    }

    // `worktree` on missing task exits 1; `sh` / `tail` / `merge` missing diagnostics.
    let (code, _, err) = invoke_cli(&repo, &home, &["worktree", "99"]);
    assert_eq!(code, 1);
    assert!(err.contains("DEMO-99"), "{err}");

    let (code, _, err) = invoke_cli(&repo, &home, &["sh", "1", "true"]);
    assert_eq!(code, 1);
    assert_eq!(err.trim(), "tasks: no checkout for DEMO-1");

    let (code, _, err) = invoke_cli(&repo, &home, &["tail", "1"]);
    assert_eq!(code, 1);
    assert_eq!(err.trim(), "tasks: no saved Pi session for DEMO-1");

    let (code, _, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 1);
    assert_eq!(
        err.trim(),
        "tasks: no implementation branch for DEMO-1; use `tasks run 1`"
    );

    // Archived `show`: prepends blockquote notice normally; prints notice to stderr with `--raw`.
    let (code, _, err) = invoke_cli(&repo, &home, &["archive", "1"]);
    assert_eq!(code, 0, "{err}");

    let (code, out, err) = invoke_cli(&repo, &home, &["show", "1"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.starts_with("> DEMO-1 is archived.\n\n# DEMO-1: First\n"),
        "{out:?}"
    );
    assert!(err.is_empty());

    let (code, out, err) = invoke_cli(&repo, &home, &["show", "1", "--raw"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.starts_with("# DEMO-1: First\n"), "{out:?}");
    assert_eq!(err.trim(), "DEMO-1 is archived.");

    let (code, _, err) = invoke_cli(&repo, &home, &["unarchive", "1"]);
    assert_eq!(code, 0, "{err}");

    // `check` reports ALL malformed files with full paths in one pass.
    let td = repo.join("tasks");
    fs::write(
        td.join("DEMO-2 Bad status.md"),
        "# DEMO-2: Bad status\n\nStatus: bogus\n",
    )
    .unwrap();
    fs::write(
        td.join("DEMO-3 Bad heading.md"),
        "# DEMO-99: Bad heading\n\nStatus: open\n",
    )
    .unwrap();
    run_git(&td, &["add", "."]);
    run_git(&td, &["commit", "-m", "add malformed tickets"]);

    let (code, _, err) = invoke_cli(&repo, &home, &["check"]);
    assert_eq!(code, 1);
    let canon_td = fs::canonicalize(&td).unwrap();
    assert!(
        err.contains(&format!("{}/DEMO-2 Bad status.md:", canon_td.display()))
            && err.contains(&format!("{}/DEMO-3 Bad heading.md:", canon_td.display())),
        "expected both full-path errors, got: {err:?}"
    );
}
