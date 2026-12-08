#![deny(unsafe_code)]

use std::fs;
use std::io::{Cursor, Write};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use tasks::cli::{CliContext, run_cli};
use tasks::discovery::{DiscoveryEnv, OpenHooks, open_fail_closed};
use tasks::inspect::tree_at;
use tasks::store::{BRANCH, CONFIG_SETUP, TaskStore};
use tasks::transactions::SignatureEnv;
use tempfile::TempDir;

fn run_git_env(dir: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> String {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com");
    for &(k, v) in extra_env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} in {} failed:\nstdout: {}\nstderr: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("utf8 git stdout")
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    run_git_env(dir, args, &[])
}

fn clean_env(home: &Path) -> DiscoveryEnv {
    DiscoveryEnv {
        home: Some(home.to_path_buf()),
        xdg_config_home: Some(home.join(".config")),
        git_config_global: Some(PathBuf::from("/dev/null")),
        git_config_nosystem: true,
        ..DiscoveryEnv::default()
    }
}

fn sig_env(unix_secs: i64) -> SignatureEnv {
    SignatureEnv {
        author_name: Some("Test".to_string()),
        author_email: Some("test@example.com".to_string()),
        author_date: Some(format!("{unix_secs} +0000")),
        committer_name: Some("Test".to_string()),
        committer_email: Some("test@example.com".to_string()),
        committer_date: Some(format!("{unix_secs} +0000")),
        fallback_unix_secs: unix_secs,
    }
}

fn invoke_cli_opts(
    cwd: &Path,
    home: &Path,
    args: &[&str],
    stdout_is_tty: bool,
    unix_secs: i64,
) -> (i32, String, String) {
    let argv: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    let mut stdin = Cursor::new(Vec::<u8>::new());
    let mut stdout = Vec::<u8>::new();
    let mut stderr = Vec::<u8>::new();
    let mut ctx = CliContext {
        cwd: cwd.to_path_buf(),
        env: clean_env(home),
        sig_env: sig_env(unix_secs),
        xdg_config_home: Some(home.join(".config")),
        stdin_is_tty: false,
        stdout_is_tty,
        stderr_is_tty: false,
        stdout_columns: if stdout_is_tty { 120 } else { 0 },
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
    let code = run_cli(&argv, &mut ctx);
    (
        code,
        String::from_utf8_lossy(&stdout).into_owned(),
        String::from_utf8_lossy(&stderr).into_owned(),
    )
}

fn invoke_cli(cwd: &Path, home: &Path, args: &[&str]) -> (i32, String, String) {
    invoke_cli_opts(cwd, home, args, false, 1_700_000_000)
}

fn init_repo(tmp: &TempDir, prefix: &str, checkout_tasks: bool) -> (PathBuf, PathBuf) {
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    run_git(&repo, &["init", "-b", "main"]);
    fs::write(repo.join("README.md"), "hello\n").unwrap();
    run_git(&repo, &["add", "README.md"]);
    run_git(&repo, &["commit", "-m", "initial"]);

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    TaskStore::init(
        &opened,
        &env,
        prefix,
        None,
        &sig_env(1_700_000_000),
        checkout_tasks,
    )
    .unwrap();
    (repo, home)
}

fn mktree_bytes(repo: &Path, input: &[u8]) -> String {
    let mut child = Command::new("git")
        .current_dir(repo)
        .args(["mktree"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn git mktree");
    child.stdin.as_mut().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "git mktree failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn hash_blob(repo: &Path, data: &[u8]) -> String {
    let mut child = Command::new("git")
        .current_dir(repo)
        .args(["hash-object", "-w", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn git hash-object");
    child.stdin.as_mut().unwrap().write_all(data).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

#[test]
fn test_open_validates_tasks_checkout_symbolic_target_and_non_regular_config() {
    // 1. File obstructing `tasks`
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_repo(&tmp, "VAL", false);
        fs::write(repo.join("tasks"), "not a dir\n").unwrap();
        let (code, _, err) = invoke_cli(&repo, &home, &["list"]);
        assert_eq!(code, 1);
        assert!(
            err.contains("task checkout must be a real directory"),
            "file obstruction error: {err}"
        );
    }

    // 2. Symlink obstructing `tasks`
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_repo(&tmp, "VAL", false);
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, repo.join("tasks")).unwrap();
        let (code, _, err) = invoke_cli(&repo, &home, &["list"]);
        assert_eq!(code, 1);
        assert!(
            err.contains("task checkout must be a real directory"),
            "symlink obstruction error: {err}"
        );
    }

    // 3. Unregistered `tasks/` directory
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_repo(&tmp, "VAL", false);
        fs::create_dir(repo.join("tasks")).unwrap();
        let (code, _, err) = invoke_cli(&repo, &home, &["list"]);
        assert_eq!(code, 1);
        assert!(
            err.contains("expected a registered tasks worktree"),
            "unregistered dir error: {err}"
        );
    }

    // 4. Wrong branch and detached HEAD in checked-out `tasks/`
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_repo(&tmp, "VAL", true);
        let td = repo.join("tasks");
        run_git(&td, &["checkout", "--detach", "HEAD"]);
        let (code, _, err) = invoke_cli(&repo, &home, &["list"]);
        assert_eq!(code, 1);
        assert!(
            err.contains("must have the committed tasks branch checked out"),
            "detached HEAD error: {err}"
        );

        run_git(&td, &["checkout", "-b", "wrong-branch"]);
        let (code, _, err) = invoke_cli(&repo, &home, &["list"]);
        assert_eq!(code, 1);
        assert!(
            err.contains("must have the committed tasks branch checked out"),
            "wrong branch error: {err}"
        );
    }

    // 5. `refs/heads/tasks` checked out at a different path
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_repo(&tmp, "VAL", false);
        let elsewhere = tmp.path().join("elsewhere");
        run_git(
            &repo,
            &["worktree", "add", elsewhere.to_str().unwrap(), "tasks"],
        );
        let (code, _, err) = invoke_cli(&repo, &home, &["list"]);
        assert_eq!(code, 1);
        assert!(
            err.contains("tasks is checked out at") && err.contains("relocate it to"),
            "checked out elsewhere error: {err}"
        );
    }

    // 6. Symbolic `default_target_branch` rejected on `TaskStore::open`
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_repo(&tmp, "VAL", false);
        run_git(&repo, &["branch", "trunk", "main"]);
        run_git(
            &repo,
            &["symbolic-ref", "refs/heads/main", "refs/heads/trunk"],
        );
        let (code, _, err) = invoke_cli(&repo, &home, &["check"]);
        assert_eq!(code, 1);
        assert!(
            err.contains("main must be a direct branch to verify task history independence"),
            "symbolic default_target_branch error: {err}"
        );
    }

    // 7. Non-regular `.tasks.yml` (symlink, tree, gitlink) distinguished from missing
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_repo(&tmp, "VAL", false);
        let head_main = run_git(&repo, &["rev-parse", "main"]).trim().to_owned();
        let empty_tree = run_git(&repo, &["hash-object", "-t", "tree", "/dev/null"])
            .trim()
            .to_owned();
        let blob = hash_blob(&repo, b"prefix: VAL\n");

        for (label, line) in [
            ("symlink", format!("120000 blob {blob}\t.tasks.yml\n")),
            ("tree", format!("040000 tree {empty_tree}\t.tasks.yml\n")),
            (
                "gitlink",
                format!("160000 commit {head_main}\t.tasks.yml\n"),
            ),
        ] {
            let tree = mktree_bytes(&repo, line.as_bytes());
            let commit = run_git(&repo, &["commit-tree", &tree, "-m", label])
                .trim()
                .to_owned();
            run_git(&repo, &["update-ref", BRANCH, &commit]);
            let (code, _, err) = invoke_cli(&repo, &home, &["check"]);
            assert_eq!(code, 1, "case {label}");
            assert!(
                err.contains(&format!(
                    ".tasks.yml on {BRANCH} must be a regular file; {CONFIG_SETUP}"
                )),
                "case {label}: got {err}"
            );
        }
    }
}

