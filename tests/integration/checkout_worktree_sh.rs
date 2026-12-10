use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use crate::common::{PidGuard, pid_alive, send_signal};
use crate::fixtures::{
    CliOpts, PtyRunConfig, clean_env, init_tasks_repo, invoke_cli, invoke_cli_with, read_pid_file,
    run_git, run_tasks_stdout_pty, tasks_cmd, test_sig_env, wait_until, write_executable,
};

use tasks::cli::workflow::{
    TaskSessionRecord, apply_cleanup, checkout_use_lock_path, ensure_task_worktree, find_checkout,
    run_cleanup, task_lock_path, write_task_session,
};
use tasks::discovery::{OpenHooks, open_fail_closed};
use tasks::state::{LockError, StateLock, probe_any_lock_held, repo_state_dir};
use tasks::store::TaskStore;
use tasks::terminal::Presentation;
use tempfile::TempDir;

fn create_task(repo_dir: &Path, home: &Path, title: &str) {
    let (code, _, err) = invoke_cli(repo_dir, home, &["create", title, "--body", "Task body"]);
    assert_eq!(code, 0, "create failed: {err}");
}

fn run_tasks_bin(
    cwd: &Path,
    home: &Path,
    extra_env: &[(&str, &str)],
    args: &[&str],
) -> std::process::Output {
    let mut cmd = tasks_cmd(cwd, home);
    cmd.env("TASKS_TERMINAL_STATUS", "off").args(args);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output().expect("run tasks binary")
}

#[test]
fn primary_checkout_detection_and_bare_in_dot_git() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo(&tmp, "EX");
    create_task(&repo_dir, &home, "Primary task");
    create_task(&repo_dir, &home, "Linked task");

    // Check out task/ex-1 directly in the primary worktree, and create a linked worktree for task 2.
    run_git(&repo_dir, &["checkout", "-b", "task/ex-1"]);
    let exclude_path = repo_dir.join(".git/info/exclude");
    let mut exclude = fs::read_to_string(&exclude_path).unwrap_or_default();
    if !exclude.ends_with('\n') && !exclude.is_empty() {
        exclude.push('\n');
    }
    exclude.push_str(".agent-worktrees/\n");
    fs::write(&exclude_path, exclude).unwrap();
    let linked2 = repo_dir.join(".agent-worktrees").join("ex-2-linked");
    fs::create_dir_all(linked2.parent().unwrap()).unwrap();
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "task/ex-2",
            linked2.to_str().unwrap(),
        ],
    );

    // 1. `tasks worktree 1` detects primary checkout from both primary and linked worktree.
    let (code, out, err) = invoke_cli(&repo_dir, &home, &["worktree", "1"]);
    assert_eq!(code, 0, "worktree from primary failed: {err}");
    assert_eq!(out.trim(), ".");

    let (code, out, err) = invoke_cli(&linked2, &home, &["worktree", "1"]);
    assert_eq!(code, 0, "worktree from linked failed: {err}");
    assert_eq!(out.trim(), "../..");

    // 2. `tasks sh 1` runs in primary checkout (both implicit and explicit `--worktree`).
    let sh_out = run_tasks_bin(&linked2, &home, &[], &["sh", "1", "/bin/pwd", "-P"]);
    assert!(
        sh_out.status.success(),
        "sh implicit primary failed: {}",
        String::from_utf8_lossy(&sh_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&sh_out.stdout).trim(),
        repo_dir.to_string_lossy()
    );

    let sh_out = run_tasks_bin(
        &linked2,
        &home,
        &[],
        &["sh", "--worktree", "../..", "1", "/bin/pwd", "-P"],
    );
    assert!(
        sh_out.status.success(),
        "sh explicit primary failed: {}",
        String::from_utf8_lossy(&sh_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&sh_out.stdout).trim(),
        repo_dir.to_string_lossy()
    );

    // 3. `tasks run 1` rejects primary checkout even when primary is on task/ex-1.
    let bin_dir = tmp.path().join("mock-bin");
    fs::create_dir_all(&bin_dir).unwrap();
    write_executable(&bin_dir.join("pi"), "#!/bin/sh\nexit 0\n");
    let path_env = format!("{}:/usr/bin:/bin", bin_dir.display());
    let run_out = run_tasks_bin(&repo_dir, &home, &[("PATH", &path_env)], &["run", "1"]);
    assert_ne!(run_out.status.code(), Some(0));
    let run_err = String::from_utf8_lossy(&run_out.stderr);
    assert!(
        run_err.contains(
            "is the primary checkout; put the task branch in a linked worktree to run Pi"
        ),
        "expected primary checkout rejection for run, got: {run_err}"
    );

    // 4. `tasks merge 1` merges work from the primary checkout into `main` without removing primary!
    fs::write(repo_dir.join("primary-feature.txt"), b"from primary\n").unwrap();
    run_git(&repo_dir, &["add", "primary-feature.txt"]);
    run_git(&repo_dir, &["commit", "-m", "feat: primary commit"]);
    let (code, out, err) = invoke_cli(&repo_dir, &home, &["merge", "1"]);
    assert_eq!(code, 0, "merge from primary failed: {err}");
    assert!(out.contains("merged into local main."), "stdout={out}");
    assert!(repo_dir.exists(), "primary checkout must never be removed");
    let main_tree = run_git(&repo_dir, &["ls-tree", "--name-only", "main"]);
    assert!(
        main_tree.contains("primary-feature.txt"),
        "commit from primary checkout must be merged into main: {main_tree}"
    );

    // 5. Bare-in-.git layout ignores bare HEAD even when bare HEAD points to a non-branch ref.
    let bare_container = tmp.path().join("bare-container");
    fs::create_dir_all(&bare_container).unwrap();
    let bare_git = bare_container.join(".git");
    run_git(
        &bare_container,
        &["init", "--bare", bare_git.to_str().unwrap()],
    );
    let main_wt = bare_container.join("main");
    let seed = tmp.path().join("seed");
    fs::create_dir_all(&seed).unwrap();
    run_git(&seed, &["init", "-b", "main"]);
    run_git(&seed, &["config", "user.name", "Test User"]);
    run_git(&seed, &["config", "user.email", "test@example.invalid"]);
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
    run_git(
        &bare_git,
        &["worktree", "add", main_wt.to_str().unwrap(), "main"],
    );
    let bare_env = clean_env(&home);
    let bare_opened = open_fail_closed(&main_wt, &bare_env, &OpenHooks::default()).unwrap();
    TaskStore::init(
        &bare_opened,
        &bare_env,
        "TASKS",
        None,
        &test_sig_env(),
        true,
    )
    .unwrap();
    create_task(&main_wt, &home, "Bare task");
    let bare_wt1 = bare_container.join("task-1");
    run_git(
        &main_wt,
        &[
            "worktree",
            "add",
            "-b",
            "task/tasks-1",
            bare_wt1.to_str().unwrap(),
        ],
    );
    // Corrupt the bare repository's HEAD to point at a non-branch ref.
    fs::write(bare_git.join("HEAD"), b"ref: refs/tags/not-a-branch\n").unwrap();

    let (code, out, err) = invoke_cli(&main_wt, &home, &["worktree", "1"]);
    assert_eq!(
        code, 0,
        "bare-in-.git must ignore bare HEAD when listing checkouts: {err}"
    );
    assert_eq!(out.trim(), "../task-1");
}

fn setup_ambiguous_checkouts(tmp: &TempDir) -> (PathBuf, PathBuf, PathBuf, PathBuf, PathBuf) {
    let (repo_dir, home) = init_tasks_repo(tmp, "AMB");
    create_task(&repo_dir, &home, "Ambiguous task");
    create_task(&repo_dir, &home, "Second task");

    let wt_parent = repo_dir.join(".agent-worktrees");
    fs::create_dir_all(&wt_parent).unwrap();
    let wt_a = wt_parent.join("amb-1-a");
    let wt_b = wt_parent.join("amb-1-b");
    let wt_2 = wt_parent.join("amb-2");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "task/amb-1-a",
            wt_a.to_str().unwrap(),
        ],
    );
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "task/amb-1-b",
            wt_b.to_str().unwrap(),
        ],
    );
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "task/amb-2",
            wt_2.to_str().unwrap(),
        ],
    );
    (
        repo_dir,
        home,
        fs::canonicalize(&wt_a).unwrap(),
        fs::canonicalize(&wt_b).unwrap(),
        fs::canonicalize(&wt_2).unwrap(),
    )
}

#[test]
fn ambiguous_checkouts_and_claim_disambiguation() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home, wt_a, wt_b, _wt_2) = setup_ambiguous_checkouts(&tmp);

    // 1. Ambiguous without claim-1.json fails from primary.
    let (code, _, err) = invoke_cli(&repo_dir, &home, &["worktree", "1"]);
    assert_eq!(code, 1);
    assert!(
        err.contains(
            "multiple checkouts for AMB-1; use `--worktree PATH` or run from the intended checkout"
        ),
        "unexpected ambiguous error: {err}"
    );

    // Caller checkout wins even when ambiguous.
    let (code, out, err) = invoke_cli(&wt_a, &home, &["worktree", "1"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out.trim(), ".");

    // Explicit `--worktree` disambiguates (including symlink).
    let link_b = tmp.path().join("link-to-b");
    symlink(&wt_b, &link_b).unwrap();
    let sh_out = run_tasks_bin(
        &repo_dir,
        &home,
        &[],
        &[
            "sh",
            "--worktree",
            link_b.to_str().unwrap(),
            "1",
            "/bin/pwd",
            "-P",
        ],
    );
    assert!(
        sh_out.status.success(),
        "{}",
        String::from_utf8_lossy(&sh_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&sh_out.stdout).trim(),
        wt_b.to_string_lossy()
    );

    // 2. `claim-1.json` disambiguates from primary, while caller checkout still wins from wt_a.
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);
    fs::create_dir_all(&state_dir).unwrap();
    write_task_session(
        &state_dir,
        1,
        &TaskSessionRecord {
            worktree: wt_b.to_string_lossy().into_owned(),
            branch: "refs/heads/task/amb-1-b".to_string(),
            ..Default::default()
        },
    )
    .unwrap();

    let (code, out, err) = invoke_cli(&repo_dir, &home, &["worktree", "1"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out.trim(), ".agent-worktrees/amb-1-b");

    let (code, out, err) = invoke_cli(&wt_a, &home, &["worktree", "1"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out.trim(), ".");
}

#[test]
fn saved_checkout_switched_and_corrupt_claim_fail_closed() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home, _wt_a, wt_b, _wt_2) = setup_ambiguous_checkouts(&tmp);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);
    fs::create_dir_all(&state_dir).unwrap();
    write_task_session(
        &state_dir,
        1,
        &TaskSessionRecord {
            worktree: wt_b.to_string_lossy().into_owned(),
            branch: "refs/heads/task/amb-1-b".to_string(),
            ..Default::default()
        },
    )
    .unwrap();

    // Switched saved checkout fails closed.
    run_git(&wt_b, &["checkout", "--detach", "HEAD"]);
    let (code, _, err) = invoke_cli(&repo_dir, &home, &["worktree", "1"]);
    assert_eq!(code, 1);
    assert!(
        err.contains(&format!(
            "saved checkout {} is no longer on a AMB-1 branch; switch back or use `--worktree PATH`",
            wt_b.display()
        )),
        "expected switched saved checkout error, got: {err}"
    );
    // Restore wt_b to its branch, then corrupt claim-1.json (invalid JSON and relative paths).
    run_git(&wt_b, &["checkout", "task/amb-1-b"]);
    let claim1_path = state_dir.join("claim-1.json");
    fs::write(&claim1_path, b"{not json").unwrap();
    let (code, _, err) = invoke_cli(&repo_dir, &home, &["worktree", "1"]);
    assert_eq!(code, 1);
    assert!(err.contains("claim-1.json"), "corrupt JSON error: {err}");

    fs::write(&claim1_path, b"{\"worktree\":\"relative/wt\"}\n").unwrap();
    let (code, _, err) = invoke_cli(&repo_dir, &home, &["worktree", "1"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("invalid saved checkout or session in claim-1.json"),
        "relative worktree error: {err}"
    );

    fs::write(
        &claim1_path,
        format!(
            "{{\"worktree\":{:?},\"session_file\":\"relative.jsonl\"}}\n",
            wt_b.to_string_lossy()
        ),
    )
    .unwrap();
    let (code, _, err) = invoke_cli(&repo_dir, &home, &["worktree", "1"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("invalid saved checkout or session in claim-1.json"),
        "relative session_file error: {err}"
    );
}

#[test]
fn invalid_worktree_metadata_and_corrupt_head_fail_closed() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home, wt_a, wt_b, wt_2) = setup_ambiguous_checkouts(&tmp);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);
    fs::create_dir_all(&state_dir).unwrap();
    let claim1_path = state_dir.join("claim-1.json");

    // 1. Invalid saved checkout (missing `<wt_admin>/commondir`) fails closed.
    write_task_session(
        &state_dir,
        1,
        &TaskSessionRecord {
            worktree: wt_b.to_string_lossy().into_owned(),
            branch: "refs/heads/task/amb-1-b".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    let wt_b_open = open_fail_closed(&wt_b, &env, &OpenHooks::default()).unwrap();
    let wt_b_commondir = wt_b_open.git_dir.join("commondir");
    let saved_wt_b_commondir = fs::read(&wt_b_commondir).unwrap();
    fs::remove_file(&wt_b_commondir).unwrap();
    let (code, _, err) = invoke_cli(&repo_dir, &home, &["worktree", "1"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("saved checkout")
            && err.contains("is invalid:")
            && err.contains("switch back or use `--worktree PATH`"),
        "expected invalid saved checkout error, got: {err}"
    );
    // Restore `<wt_admin>/commondir`, remove `claim-1.json`, and verify deleted `<checkout>/.git`
    // without `claim-<N>.json` flows into `open_fail_closed` and fails closed with exit 1.
    fs::write(&wt_b_commondir, &saved_wt_b_commondir).unwrap();
    fs::remove_file(&claim1_path).unwrap();
    let dot_git_b = wt_b.join(".git");
    let saved_dot_git_b = fs::read(&dot_git_b).unwrap();
    fs::remove_file(&dot_git_b).unwrap();
    let (code, _, err) = invoke_cli(&repo_dir, &home, &["worktree", "2"]);
    assert_eq!(
        code, 1,
        "deleted .git file without claim-<N>.json must fail closed, not be swallowed"
    );
    assert!(
        !err.is_empty(),
        "expected error diagnostic for deleted .git without claim"
    );
    // Test corrupt `.git` file content (also triggers open_fail_closed error).
    fs::write(&dot_git_b, b"not a valid gitdir pointer\n").unwrap();
    let (code, _, err) = invoke_cli(&repo_dir, &home, &["worktree", "2"]);
    assert_eq!(
        code, 1,
        "corrupt .git file must fail closed, not be swallowed"
    );
    assert!(
        !err.is_empty(),
        "expected error diagnostic for corrupt .git"
    );
    // Restore valid `.git` file.
    fs::write(&dot_git_b, &saved_dot_git_b).unwrap();

    // 2. Corrupt HEAD (non-branch ref) fails closed on scan, while selecting unrelated wt_a succeeds.
    let wt_2_open = open_fail_closed(&wt_2, &env, &OpenHooks::default()).unwrap();
    let wt_2_head_path = wt_2_open.git_dir.join("HEAD");
    fs::write(&wt_2_head_path, b"ref: refs/tags/not-a-branch\n").unwrap();

    let (code, _, err) = invoke_cli(&repo_dir, &home, &["worktree", "1"]);
    assert_eq!(code, 1, "non-branch HEAD in linked wt must fail closed");
    assert!(
        err.contains("non-branch"),
        "expected non-branch HEAD diagnostic, got: {err}"
    );

    // Selecting unrelated healthy wt_a via `--worktree` avoids opening wt_2 and succeeds!
    let sh_out = run_tasks_bin(
        &repo_dir,
        &home,
        &[],
        &[
            "sh",
            "--worktree",
            wt_a.to_str().unwrap(),
            "1",
            "/bin/pwd",
            "-P",
        ],
    );
    assert!(
        sh_out.status.success(),
        "selecting unrelated wt_a must not open corrupted wt_2: {}",
        String::from_utf8_lossy(&sh_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&sh_out.stdout).trim(),
        wt_a.to_string_lossy()
    );

    // Selecting corrupted wt_2 directly propagates the HeadErr.
    let opened2 = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let sel_err = find_checkout(
        &opened2,
        &repo_dir,
        &env,
        "AMB",
        "task/",
        2,
        Some(&wt_2),
        None,
    )
    .unwrap_err();
    assert!(
        sel_err.contains("non-branch"),
        "selecting corrupted wt_2 must propagate non-branch error: {sel_err}"
    );
}

#[test]
fn worktree_relaxed_invalid_status_and_tty_sanitization() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo(&tmp, "WT");
    create_task(&repo_dir, &home, "Control path task");

    // Corrupt Status: in the ticket to verify `tasks worktree` uses relaxed lookup (`read_for_display`).
    let tasks_dir = repo_dir.join("tasks");
    let ticket_file = fs::read_dir(&tasks_dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("WT-1 "))
        })
        .unwrap();
    let content = fs::read_to_string(&ticket_file).unwrap();
    let invalid_status = content.replace("Status: open", "Status: bogus-status");
    fs::write(&ticket_file, invalid_status).unwrap();
    run_git(&tasks_dir, &["add", "."]);
    run_git(&tasks_dir, &["commit", "-m", "corrupt status"]);

    // Create a linked worktree whose directory name contains ANSI CSI, OSC, and bare BEL (\x07).
    let wt_parent = repo_dir.join(".agent-worktrees");
    fs::create_dir_all(&wt_parent).unwrap();
    let tricky_name = "wt-1-\x1b[31mred\x1b[0m-\x1b]0;pwn\x07-\x07end";
    let tricky_wt = wt_parent.join(tricky_name);
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "task/wt-1",
            tricky_wt.to_str().unwrap(),
        ],
    );

    // Non-TTY preserves raw path verbatim (and succeeds despite invalid Status:).
    let (code, raw_out, err) = invoke_cli(&repo_dir, &home, &["worktree", "1"]);
    assert_eq!(code, 0, "worktree non-TTY failed: {err}");
    assert_eq!(raw_out, format!(".agent-worktrees/{tricky_name}\n"));

    // TTY strips ANSI escapes AND C0 controls like BEL (\x07).
    let (code, tty_out, err) = invoke_cli_with(
        &repo_dir,
        &["worktree", "1"],
        CliOpts::styled_tty(&home, 100),
    );
    assert_eq!(code, 0, "worktree TTY failed: {err}");
    assert_eq!(tty_out, ".agent-worktrees/wt-1-red--end\n");
    assert!(!tty_out.contains('\x1b'));
    assert!(!tty_out.contains('\x07'));
}