#[test]
fn test_live_worktree_edits_untracked_and_local_deletions() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_repo(&tmp, "LIVE", true);
    let td = repo.join("tasks");

    let (code, _, err) = invoke_cli(&repo, &home, &["create", "First task", "--body", "Body 1"]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Second task", "--body", "Body 2"]);
    assert_eq!(code, 0, "{err}");

    // 1. Live uncommitted edit to committed task 1 -> visible with (M) across bare/list/search/show/check
    let t1_path = td.join("LIVE-1 First task.md");
    let edited =
        "# LIVE-1: First task\n\nStatus: blocked\n\n## Description\n\nLive uncommitted edit.\n";
    fs::write(&t1_path, edited).unwrap();

    // 2. Untracked task 3 on disk -> visible with (?) across bare/list/search/show/check/worktree
    let t3_path = td.join("LIVE-3 Untracked live.md");
    fs::write(
        &t3_path,
        "# LIVE-3: Untracked live\n\nStatus: open\n\n## Description\n\nBrand new.\n",
    )
    .unwrap();

    // 3. Local deletion of committed task 2 -> gone from live listings, rejected on direct show/worktree
    let t2_path = td.join("LIVE-2 Second task.md");
    fs::remove_file(&t2_path).unwrap();

    let (code, out, err) = invoke_cli(&repo, &home, &["list"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("LIVE-1\tblocked\tFirst task (M)"), "{out}");
    assert!(out.contains("LIVE-3\topen\tUntracked live (?)"), "{out}");
    assert!(
        !out.contains("LIVE-2"),
        "deleted task must not appear: {out}"
    );

    let (code, out, err) = invoke_cli(&repo, &home, &[]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("LIVE-1\tblocked\tFirst task (M)"), "{out}");
    assert!(out.contains("LIVE-3\topen\tUntracked live (?)"), "{out}");
    assert!(!out.contains("LIVE-2"), "{out}");

    let (code, out, err) = invoke_cli(&repo, &home, &["search", "untracked"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("LIVE-3\topen\tUntracked live (?)"), "{out}");

    let (code, out, err) = invoke_cli(&repo, &home, &["show", "1"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("Live uncommitted edit."), "{out}");

    let (code, out, err) = invoke_cli(&repo, &home, &["show"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("LIVE-3: Untracked live"), "{out}");

    let (code, _, err) = invoke_cli(&repo, &home, &["show", "2"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("LIVE-2 Second task.md is missing from the shared checkout"),
        "{err}"
    );

    let (code, out, err) = invoke_cli(&repo, &home, &["worktree", "3"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.is_empty(), "{out}");

    let (code, out, err) = invoke_cli(&repo, &home, &["check"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out.trim(), "Checked 2 task(s): OK");
}

#[test]
fn test_partial_error_listings_text_json_bare_status_propagation_and_archived_tty() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_repo(&tmp, "PART", true);
    let td = repo.join("tasks");

    // Bare `tasks` outside a git repo propagates error instead of swallowing into help + exit 0
    let outside = tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    let (code, out, err) = invoke_cli(&outside, &home, &[]);
    assert_eq!(code, 1);
    assert!(
        out.is_empty(),
        "bare outside repo must not emit help: {out}"
    );
    assert!(err.starts_with("tasks: "), "{err}");

    // Bare `tasks` in a git repo without refs/heads/tasks propagates error
    let uninit = tmp.path().join("uninit");
    fs::create_dir(&uninit).unwrap();
    run_git(&uninit, &["init", "-b", "main"]);
    let (code, out, err) = invoke_cli(&uninit, &home, &[]);
    assert_eq!(code, 1);
    assert!(out.is_empty(), "{out}");
    assert!(err.contains("refs/heads/tasks"), "{err}");

    // Seed valid task 1 (open) and archived task 2 (closed)
    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Valid alpha", "--body", "ok"]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Archived beta", "--body", "ok"]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = invoke_cli(&repo, &home, &["close", "2", "--body", "done"]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = invoke_cli(&repo, &home, &["archive", "2"]);
    assert_eq!(code, 0, "{err}");

    // TTY output: plain " (archived)" (not dim), preserving green "open"
    let (code, out, err) = invoke_cli_opts(
        &repo,
        &home,
        &["list", "all", "--include-archived"],
        true,
        1_700_000_000,
    );
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("\x1b[32mopen\x1b[0m"),
        "open must stay green: {out:?}"
    );
    assert!(
        out.contains("\x1b[3mArchived beta\x1b[0m (archived)\n"),
        "archived suffix must be plain ' (archived)': {out:?}"
    );
    assert!(
        !out.contains("\x1b[2m(archived)\x1b[0m"),
        "archived suffix must not be dimmed: {out:?}"
    );

    // Add uncommitted invalid task 3 alongside valid task 1
    fs::write(
        td.join("PART-3 Broken status.md"),
        "# PART-3: Broken status\n\nStatus: invalid\n",
    )
    .unwrap();

    // 1. `bare` prints valid recent tasks + general help + incomplete task results + exit 1
    let (code, out, err) = invoke_cli(&repo, &home, &[]);
    assert_eq!(code, 1);
    assert!(
        out.contains("Recent tasks:\nPART-1\topen\tValid alpha\n"),
        "{out}"
    );
    assert!(
        out.contains("Usage: tasks"),
        "bare must still print help: {out}"
    );
    assert!(err.contains("tasks: incomplete task results:"), "{err}");
    assert!(err.contains("PART-3 Broken status.md"), "{err}");

    // 2. `list` text & `--json`
    let (code, out, err) = invoke_cli(&repo, &home, &["list"]);
    assert_eq!(code, 1);
    assert!(out.contains("PART-1\topen\tValid alpha"), "{out}");
    assert!(err.contains("tasks: incomplete task results:"), "{err}");

    let (code, out, err) = invoke_cli(&repo, &home, &["list", "--json"]);
    assert_eq!(code, 1);
    let parsed: serde_json::Value = serde_json::from_str(&out).expect("valid JSON on stdout");
    assert_eq!(parsed.as_array().unwrap().len(), 1);
    assert_eq!(parsed[0]["number"], 1);
    assert!(err.contains("tasks: incomplete task results:"), "{err}");

    // 3. `search` text & `--json`
    let (code, out, err) = invoke_cli(&repo, &home, &["search", "alpha"]);
    assert_eq!(code, 1);
    assert!(out.contains("PART-1\topen\tValid alpha"), "{out}");
    assert!(err.contains("tasks: incomplete task results:"), "{err}");

    let (code, out, err) = invoke_cli(&repo, &home, &["search", "alpha", "--json"]);
    assert_eq!(code, 1);
    let parsed: serde_json::Value = serde_json::from_str(&out).expect("valid JSON on stdout");
    assert_eq!(parsed.as_array().unwrap().len(), 1);
    assert!(err.contains("tasks: incomplete task results:"), "{err}");

    // 4. Empty-state hints suppressed when partial scan errors exist
    let (code, out, err) = invoke_cli(&repo, &home, &["search", "does-not-match"]);
    assert_eq!(code, 1);
    assert!(out.is_empty(), "{out}");
    assert!(
        !err.contains("No tasks match"),
        "empty hint must be suppressed: {err}"
    );
    assert!(err.contains("tasks: incomplete task results:"), "{err}");

    let (code, out, err) = invoke_cli(&repo, &home, &["list", "done"]);
    assert_eq!(code, 1);
    assert!(out.is_empty(), "{out}");
    assert!(err.contains("tasks: incomplete task results:"), "{err}");

    // Remove valid task 1 locally too so bare has 0 valid tasks + 1 invalid task
    fs::remove_file(td.join("PART-1 Valid alpha.md")).unwrap();
    let (code, out, err) = invoke_cli(&repo, &home, &[]);
    assert_eq!(code, 1);
    assert!(
        !out.contains("No tasks yet"),
        "empty bare hint must be suppressed: {out}"
    );
    assert!(out.contains("Usage: tasks"), "{out}");
    assert!(err.contains("tasks: incomplete task results:"), "{err}");

    // 5. Propagate `status_and_index_audit` error in `print_task_listing` (corrupt tasks index)
    fs::remove_file(td.join("PART-3 Broken status.md")).unwrap();
    run_git(&td, &["checkout", "--", "PART-1 Valid alpha.md"]);
    let tasks_index = repo.join(".git/worktrees/tasks/index");
    let orig_index = fs::read(&tasks_index).unwrap();
    fs::write(&tasks_index, b"CORRUPT-INDEX").unwrap();

    // Non-empty selection fails when index is corrupt
    let (code, _, err) = invoke_cli(&repo, &home, &["list"]);
    assert_eq!(code, 1, "corrupt tasks index must not be swallowed");
    assert!(err.starts_with("tasks: "), "{err}");

    // Empty selection short-circuits status_and_index_audit and succeeds
    let (code, out, err) = invoke_cli(&repo, &home, &["list", "done"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.is_empty());

    fs::write(&tasks_index, orig_index).unwrap();
}

#[test]
fn test_check_completeness_structural_duplicates_ordering_and_non_utf8() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_repo(&tmp, "CHK", true);
    let td = repo.join("tasks");

    // Valid task + dotfiles + storage dir (skipped)
    fs::write(td.join("CHK-1 Good.md"), "# CHK-1: Good\n\nStatus: open\n").unwrap();
    fs::write(td.join(".DS_Store"), "ignored dotfile\n").unwrap();
    fs::create_dir_all(td.join("storage/CHK-1")).unwrap();
    fs::write(td.join("storage/CHK-1/data.txt"), "artifact\n").unwrap();

    // Content errors out of lexicographical order: CHK-10 vs CHK-2 -> CHK-2 MUST come before CHK-10
    fs::write(
        td.join("CHK-10 Bad ten.md"),
        "# CHK-10: Bad ten\n\nStatus: bogus\n",
    )
    .unwrap();
    fs::write(
        td.join("CHK-2 Bad two.md"),
        "# CHK-2: Bad two\n\nStatus: bogus\n",
    )
    .unwrap();

    // Duplicate ticket number CHK-5: both sides malformed body to prove BOTH are excluded from content parsing
    fs::write(
        td.join("CHK-5 Alpha dup.md"),
        "# CHK-5: Alpha dup\n\nStatus: NOT_PARSED_DUP_A\n",
    )
    .unwrap();
    fs::write(
        td.join("CHK-5 Beta dup.md"),
        "# CHK-5: Beta dup\n\nStatus: NOT_PARSED_DUP_B\n",
    )
    .unwrap();

    // Structural errors: wrong prefix, unrecognized file, unexpected dir, invalid archive bucket, misbucketed archived ticket
    fs::write(
        td.join("OTHER-9 Wrong prefix.md"),
        "# OTHER-9: Wrong prefix\n\nStatus: open\n",
    )
    .unwrap();
    fs::write(td.join("notes.txt"), "stray\n").unwrap();
    fs::create_dir(td.join("unexpected-dir")).unwrap();
    fs::create_dir_all(td.join("archive/notabucket")).unwrap();
    fs::create_dir_all(td.join("archive/1000")).unwrap();
    fs::write(
        td.join("archive/1000/CHK-7 Misbucketed.md"),
        "# CHK-7: Misbucketed\n\nStatus: closed\n",
    )
    .unwrap();

    let (code, _, err) = invoke_cli(&repo, &home, &["check"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("OTHER-9 Wrong prefix.md: expected 'CHK-<positive number> <title>.md'"),
        "{err}"
    );
    assert!(
        err.contains("notes.txt: expected 'CHK-<positive number> <title>.md'"),
        "{err}"
    );
    assert!(
        err.contains("unexpected-dir: expected 'CHK-<positive number> <title>.md'"),
        "{err}"
    );
    assert!(
        err.contains("archive/notabucket: expected an archive bucket directory"),
        "{err}"
    );
    assert!(
        err.contains("CHK-7 Misbucketed.md: expected archive bucket archive/0"),
        "{err}"
    );
    assert!(
        err.contains("CHK-5 Beta dup.md: duplicate CHK-5 (also ")
            && err.contains("CHK-5 Alpha dup.md)"),
        "{err}"
    );
    // Both duplicate sides excluded from content parsing
    assert!(
        !err.contains("CHK-5 Alpha dup.md: expected exactly one Status"),
        "{err}"
    );
    assert!(
        !err.contains("CHK-5 Beta dup.md: expected exactly one Status"),
        "{err}"
    );

    // Numeric ordering: CHK-2 error appears before CHK-10 error
    let pos_2 = err.find("CHK-2 Bad two.md:").expect("CHK-2 error present");
    let pos_10 = err
        .find("CHK-10 Bad ten.md:")
        .expect("CHK-10 error present");
    assert!(pos_2 < pos_10, "CHK-2 must sort before CHK-10:\n{err}");

    // Partial `list` excludes both sides of duplicate CHK-5 while keeping valid CHK-1
    let (code, out, err) = invoke_cli(&repo, &home, &["list"]);
    assert_eq!(code, 1);
    assert!(out.contains("CHK-1\topen\tGood"), "{out}");
    assert!(
        !out.contains("CHK-5"),
        "duplicates excluded from list: {out}"
    );
    assert!(err.contains("incomplete task results:"), "{err}");

    // Non-directory `archive` and `storage` files reported
    let tmp2 = TempDir::new().unwrap();
    let (repo2, home2) = init_repo(&tmp2, "CHK", true);
    let td2 = repo2.join("tasks");
    fs::write(td2.join("storage"), "not a dir\n").unwrap();
    fs::write(td2.join("archive"), "not a dir\n").unwrap();
    let (code, _, err) = invoke_cli(&repo2, &home2, &["check"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("storage: expected 'CHK-<positive number> <title>.md'"),
        "{err}"
    );
    assert!(
        err.contains("archive directory is obstructed:")
            || err.contains("archive: expected 'CHK-<positive number> <title>.md'"),
        "{err}"
    );

    // Non-UTF-8 committed filename in prospective mode preserves lossy entry with
    // `invalid_utf8: true` so `list`/`check` report per-entry errors alongside valid tasks,
    // unrelated `show` succeeds, and highest-numbered non-UTF-8 `show` (latest) fails closed.
    let tmp3 = TempDir::new().unwrap();
    let (repo3, home3) = init_repo(&tmp3, "CHK", false);
    let cfg_blob = hash_blob(&repo3, b"prefix: CHK\n");
    let good_blob = hash_blob(&repo3, b"# CHK-1: Good\n\nStatus: open\n");
    let bad_blob = hash_blob(&repo3, b"# CHK-2: Bad\n\nStatus: open\n");
    let broken_blob = hash_blob(&repo3, b"# CHK-3: Broken\n\nStatus: bogus\n");
    let mut tree_input = Vec::new();
    tree_input.extend_from_slice(format!("100644 blob {cfg_blob}\t.tasks.yml\n").as_bytes());
    tree_input.extend_from_slice(format!("100644 blob {good_blob}\tCHK-1 Good.md\n").as_bytes());
    tree_input.extend_from_slice(format!("100644 blob {bad_blob}\tCHK-2 Bad").as_bytes());
    tree_input.push(0xff);
    tree_input.extend_from_slice(b".md\n");
    tree_input
        .extend_from_slice(format!("100644 blob {broken_blob}\tCHK-3 Broken.md\n").as_bytes());
    let bad_tree = mktree_bytes(&repo3, &tree_input);
    let bad_commit = run_git(
        &repo3,
        &["commit-tree", &bad_tree, "-m", "non-utf8 filename"],
    )
    .trim()
    .to_owned();
    run_git(&repo3, &["update-ref", BRANCH, &bad_commit]);

    let env3 = clean_env(&home3);
    let opened3 = open_fail_closed(&repo3, &env3, &OpenHooks::default()).unwrap();
    let commit_oid = gix::ObjectId::from_hex(bad_commit.as_bytes()).unwrap();
    let tree_entries = tree_at(&opened3, commit_oid, None).unwrap();
    let bad_entry = tree_entries
        .iter()
        .find(|e| e.invalid_utf8)
        .expect("expected invalid_utf8 entry in tree_at");
    assert!(bad_entry.name.starts_with("CHK-2 Bad"), "{bad_entry:?}");

    // `check` reports both the non-UTF-8 filename AND other per-entry errors.
    let (code, _, err) = invoke_cli(&repo3, &home3, &["check"]);
    assert_eq!(code, 1);
    assert!(err.contains("invalid task title"), "{err}");
    assert!(err.contains("expected exactly one Status:"), "{err}");

    // `list` renders valid partial results (CHK-1) while reporting per-entry errors on stderr.
    let (code, out, err) = invoke_cli(&repo3, &home3, &["list"]);
    assert_eq!(code, 1);
    assert!(out.contains("CHK-1"), "expected partial list output: {out}");
    assert!(err.contains("invalid task title"), "{err}");

    // `show 1` succeeds despite unrelated non-UTF-8 committed CHK-2.
    let (code, out, err) = invoke_cli(&repo3, &home3, &["show", "1"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("# CHK-1: Good"), "{out}");

    // `show 2` fails with per-entry invalid task title error.
    let (code, _, err) = invoke_cli(&repo3, &home3, &["show", "2"]);
    assert_eq!(code, 1);
    assert!(err.contains("invalid task title"), "{err}");

    // Highest-numbered non-UTF-8 committed ticket must NOT be silently skipped by `show` (read_latest).
    let high_blob = hash_blob(&repo3, b"# CHK-10: High\n\nStatus: open\n");
    let mut latest_tree_input = Vec::new();
    latest_tree_input.extend_from_slice(format!("100644 blob {cfg_blob}\t.tasks.yml\n").as_bytes());
    latest_tree_input
        .extend_from_slice(format!("100644 blob {good_blob}\tCHK-1 Good.md\n").as_bytes());
    latest_tree_input.extend_from_slice(format!("100644 blob {high_blob}\tCHK-10 High").as_bytes());
    latest_tree_input.push(0xff);
    latest_tree_input.extend_from_slice(b".md\n");
    let latest_bad_tree = mktree_bytes(&repo3, &latest_tree_input);
    let latest_bad_commit = run_git(
        &repo3,
        &[
            "commit-tree",
            &latest_bad_tree,
            "-m",
            "highest non-utf8 filename",
        ],
    )
    .trim()
    .to_owned();
    run_git(&repo3, &["update-ref", BRANCH, &latest_bad_commit]);

    let (code, out, err) = invoke_cli(&repo3, &home3, &["show"]);
    assert_eq!(code, 1, "read_latest must not silently skip CHK-10: {out}");
    assert!(out.is_empty(), "{out}");
    assert!(err.contains("invalid task title"), "{err}");
}

#[test]
fn test_show_and_worktree_relaxed_display_and_latest_scan() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_repo(&tmp, "SHW", true);
    let td = repo.join("tasks");

    // Task 1: valid task
    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Normal one", "--body", "Body 1"]);
    assert_eq!(code, 0, "{err}");

    // Task 2: malformed (bad status, bad heading, merge conflict markers)
    let malformed =
        "# WRONG-99: Mismatch\n\nStatus: broken\n<<<<<<< HEAD\na\n=======\nb\n>>>>>>> theirs\n";
    fs::write(td.join("SHW-2 Malformed.md"), malformed).unwrap();

    // `show 2`, `show` (latest), and `worktree 2` all work on malformed task 2
    let (code, out, err) = invoke_cli(&repo, &home, &["show", "2"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, malformed);

    let (code, out, err) = invoke_cli(&repo, &home, &["show"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, malformed);

    let (code, out, err) = invoke_cli(&repo, &home, &["worktree", "2"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.is_empty());

    // Archived task 99 must be ignored by `show` (latest)
    fs::create_dir_all(td.join("archive/0")).unwrap();
    fs::write(
        td.join("archive/0/SHW-99 Archived high.md"),
        "# SHW-99: Archived high\n\nStatus: closed\n",
    )
    .unwrap();
    let (code, out, err) = invoke_cli(&repo, &home, &["show"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, malformed);

    // Non-UTF-8 content rejected by `show 3`
    fs::write(td.join("SHW-3 Binary.md"), b"# SHW-3: Binary\n\n\xff\xfe\n").unwrap();
    let (code, _, err) = invoke_cli(&repo, &home, &["show", "3"]);
    assert_eq!(code, 1);
    assert!(err.contains("task must be UTF-8"), "{err}");
    fs::remove_file(td.join("SHW-3 Binary.md")).unwrap();

    // Symlink highest-numbered task 4 must NOT be masked by falling back to task 2
    let external = tmp.path().join("secret.md");
    fs::write(&external, "# SHW-4: Secret\n\nStatus: open\n").unwrap();
    symlink(&external, td.join("SHW-4 Symlink.md")).unwrap();
    let (code, out, err) = invoke_cli(&repo, &home, &["show"]);
    assert_eq!(code, 1);
    assert!(out.is_empty(), "{out}");
    assert!(err.contains("task must be a regular file"), "{err}");
    fs::remove_file(td.join("SHW-4 Symlink.md")).unwrap();

    // Duplicate highest-numbered task 5 must NOT be masked by falling back to task 2
    fs::write(
        td.join("SHW-5 First.md"),
        "# SHW-5: First\n\nStatus: open\n",
    )
    .unwrap();
    fs::write(
        td.join("SHW-5 Second.md"),
        "# SHW-5: Second\n\nStatus: open\n",
    )
    .unwrap();
    let (code, out, err) = invoke_cli(&repo, &home, &["show"]);
    assert_eq!(code, 1);
    assert!(out.is_empty(), "{out}");
    assert!(
        err.contains("expected one SHW-5 task in the shared store; found 2"),
        "{err}"
    );
}

#[test]
fn test_batched_updated_history_archive_moves_merges_and_320_task_benchmark() {
    // Part A: Correctness across archive moves, mode-only changes, and 2nd-parent merges
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_repo(&tmp, "HIS", false);
        let cfg_blob = hash_blob(&repo, b"prefix: HIS\n");

        // Commit 1 (2024-01-10): create HIS-1 and HIS-2
        let t1_blob = hash_blob(&repo, b"# HIS-1: Archive me\n\nStatus: done\n");
        let t2_blob = hash_blob(&repo, b"# HIS-2: Mode change\n\nStatus: open\n");
        let tree1 = mktree_bytes(
            &repo,
            format!(
                "100644 blob {cfg_blob}\t.tasks.yml\n\
                 100644 blob {t1_blob}\tHIS-1 Archive me.md\n\
                 100644 blob {t2_blob}\tHIS-2 Mode change.md\n"
            )
            .as_bytes(),
        );
        let c1_ts = 1_704_844_800i64; // 2024-01-10T00:00:00Z
        let c1 = run_git_env(
            &repo,
            &["commit-tree", &tree1, "-m", "create 1 and 2"],
            &[
                ("GIT_AUTHOR_DATE", &format!("{c1_ts} +0000")),
                ("GIT_COMMITTER_DATE", &format!("{c1_ts} +0000")),
            ],
        )
        .trim()
        .to_owned();

        // Commit 2 on branch A (2024-02-15): archive HIS-1 and chmod +x HIS-2 (neither is an edit!)
        let arch0 = mktree_bytes(
            &repo,
            format!("100644 blob {t1_blob}\tHIS-1 Archive me.md\n").as_bytes(),
        );
        let arch = mktree_bytes(&repo, format!("040000 tree {arch0}\t0\n").as_bytes());
        let tree2 = mktree_bytes(
            &repo,
            format!(
                "100644 blob {cfg_blob}\t.tasks.yml\n\
                 040000 tree {arch}\tarchive\n\
                 100755 blob {t2_blob}\tHIS-2 Mode change.md\n"
            )
            .as_bytes(),
        );
        let c2_ts = 1_707_955_200i64; // 2024-02-15T00:00:00Z
        let c2 = run_git_env(
            &repo,
            &[
                "commit-tree",
                &tree2,
                "-p",
                &c1,
                "-m",
                "archive 1 and mode 2",
            ],
            &[
                ("GIT_AUTHOR_DATE", &format!("{c2_ts} +0000")),
                ("GIT_COMMITTER_DATE", &format!("{c2_ts} +0000")),
            ],
        )
        .trim()
        .to_owned();

        // Commit 3 on side branch B (2024-01-20, parent c1): create HIS-3
        let t3_blob = hash_blob(&repo, b"# HIS-3: Side branch\n\nStatus: open\n");
        let tree3 = mktree_bytes(
            &repo,
            format!(
                "100644 blob {cfg_blob}\t.tasks.yml\n\
                 100644 blob {t1_blob}\tHIS-1 Archive me.md\n\
                 100644 blob {t2_blob}\tHIS-2 Mode change.md\n\
                 100644 blob {t3_blob}\tHIS-3 Side branch.md\n"
            )
            .as_bytes(),
        );
        let c3_ts = 1_705_708_800i64; // 2024-01-20T00:00:00Z
        let c3 = run_git_env(
            &repo,
            &[
                "commit-tree",
                &tree3,
                "-p",
                &c1,
                "-m",
                "create 3 on side branch",
            ],
            &[
                ("GIT_AUTHOR_DATE", &format!("{c3_ts} +0000")),
                ("GIT_COMMITTER_DATE", &format!("{c3_ts} +0000")),
            ],
        )
        .trim()
        .to_owned();

        // Commit 4 merge (2024-03-01, parents c2 and c3): keeps HIS-1 archived, HIS-2 mode-changed,
        // brings HIS-3 from 2nd parent c3, and introduces HIS-4 in the merge itself!
        let t4_blob = hash_blob(&repo, b"# HIS-4: Merge introduced\n\nStatus: open\n");
        let tree4 = mktree_bytes(
            &repo,
            format!(
                "100644 blob {cfg_blob}\t.tasks.yml\n\
                 040000 tree {arch}\tarchive\n\
                 100755 blob {t2_blob}\tHIS-2 Mode change.md\n\
                 100644 blob {t3_blob}\tHIS-3 Side branch.md\n\
                 100644 blob {t4_blob}\tHIS-4 Merge introduced.md\n"
            )
            .as_bytes(),
        );
        let c4_ts = 1_709_251_200i64; // 2024-03-01T00:00:00Z
        let c4 = run_git_env(
            &repo,
            &[
                "commit-tree",
                &tree4,
                "-p",
                &c2,
                "-p",
                &c3,
                "-m",
                "merge branches",
            ],
            &[
                ("GIT_AUTHOR_DATE", &format!("{c4_ts} +0000")),
                ("GIT_COMMITTER_DATE", &format!("{c4_ts} +0000")),
            ],
        )
        .trim()
        .to_owned();
        run_git(&repo, &["update-ref", BRANCH, &c4]);

        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        let mut hist = store.task_history(store.head_id);
        let updates = hist.last_updates(&[1, 2, 3, 4]).unwrap();

        assert_eq!(
            updates[&1].unix_secs, c1_ts,
            "archive move must keep original edit time"
        );
        assert_eq!(
            updates[&2].unix_secs, c1_ts,
            "mode-only change must keep original edit time"
        );
        assert_eq!(
            updates[&3].unix_secs, c3_ts,
            "2nd-parent task must resolve to 2nd-parent commit time"
        );
        assert_eq!(
            updates[&4].unix_secs, c4_ts,
            "merge-introduced task must resolve to merge commit time"
        );

        // Verify via CLI `list all --include-archived -q 'updated: ...'`
        let (code, out, err) = invoke_cli(
            &repo,
            &home,
            &[
                "list",
                "all",
                "--include-archived",
                "-q",
                "updated: 2024-01-10",
            ],
        );
        assert_eq!(code, 0, "{err}");
        assert!(out.contains("HIS-1\tdone\tArchive me (archived)"), "{out}");
        assert!(out.contains("HIS-2\topen\tMode change"), "{out}");
        assert!(!out.contains("HIS-3"), "{out}");
        assert!(!out.contains("HIS-4"), "{out}");

        let (code, out, err) = invoke_cli(
            &repo,
            &home,
            &[
                "list",
                "all",
                "--include-archived",
                "-q",
                "updated: 2024-01-20",
            ],
        );
        assert_eq!(code, 0, "{err}");
        assert!(out.contains("HIS-3\topen\tSide branch"), "{out}");
        assert!(!out.contains("HIS-1") && !out.contains("HIS-4"), "{out}");

        let (code, out, err) = invoke_cli(
            &repo,
            &home,
            &[
                "list",
                "all",
                "--include-archived",
                "-q",
                "updated: 2024-03-01",
            ],
        );
        assert_eq!(code, 0, "{err}");
        assert!(out.contains("HIS-4\topen\tMerge introduced"), "{out}");
        assert!(
            !out.contains("HIS-1") && !out.contains("HIS-2") && !out.contains("HIS-3"),
            "{out}"
        );
    }

    // Part B: 320-task benchmark (batched TaskHistory via CLI `list all --include-archived -q 'updated:...'`)
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_repo(&tmp, "BENCH", false);
        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::open(&opened, &env).unwrap();

        const N: usize = 320;
        let base_ts = 1_700_000_000i64;
        for i in 1..=N {
            let status = if i <= 160 { "done" } else { "open" };
            let rel = if i <= 160 {
                format!("archive/0/BENCH-{i} Task {i}.md")
            } else {
                format!("BENCH-{i} Task {i}.md")
            };
            let body = format!(
                "# BENCH-{i}: Task {i}\n\nStatus: {status}\n\n## Description\n\nBody {i}.\n"
            );
            let ts = base_ts + (i as i64) * 60;
            store
                .commit_changes(
                    &[(&rel, body.as_bytes())],
                    &[],
                    &format!("chore: add BENCH-{i}"),
                    &sig_env(ts),
                )
                .unwrap();
        }
        drop(store);
        drop(opened);

        let start = Instant::now();
        let (code, out, err) = invoke_cli_opts(
            &repo,
            &home,
            &[
                "list",
                "all",
                "--include-archived",
                "-q",
                "updated: > 2020-01-01",
            ],
            false,
            base_ts + (N as i64 + 10) * 60,
        );
        let elapsed = start.elapsed();
        assert_eq!(code, 0, "{err}");
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), N, "expected all {N} tasks in output");
        assert!(
            elapsed.as_secs_f64() < 5.0,
            "320-task batched updated: query (prospective) took too long: {elapsed:?}"
        );
        eprintln!("320-task batched updated: query (prospective) completed in {elapsed:?}");

        // Also check out `tasks/` and verify checked-out mode performance on 320 tasks.
        let (code, _, err) = invoke_cli(&repo, &home, &["init"]);
        assert_eq!(code, 0, "{err}");
        let start_wt = Instant::now();
        let (code, out_wt, err_wt) = invoke_cli_opts(
            &repo,
            &home,
            &[
                "list",
                "all",
                "--include-archived",
                "-q",
                "updated: > 2020-01-01",
            ],
            false,
            base_ts + (N as i64 + 10) * 60,
        );
        let elapsed_wt = start_wt.elapsed();
        assert_eq!(code, 0, "{err_wt}");
        assert_eq!(out_wt.lines().count(), N);
        assert!(
            elapsed_wt.as_secs_f64() < 5.0,
            "320-task batched updated: query (checked-out) took too long: {elapsed_wt:?}"
        );
        eprintln!("320-task batched updated: query (checked-out) completed in {elapsed_wt:?}");
    }
}