#[test]
fn sh_and_run_worktree_strict_validation() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo(&tmp, "VAL");
    create_task(&repo_dir, &home, "Task one");
    create_task(&repo_dir, &home, "Task two");

    let wt_parent = repo_dir.join(".agent-worktrees");
    fs::create_dir_all(&wt_parent).unwrap();
    let wt1 = wt_parent.join("val-1");
    let wt2 = wt_parent.join("val-2");
    let wt_det = wt_parent.join("val-1-det");
    let wt_inv = wt_parent.join("val-1-inv");
    let wt_outside = tmp.path().join("outside-val-1");

    run_git(
        &repo_dir,
        &["worktree", "add", "-b", "task/val-1", wt1.to_str().unwrap()],
    );
    run_git(
        &repo_dir,
        &["worktree", "add", "-b", "task/val-2", wt2.to_str().unwrap()],
    );
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "--detach",
            wt_det.to_str().unwrap(),
            "main",
        ],
    );
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "task/val-1-inv",
            wt_inv.to_str().unwrap(),
        ],
    );
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "task/val-1-out",
            wt_outside.to_str().unwrap(),
        ],
    );

    // Invalidate wt_inv by removing its `commondir`.
    let env = clean_env(&home);
    let wt_inv_open = open_fail_closed(&wt_inv, &env, &OpenHooks::default()).unwrap();
    fs::remove_file(wt_inv_open.git_dir.join("commondir")).unwrap();

    // Arbitrary directory, subdirectory of wt1, and a different git repo on `task/val-1`.
    let arbitrary = tmp.path().join("arbitrary-dir");
    fs::create_dir_all(&arbitrary).unwrap();
    let subdir = wt1.join("nested");
    fs::create_dir_all(&subdir).unwrap();
    let other_tmp = TempDir::new().unwrap();
    let (other_repo, _) = init_tasks_repo(&other_tmp, "VAL");
    run_git(&other_repo, &["checkout", "-b", "task/val-1"]);

    // 1. Empty `--worktree=` exits 2.
    let (code, _, err) = invoke_cli(&repo_dir, &home, &["sh", "--worktree=", "1", "/bin/pwd"]);
    assert_eq!(code, 2);
    assert!(err.contains("--worktree requires a nonempty path"), "{err}");

    // 2. Nonexistent path fails.
    let missing = tmp.path().join("does-not-exist");
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &[
            "sh",
            "--worktree",
            missing.to_str().unwrap(),
            "1",
            "/bin/pwd",
        ],
    );
    assert_eq!(code, 1);
    assert!(!err.is_empty());

    // 3. Arbitrary, subdir, wrong-task, detached, invalid, primary-on-main, and foreign-repo all fail.
    for (label, bad_path) in [
        ("arbitrary", &arbitrary),
        ("subdirectory", &subdir),
        ("wrong-task", &wt2),
        ("detached", &wt_det),
        ("invalid-commondir", &wt_inv),
        ("primary-on-main", &repo_dir),
        ("foreign-repo", &other_repo),
    ] {
        let canon = fs::canonicalize(bad_path).unwrap();
        let (code, _, err) = invoke_cli(
            &repo_dir,
            &home,
            &[
                "sh",
                "--worktree",
                bad_path.to_str().unwrap(),
                "1",
                "/bin/pwd",
            ],
        );
        assert_eq!(code, 1, "{label} should fail");
        assert!(
            err.contains(&format!(
                "{} is not a registered VAL-1 checkout",
                canon.display()
            )),
            "{label}: unexpected error: {err}"
        );
    }

    // 4. `tasks run` rejects a valid linked worktree that lives outside the repository container.
    let bin_dir = tmp.path().join("mock-bin");
    fs::create_dir_all(&bin_dir).unwrap();
    write_executable(&bin_dir.join("pi"), "#!/bin/sh\nexit 0\n");
    let path_env = format!("{}:/usr/bin:/bin", bin_dir.display());
    let run_out = run_tasks_bin(
        &repo_dir,
        &home,
        &[("PATH", &path_env)],
        &["run", "1", "--worktree", wt_outside.to_str().unwrap()],
    );
    assert_ne!(run_out.status.code(), Some(0));
    let run_err = String::from_utf8_lossy(&run_out.stderr);
    assert!(
        run_err.contains("is outside repository container"),
        "expected outside container error, got: {run_err}"
    );
}

#[test]
fn sh_shared_lock_survives_sigkill_and_background_child() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo(&tmp, "LCK");
    create_task(&repo_dir, &home, "Lock survival");

    let wt_parent = repo_dir.join(".agent-worktrees");
    fs::create_dir_all(&wt_parent).unwrap();
    let wt1 = wt_parent.join("lck-1-wt");
    run_git(
        &repo_dir,
        &["worktree", "add", "-b", "task/lck-1", wt1.to_str().unwrap()],
    );
    let wt1_canon = fs::canonicalize(&wt1).unwrap();

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);
    let lease_path = checkout_use_lock_path(&state_dir, "LCK-1");

    // Part A: SIGKILL of `tasks sh` while foreground child is still alive keeps protecting worktree.
    let mut guard = PidGuard::new();
    let mut launcher = tasks_cmd(&repo_dir, &home);
    launcher
        .env("TASKS_TERMINAL_STATUS", "off")
        .args([
            "sh",
            "1",
            "--",
            "/bin/sh",
            "-c",
            "echo ready; IFS= read -r line && pwd -P",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = launcher.spawn().expect("spawn tasks sh");
    guard.push(child.id() as libc::pid_t);
    let mut child_stdin = child.stdin.take().unwrap();
    let mut child_stdout = BufReader::new(child.stdout.take().unwrap());

    let mut ready = String::new();
    child_stdout.read_line(&mut ready).unwrap();
    assert_eq!(ready, "ready\n");

    // Kill `tasks sh` itself with SIGKILL.
    send_signal(child.id() as libc::pid_t, libc::SIGKILL).expect("send SIGKILL to tasks sh");
    let status = child.wait().unwrap();
    assert_eq!(status.signal(), Some(libc::SIGKILL));

    // Shared checkout-use lock stays held (exclusive fails Busy, concurrent shared succeeds).
    assert!(
        matches!(StateLock::try_exclusive(&lease_path), Err(LockError::Busy)),
        "checkout-use lease lost after tasks sh launcher SIGKILL"
    );
    assert!(probe_any_lock_held(&lease_path).unwrap());
    let shared_ok = StateLock::try_shared(&lease_path).unwrap();
    drop(shared_ok);

    // Surviving child must still hold the shared checkout-use flock, blocking cleanup!
    let cleanup_out = run_tasks_bin(&repo_dir, &home, &[], &["cleanup", "1", "--apply"]);
    let cleanup_combined = format!(
        "{}{}",
        String::from_utf8_lossy(&cleanup_out.stdout),
        String::from_utf8_lossy(&cleanup_out.stderr)
    );
    assert!(
        cleanup_combined.contains("checkout is in use by tasks sh"),
        "cleanup must respect lent lock after SIGKILL: {cleanup_combined}"
    );
    assert!(
        wt1_canon.exists(),
        "worktree must survive while child lives"
    );

    // Release the surviving child and wait for the lock to clear.
    writeln!(child_stdin, "done").unwrap();
    drop(child_stdin);
    let mut pwd_line = String::new();
    child_stdout.read_line(&mut pwd_line).unwrap();
    assert_eq!(pwd_line.trim(), wt1_canon.to_string_lossy());
    drop(child_stdout);

    let lock = StateLock::acquire_with_timeout(&lease_path, Duration::from_secs(5))
        .expect("lease should release once surviving child exits");
    drop(lock);

    // Part B: Background grandchild outliving `tasks sh` keeps protecting worktree until killed.
    let pid_file = tmp.path().join("bg.pid");
    let pid_tmp = tmp.path().join("bg.pid.tmp");
    let bg_out = run_tasks_bin(
        &repo_dir,
        &home,
        &[
            ("BG_PID_FILE", pid_file.to_str().unwrap()),
            ("BG_PID_TMP", pid_tmp.to_str().unwrap()),
        ],
        &[
            "sh",
            "1",
            "--",
            "/bin/sh",
            "-c",
            r#"sleep 60 </dev/null >/dev/null 2>&1 & printf '%s\n' "$!" > "$BG_PID_TMP" && mv "$BG_PID_TMP" "$BG_PID_FILE""#,
        ],
    );
    let bg_pid = if pid_file.exists() {
        let pid = read_pid_file(&pid_file);
        guard.push(pid);
        Some(pid)
    } else {
        None
    };
    assert!(
        bg_out.status.success(),
        "background spawn via sh failed: {}",
        String::from_utf8_lossy(&bg_out.stderr)
    );
    let bg_pid = bg_pid.unwrap_or_else(|| {
        let pid = read_pid_file(&pid_file);
        guard.push(pid);
        pid
    });

    let cleanup_out2 = run_tasks_bin(&repo_dir, &home, &[], &["cleanup", "1", "--apply"]);
    let cleanup_combined2 = format!(
        "{}{}",
        String::from_utf8_lossy(&cleanup_out2.stdout),
        String::from_utf8_lossy(&cleanup_out2.stderr)
    );
    assert!(
        cleanup_combined2.contains("checkout is in use by tasks sh"),
        "cleanup must respect lent lock held by background grandchild: {cleanup_combined2}"
    );
    assert!(wt1_canon.exists());

    // Kill the background grandchild; cleanup should now remove the worktree.
    let _ = send_signal(bg_pid, libc::SIGKILL);
    let lock = StateLock::acquire_with_timeout(&lease_path, Duration::from_secs(5))
        .expect("lease should release once background grandchild dies");
    drop(lock);

    let cleanup_out3 = run_tasks_bin(&repo_dir, &home, &[], &["cleanup", "1", "--apply"]);
    let cleanup_stdout3 = String::from_utf8_lossy(&cleanup_out3.stdout);
    assert!(
        cleanup_stdout3.contains("Removed"),
        "cleanup should remove worktree once all holders exit: stdout={cleanup_stdout3}, stderr={}",
        String::from_utf8_lossy(&cleanup_out3.stderr)
    );
    assert!(!wt1_canon.exists());
}

#[test]
fn sh_sigterm_forwarding_escalation_and_parent_wifsignaled() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo(&tmp, "SIG");
    create_task(&repo_dir, &home, "Signal forwarding");
    let mut guard = PidGuard::new();

    let wt_parent = repo_dir.join(".agent-worktrees");
    fs::create_dir_all(&wt_parent).unwrap();
    let wt1 = wt_parent.join("sig-1-wt");
    run_git(
        &repo_dir,
        &["worktree", "add", "-b", "task/sig-1", wt1.to_str().unwrap()],
    );

    // 1. Child traps SIGTERM, writes marker, and exits cleanly -> parent dies via WIFSIGNALED(SIGTERM).
    let marker = tmp.path().join("got-term");
    let mut cmd = tasks_cmd(&repo_dir, &home);
    cmd.env("TASKS_TERMINAL_STATUS", "off")
        .env("TERM_MARKER", &marker)
        .args([
            "sh",
            "1",
            "--",
            "/bin/sh",
            "-c",
            r#"trap 'echo got-term > "$TERM_MARKER"; exit 0' TERM; echo ready; while :; do sleep 0.05; done"#,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    guard.push(child.id() as libc::pid_t);
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut ready = String::new();
    reader.read_line(&mut ready).unwrap();
    assert_eq!(ready, "ready\n");

    let start = Instant::now();
    send_signal(child.id() as libc::pid_t, libc::SIGTERM).expect("send SIGTERM to tasks sh");
    let status = child.wait().unwrap();
    assert_eq!(
        status.signal(),
        Some(libc::SIGTERM),
        "expected WIFSIGNALED(SIGTERM), got {status:?}"
    );
    assert!(
        marker.exists(),
        "child should have received forwarded SIGTERM and written marker"
    );
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "graceful forwarded SIGTERM took too long: {:?}",
        start.elapsed()
    );

    // 2. Child ignores SIGTERM -> escalates to SIGKILL after ~1s, parent still dies via WIFSIGNALED(SIGTERM).
    let stubborn_pid_file = tmp.path().join("stubborn.pid");
    let stubborn_pid_tmp = tmp.path().join("stubborn.pid.tmp");
    let mut cmd2 = tasks_cmd(&repo_dir, &home);
    cmd2.env("TASKS_TERMINAL_STATUS", "off")
        .env("STUBBORN_PID", &stubborn_pid_file)
        .env("STUBBORN_PID_TMP", &stubborn_pid_tmp)
        .args([
            "sh",
            "1",
            "--",
            "/bin/sh",
            "-c",
            r#"trap '' TERM; printf '%s\n' "$$" > "$STUBBORN_PID_TMP" && mv "$STUBBORN_PID_TMP" "$STUBBORN_PID"; echo ready; while :; do sleep 0.1; done"#,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child2 = cmd2.spawn().unwrap();
    guard.push(child2.id() as libc::pid_t);
    let mut reader2 = BufReader::new(child2.stdout.take().unwrap());
    let mut ready2 = String::new();
    reader2.read_line(&mut ready2).unwrap();
    assert_eq!(ready2, "ready\n");
    let stubborn_pid = read_pid_file(&stubborn_pid_file);
    guard.push(stubborn_pid);

    let start2 = Instant::now();
    send_signal(child2.id() as libc::pid_t, libc::SIGTERM).expect("send SIGTERM to tasks sh");
    let status2 = child2.wait().unwrap();
    let elapsed2 = start2.elapsed();
    assert_eq!(
        status2.signal(),
        Some(libc::SIGTERM),
        "expected WIFSIGNALED(SIGTERM) after escalation, got {status2:?}"
    );
    assert!(
        elapsed2 >= Duration::from_millis(800) && elapsed2 < Duration::from_secs(5),
        "expected ~1s escalation grace before SIGKILL, took {elapsed2:?}"
    );
    let alive = pid_alive(stubborn_pid);
    assert!(
        !alive,
        "stubborn child {stubborn_pid} should be dead after SIGKILL"
    );
}

#[test]
fn sh_no_enoexec_sh_fallback_exit_127_and_posix_signal_names() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo(&tmp, "EXE");
    create_task(&repo_dir, &home, "Exec format and signals");

    let wt_parent = repo_dir.join(".agent-worktrees");
    fs::create_dir_all(&wt_parent).unwrap();
    let wt1 = wt_parent.join("exe-1-wt");
    run_git(
        &repo_dir,
        &["worktree", "add", "-b", "task/exe-1", wt1.to_str().unwrap()],
    );

    // 1. Executable without `#!` (triggers ENOEXEC): must NOT fall back to `/bin/sh` and must exit 127!
    let no_shebang = wt1.join("no-shebang");
    write_executable(&no_shebang, "echo SHOULD_NOT_EXECUTE_VIA_SH\n");
    let out = run_tasks_bin(&repo_dir, &home, &[], &["sh", "1", "--", "./no-shebang"]);
    assert_eq!(
        out.status.code(),
        Some(127),
        "ENOEXEC must exit 127: stdout={}, stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("SHOULD_NOT_EXECUTE_VIA_SH"),
        "ENOEXEC must not fall back to /bin/sh"
    );

    // 2. Non-executable file (EACCES) also exits 127 (matching Go `internal/process/process.go:59-61`).
    let non_exec = wt1.join("not-executable");
    fs::write(&non_exec, b"#!/bin/sh\necho nope\n").unwrap();
    fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o644)).unwrap();
    let out = run_tasks_bin(
        &repo_dir,
        &home,
        &[],
        &["sh", "1", "--", "./not-executable"],
    );
    assert_eq!(
        out.status.code(),
        Some(127),
        "EACCES must exit 127: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 3. POSIX signal name formatting on stderr when child is killed by signal.
    for (kill_arg, sig_num, want_name) in [
        ("TERM", libc::SIGTERM, "terminated"),
        ("KILL", libc::SIGKILL, "killed"),
        ("INT", libc::SIGINT, "interrupt"),
        ("ABRT", libc::SIGABRT, "abort trap"),
        ("USR1", libc::SIGUSR1, "user defined signal 1"),
    ] {
        let out = run_tasks_bin(
            &repo_dir,
            &home,
            &[],
            &[
                "sh",
                "1",
                "--",
                "/bin/sh",
                "-c",
                &format!("kill -{kill_arg} $$"),
            ],
        );
        assert_eq!(
            out.status.code(),
            Some(128 + sig_num),
            "signal {kill_arg}: status={:?}, stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(&format!("\"/bin/sh\": {want_name}")),
            "signal {kill_arg}: expected {want_name:?} in stderr, got: {stderr:?}"
        );
    }
}

#[test]
fn worktree_real_pty_strips_ansi_and_bel() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo(&tmp, "PWT");
    create_task(&repo_dir, &home, "PTY sanitize");

    let wt_parent = repo_dir.join(".agent-worktrees");
    fs::create_dir_all(&wt_parent).unwrap();
    let tricky_name = "pwt-1-\x1b[32mgreen\x1b[0m-\x07bel";
    let tricky_wt = wt_parent.join(tricky_name);
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "task/pwt-1",
            tricky_wt.to_str().unwrap(),
        ],
    );

    let (code, pty_out, stderr) = run_tasks_stdout_pty(
        &repo_dir,
        &home,
        &["worktree", "1"],
        PtyRunConfig {
            rows: 24,
            cols: 100,
            disable_onlcr: false,
            term: None,
            extra_env: &[("TASKS_TERMINAL_STATUS", "off")],
            remove_env: &[],
        },
    );
    assert_eq!(code, 0, "out={pty_out:?}, stderr={stderr:?}");
    assert_eq!(pty_out, ".agent-worktrees/pwt-1-green-bel\n");
}

#[test]
fn sh_propagates_exit_codes_verbatim_and_holds_shared_checkout_use_lock() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo(&tmp, "SH");
    let env = clean_env(&home);
    create_task(&repo_dir, &home, "Shell task");

    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();
    let task1 = store.read(1).unwrap();
    let _wt = ensure_task_worktree(&opened, &env, &store, &task1, None, &test_sig_env()).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);

    // 1. Verbatim exit codes: non-zero exit (19), signal termination (128+SIGTERM), missing binary (127).
    let (code, _, _) = invoke_cli(
        &repo_dir,
        &home,
        &["sh", "1", "--", "/bin/sh", "-c", "exit 19"],
    );
    assert_eq!(code, 19);

    let (code, _, _) = invoke_cli(
        &repo_dir,
        &home,
        &["sh", "1", "--", "/bin/sh", "-c", "kill -TERM $$"],
    );
    assert_eq!(code, 128 + libc::SIGTERM);

    let (code, _, _) = invoke_cli(
        &repo_dir,
        &home,
        &["sh", "1", "--", "./definitely-missing-executable-xyz"],
    );
    assert_eq!(code, 127);

    // 2. `tasks sh` works while `sh-1.lock` is held by an agent.
    let task_lock = StateLock::try_exclusive(&task_lock_path(&state_dir, "SH", 1)).unwrap();
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &["sh", "1", "--", "/bin/sh", "-c", "exit 0"],
    );
    assert_eq!(code, 0, "tasks sh should ignore sh-1.lock: {err}");
    drop(task_lock);

    // 3. `tasks sh` fails while exclusive `checkout-use-sh-1.lock` is held (cleanup in progress).
    // Poll briefly so a concurrent sibling test's `fork()`->`execve()` window closes
    // its inherited `FD_CLOEXEC` copy of the lent shared lock from step 2.
    let lease_path = checkout_use_lock_path(&state_dir, "SH-1");
    let excl = StateLock::acquire_with_timeout(&lease_path, Duration::from_secs(2)).unwrap();
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &["sh", "1", "--", "/bin/sh", "-c", "exit 0"],
    );
    assert_eq!(code, 1);
    assert!(err.contains("checkout cleanup in progress"), "got: {err}");
    drop(excl);

    // 4. While `tasks sh` is running, a second `tasks sh` shares the lock AND `apply_cleanup` is blocked!
    let ready_file = tmp.path().join("sh-ready");
    let release_file = tmp.path().join("sh-release");
    let script = format!(
        "touch '{}'; while [ ! -f '{}' ]; do sleep 0.02; done",
        ready_file.display(),
        release_file.display()
    );
    let repo_clone = repo_dir.clone();
    let home_clone = home.clone();
    let handle = std::thread::spawn(move || {
        invoke_cli(
            &repo_clone,
            &home_clone,
            &["sh", "1", "--", "/bin/sh", "-c", &script],
        )
    });

    wait_until(
        Duration::from_secs(5),
        "background tasks sh to start",
        || ready_file.exists(),
    );

    // Concurrent `tasks sh` succeeds (shared lock).
    let (code2, _, err2) = invoke_cli(
        &repo_dir,
        &home,
        &["sh", "1", "--", "/bin/sh", "-c", "exit 0"],
    );
    assert_eq!(code2, 0, "concurrent tasks sh failed: {err2}");

    // Both preview (`run_cleanup(..., false, ...)`) and `apply_cleanup` keep the worktree
    // because `tasks sh` holds the shared checkout-use lock.
    let mut preview_out = Vec::new();
    let preview_removals = run_cleanup(
        &repo_dir,
        &opened,
        &env,
        &store.config.prefix,
        &store.config.task_branch_prefix,
        Some(1),
        false,
        &test_sig_env(),
        &mut preview_out,
        Presentation::new(false, None, None, 0),
    )
    .unwrap();
    let preview_str = String::from_utf8(preview_out).unwrap();
    assert_eq!(preview_removals, 0, "got: {preview_str}");
    assert!(
        preview_str.contains("checkout is in use by tasks sh"),
        "expected checkout-use lock refusal in preview, got: {preview_str}"
    );
    assert!(
        preview_str.contains("Keep branch task/sh-1")
            && preview_str.contains(": still checked out at"),
        "expected retained branch Keep line in preview, got: {preview_str}"
    );
    let mut cleanup_out = Vec::new();
    apply_cleanup(
        &repo_dir,
        &opened,
        &env,
        &store.config.prefix,
        &store.config.task_branch_prefix,
        Some(1),
        &test_sig_env(),
        &mut cleanup_out,
        Presentation::new(false, None, None, 0),
    )
    .unwrap();
    let cleanup_str = String::from_utf8(cleanup_out).unwrap();
    assert!(
        cleanup_str.contains("checkout is in use by tasks sh"),
        "expected checkout-use lock refusal, got: {cleanup_str}"
    );
    assert!(
        cleanup_str.contains("Keep branch task/sh-1")
            && cleanup_str.contains(": still checked out at"),
        "expected retained branch Keep line, got: {cleanup_str}"
    );

    fs::write(&release_file, b"go").unwrap();
    let (code1, _, err1) = handle.join().unwrap();
    assert_eq!(code1, 0, "first tasks sh failed: {err1}");
}
