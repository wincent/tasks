use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::fixtures::{
    CliOpts, clean_env, init_tasks_repo, init_tasks_repo_with, invoke_cli, invoke_cli_with,
    is_case_insensitive_fs, run_git, run_git_stdin, run_git_with_home,
};
use tasks::discovery::{OpenHooks, open_fail_closed};
use tasks::inspect::{reference_exact, tree_at};
use tasks::state::repo_state_dir;
use tasks::store::{BRANCH, CONFIG_SETUP, TaskStore, verify_history_independence};
use tempfile::TempDir;

fn mktree_bytes(repo: &Path, input: &[u8]) -> String {
    run_git_stdin(repo, &["mktree"], input).trim().to_owned()
}

fn hash_blob(repo: &Path, data: &[u8]) -> String {
    run_git_stdin(repo, &["hash-object", "-w", "--stdin"], data)
        .trim()
        .to_owned()
}

#[test]
fn open_validates_tasks_checkout_symbolic_target_and_non_regular_config() {
    // 1. File obstructing `tasks`
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_tasks_repo_with(&tmp, "VAL", None, false);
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
        let (repo, home) = init_tasks_repo_with(&tmp, "VAL", None, false);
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
        let (repo, home) = init_tasks_repo_with(&tmp, "VAL", None, false);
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
        let (repo, home) = init_tasks_repo(&tmp, "VAL");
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
        let (repo, home) = init_tasks_repo_with(&tmp, "VAL", None, false);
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
        let (repo, home) = init_tasks_repo_with(&tmp, "VAL", None, false);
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
        let (repo, home) = init_tasks_repo_with(&tmp, "VAL", None, false);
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
fn live_worktree_edits_untracked_and_local_deletions() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "LIVE");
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
fn partial_error_listings_text_json_bare_status_propagation_and_archived_tty() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "PART");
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
    let (code, out, err) = invoke_cli_with(
        &repo,
        &["list", "all", "--include-archived"],
        CliOpts {
            stdout_is_tty: true,
            stdout_columns: 120,
            ..CliOpts::piped(&home)
        },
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
fn check_completeness_structural_duplicates_ordering_and_obstructed_dirs() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "CHK");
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
    let (repo2, home2) = init_tasks_repo(&tmp2, "CHK");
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
}

#[test]
fn prospective_non_utf8_committed_filenames_fail_per_entry_and_in_read_latest() {
    // Non-UTF-8 committed filename in prospective mode preserves lossy entry with
    // `invalid_utf8: true` so `list`/`check` report per-entry errors alongside valid tasks,
    // unrelated `show` succeeds, and highest-numbered non-UTF-8 `show` (latest) fails closed.
    let tmp3 = TempDir::new().unwrap();
    let (repo3, home3) = init_tasks_repo_with(&tmp3, "CHK", None, false);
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
fn show_and_worktree_relaxed_display_and_latest_scan() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "SHW");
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
fn batched_updated_history_handles_archive_moves_mode_changes_and_merges() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo_with(&tmp, "HIS", None, false);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let gix_repo = &opened.repo;

    let make_commit =
        |tree: gix::ObjectId, parents: &[gix::ObjectId], ts: i64, msg: &str| -> gix::ObjectId {
            let sig = gix::actor::Signature {
                name: "Tester".into(),
                email: "tester@example.invalid".into(),
                time: gix::date::Time::new(ts, 0),
            };
            let commit = gix::objs::Commit {
                tree,
                parents: parents.iter().copied().collect(),
                author: sig.clone(),
                committer: sig,
                encoding: None,
                message: format!("{msg}\n").into(),
                extra_headers: Vec::new(),
            };
            gix_repo.write_object(commit).unwrap().detach()
        };
    let empty = gix::ObjectId::empty_tree(gix_repo.object_hash());
    let build_tree = |entries: &[(&str, gix::objs::tree::EntryKind, gix::ObjectId)]| {
        let mut editor = gix_repo.edit_tree(empty).unwrap();
        for &(path, kind, id) in entries {
            editor.upsert(path, kind, id).unwrap();
        }
        editor.write().unwrap().detach()
    };

    let cfg_blob = gix_repo.write_blob(b"prefix: HIS\n").unwrap().detach();
    let t1_blob = gix_repo
        .write_blob(b"# HIS-1: Archive me\n\nStatus: done\n")
        .unwrap()
        .detach();
    let t2_blob = gix_repo
        .write_blob(b"# HIS-2: Mode change\n\nStatus: open\n")
        .unwrap()
        .detach();
    let t3_blob = gix_repo
        .write_blob(b"# HIS-3: Side branch\n\nStatus: open\n")
        .unwrap()
        .detach();
    let t4_blob = gix_repo
        .write_blob(b"# HIS-4: Merge introduced\n\nStatus: open\n")
        .unwrap()
        .detach();

    let blob = gix::objs::tree::EntryKind::Blob;
    let exec = gix::objs::tree::EntryKind::BlobExecutable;

    // Commit 1 (2024-01-10): create HIS-1 and HIS-2
    let tree1 = build_tree(&[
        (".tasks.yml", blob, cfg_blob),
        ("HIS-1 Archive me.md", blob, t1_blob),
        ("HIS-2 Mode change.md", blob, t2_blob),
    ]);
    let c1_ts = 1_704_844_800i64; // 2024-01-10T00:00:00Z
    let c1 = make_commit(tree1, &[], c1_ts, "create 1 and 2");

    // Commit 2 on branch A (2024-02-15): archive HIS-1 and chmod +x HIS-2 (neither is an edit!)
    let tree2 = build_tree(&[
        (".tasks.yml", blob, cfg_blob),
        ("archive/0/HIS-1 Archive me.md", blob, t1_blob),
        ("HIS-2 Mode change.md", exec, t2_blob),
    ]);
    let c2_ts = 1_707_955_200i64; // 2024-02-15T00:00:00Z
    let c2 = make_commit(tree2, &[c1], c2_ts, "archive 1 and mode 2");

    // Commit 3 on side branch B (2024-01-20, parent c1): create HIS-3
    let tree3 = build_tree(&[
        (".tasks.yml", blob, cfg_blob),
        ("HIS-1 Archive me.md", blob, t1_blob),
        ("HIS-2 Mode change.md", blob, t2_blob),
        ("HIS-3 Side branch.md", blob, t3_blob),
    ]);
    let c3_ts = 1_705_708_800i64; // 2024-01-20T00:00:00Z
    let c3 = make_commit(tree3, &[c1], c3_ts, "create 3 on side branch");

    // Commit 4 merge (2024-03-01, parents c2 and c3): keeps HIS-1 archived, HIS-2 mode-changed,
    // brings HIS-3 from 2nd parent c3, and introduces HIS-4 in the merge itself!
    let tree4 = build_tree(&[
        (".tasks.yml", blob, cfg_blob),
        ("archive/0/HIS-1 Archive me.md", blob, t1_blob),
        ("HIS-2 Mode change.md", exec, t2_blob),
        ("HIS-3 Side branch.md", blob, t3_blob),
        ("HIS-4 Merge introduced.md", blob, t4_blob),
    ]);
    let c4_ts = 1_709_251_200i64; // 2024-03-01T00:00:00Z
    let c4 = make_commit(tree4, &[c2, c3], c4_ts, "merge branches");
    drop(opened);
    run_git(&repo, &["update-ref", BRANCH, &c4.to_string()]);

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

fn run_batched_updated_history_query(task_count: usize) -> (Duration, Duration) {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo_with(&tmp, "BENCH", None, false);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();

    // Build the `task_count`-commit chain directly via `gix` object/tree builders
    // plus one `update-ref` per ADR-0011 so fixture setup does not dominate
    // query runtime.
    let archived_count = task_count / 2;
    let base_ts = 1_700_000_000i64;
    let initial_head = store.head_id;
    let initial_tree = opened
        .repo
        .find_commit(initial_head)
        .unwrap()
        .tree()
        .unwrap();
    let mut root_entries: Vec<gix::objs::tree::Entry> = initial_tree
        .iter()
        .map(|e| {
            let e = e.unwrap();
            gix::objs::tree::Entry {
                mode: e.mode(),
                filename: e.filename().to_owned(),
                oid: e.object_id(),
            }
        })
        .collect();
    let mut archive0_entries: Vec<gix::objs::tree::Entry> = Vec::with_capacity(archived_count);
    let mut archive_entry_idx: Option<usize> = None;
    let mut parent_id = initial_head;
    for i in 1..=task_count {
        let status = if i <= archived_count { "done" } else { "open" };
        let filename = format!("BENCH-{i} Task {i}.md");
        let body =
            format!("# BENCH-{i}: Task {i}\n\nStatus: {status}\n\n## Description\n\nBody {i}.\n");
        let ts = base_ts + (i as i64) * 60;
        let blob_id = opened.repo.write_blob(body.as_bytes()).unwrap().detach();
        let entry = gix::objs::tree::Entry {
            mode: gix::objs::tree::EntryKind::Blob.into(),
            filename: filename.into(),
            oid: blob_id,
        };
        if i <= archived_count {
            archive0_entries.push(entry);
            archive0_entries.sort();
            let arch0_id = opened
                .repo
                .write_object(gix::objs::Tree {
                    entries: archive0_entries.clone(),
                })
                .unwrap()
                .detach();
            let arch_id = opened
                .repo
                .write_object(gix::objs::Tree {
                    entries: vec![gix::objs::tree::Entry {
                        mode: gix::objs::tree::EntryKind::Tree.into(),
                        filename: "0".into(),
                        oid: arch0_id,
                    }],
                })
                .unwrap()
                .detach();
            if let Some(idx) = archive_entry_idx {
                root_entries[idx].oid = arch_id;
            } else {
                root_entries.push(gix::objs::tree::Entry {
                    mode: gix::objs::tree::EntryKind::Tree.into(),
                    filename: "archive".into(),
                    oid: arch_id,
                });
                root_entries.sort();
                archive_entry_idx = root_entries.iter().position(|e| e.filename == "archive");
            }
        } else {
            root_entries.push(entry);
            root_entries.sort();
        }
        let tree_id = opened
            .repo
            .write_object(gix::objs::Tree {
                entries: root_entries.clone(),
            })
            .unwrap()
            .detach();
        let sig = gix::actor::Signature {
            name: "Tester".into(),
            email: "tester@example.invalid".into(),
            time: gix::date::Time::new(ts, 0),
        };
        let commit = gix::objs::Commit {
            tree: tree_id,
            parents: [parent_id].into(),
            author: sig.clone(),
            committer: sig,
            encoding: None,
            message: format!("chore: add BENCH-{i}\n").into(),
            extra_headers: Vec::new(),
        };
        parent_id = opened.repo.write_object(commit).unwrap().detach();
    }
    drop(initial_tree);
    drop(store);
    drop(opened);
    run_git_with_home(
        &repo,
        &home,
        &[
            "update-ref",
            BRANCH,
            &parent_id.to_string(),
            &initial_head.to_string(),
        ],
    );

    let query_opts = CliOpts {
        sig_env_unix_secs: base_ts + (task_count as i64 + 10) * 60,
        explicit_dates: true,
        ..CliOpts::piped(&home)
    };
    let start = Instant::now();
    let (code, out, err) = invoke_cli_with(
        &repo,
        &[
            "list",
            "all",
            "--include-archived",
            "-q",
            "updated: > 2020-01-01",
        ],
        query_opts,
    );
    let elapsed = start.elapsed();
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        out.lines().count(),
        task_count,
        "expected all {task_count} tasks in prospective output"
    );

    // Also check out `tasks/` and verify checked-out mode matches prospective mode.
    let (code, _, err) = invoke_cli(&repo, &home, &["init"]);
    assert_eq!(code, 0, "{err}");
    let start_wt = Instant::now();
    let (code, out_wt, err_wt) = invoke_cli_with(
        &repo,
        &[
            "list",
            "all",
            "--include-archived",
            "-q",
            "updated: > 2020-01-01",
        ],
        query_opts,
    );
    let elapsed_wt = start_wt.elapsed();
    assert_eq!(code, 0, "{err_wt}");
    assert_eq!(out_wt, out, "checked-out output should match prospective");

    (elapsed, elapsed_wt)
}

#[test]
fn batched_updated_history_query_prospective_and_checked_out() {
    run_batched_updated_history_query(64);
}

#[test]
#[ignore = "320-task wall-clock benchmark; run explicitly with --ignored"]
fn batched_updated_history_320_task_benchmark() {
    let (elapsed, elapsed_wt) = run_batched_updated_history_query(320);
    assert!(
        elapsed.as_secs_f64() < 5.0,
        "320-task batched updated: query (prospective) took too long: {elapsed:?}"
    );
    eprintln!("320-task batched updated: query (prospective) completed in {elapsed:?}");
    assert!(
        elapsed_wt.as_secs_f64() < 5.0,
        "320-task batched updated: query (checked-out) took too long: {elapsed_wt:?}"
    );
    eprintln!("320-task batched updated: query (checked-out) completed in {elapsed_wt:?}");
}

#[test]
fn open_rejects_tasks_branch_sharing_history_with_main() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    fs::write(repo_dir.join(".tasks.yml"), "prefix: BAD\n").unwrap();
    run_git(&repo_dir, &["add", ".tasks.yml"]);
    run_git(&repo_dir, &["commit", "-m", "shared-root"]);
    run_git(&repo_dir, &["branch", "tasks", "main"]);

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let err = TaskStore::open(&opened, &env).err().unwrap();
    assert!(
        err.contains("orphan"),
        "expected orphan history rejection, got: {err}"
    );
}

#[test]
fn open_and_verify_history_independence_reject_symlinked_and_non_dir_state_dir() {
    // 1. Non-orphan `refs/heads/tasks` (distinct child commit of `main`, so `tasks_id != target_id`)
    //    with a symlinked `<common_dir>/tasks` containing a forged `history-independence` witness
    //    must fail closed instead of trusting the external witness file.
    {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        fs::create_dir(&repo_dir).unwrap();
        run_git(&repo_dir, &["init", "-b", "main"]);
        fs::write(repo_dir.join("README.md"), "# Demo\n").unwrap();
        run_git(&repo_dir, &["add", "README.md"]);
        run_git(&repo_dir, &["commit", "-m", "main-root"]);

        // Create `tasks` as a child commit of `main` so `tasks_id != main_id` while sharing ancestry.
        run_git(&repo_dir, &["checkout", "-b", "tasks"]);
        fs::write(repo_dir.join(".tasks.yml"), "prefix: BAD\n").unwrap();
        run_git(&repo_dir, &["add", ".tasks.yml"]);
        run_git(&repo_dir, &["commit", "-m", "shared-tasks-child"]);
        run_git(&repo_dir, &["checkout", "main"]);

        let env = clean_env(tmp.path());
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let main_id = reference_exact(&opened, "refs/heads/main")
            .unwrap()
            .id
            .unwrap();
        let tasks_id = reference_exact(&opened, BRANCH).unwrap().id.unwrap();
        assert_ne!(tasks_id, main_id);

        let outside = tmp.path().join("outside-state");
        fs::create_dir(&outside).unwrap();
        fs::write(
            outside.join("history-independence"),
            format!("v1\n{tasks_id} {main_id}\n"),
        )
        .unwrap();

        let state_dir = repo_state_dir(&opened.common_dir);
        if state_dir.exists() {
            fs::remove_dir_all(&state_dir).unwrap();
        }
        symlink(&outside, &state_dir).unwrap();

        assert_eq!(
            verify_history_independence(&opened, tasks_id, main_id).unwrap_err(),
            "task state must be a real directory"
        );
        assert_eq!(
            TaskStore::open(&opened, &env).err().unwrap(),
            "task state must be a real directory"
        );
        assert_eq!(
            TaskStore::ensure_checkout(&opened, &env).unwrap_err(),
            "task state must be a real directory"
        );
        let (code, out, err) = invoke_cli(&repo_dir, tmp.path(), &["list"]);
        assert_eq!(code, 1, "list stdout={out:?} stderr={err:?}");
        assert!(out.is_empty(), "unexpected stdout: {out:?}");
        assert!(
            err.contains("task state must be a real directory"),
            "expected state dir error from list, got: {err:?}"
        );
    }

    // 2. Genuine orphan `refs/heads/tasks`: symlink, dangling symlink, and regular file
    //    `<common_dir>/tasks` fail closed; absent `<common_dir>/tasks` works read-only without
    //    creating the directory; real `<common_dir>/tasks` persists the witness.
    {
        let tmp = TempDir::new().unwrap();
        let (repo_dir, home) = init_tasks_repo_with(&tmp, "WIT", None, false);
        let env = clean_env(&home);
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let main_id = reference_exact(&opened, "refs/heads/main")
            .unwrap()
            .id
            .unwrap();
        let tasks_id = reference_exact(&opened, BRANCH).unwrap().id.unwrap();
        let state_dir = repo_state_dir(&opened.common_dir);

        // Symlinked state dir with crafted witness fails closed.
        let outside = tmp.path().join("outside-orphan-state");
        fs::create_dir(&outside).unwrap();
        fs::write(
            outside.join("history-independence"),
            format!("v1\n{tasks_id} {main_id}\n"),
        )
        .unwrap();
        if state_dir.exists() {
            fs::remove_dir_all(&state_dir).unwrap();
        }
        symlink(&outside, &state_dir).unwrap();
        assert_eq!(
            verify_history_independence(&opened, tasks_id, main_id).unwrap_err(),
            "task state must be a real directory"
        );
        assert_eq!(
            TaskStore::open(&opened, &env).err().unwrap(),
            "task state must be a real directory"
        );

        // Dangling symlink fails closed.
        fs::remove_file(&state_dir).unwrap();
        symlink(tmp.path().join("does-not-exist"), &state_dir).unwrap();
        assert_eq!(
            verify_history_independence(&opened, tasks_id, main_id).unwrap_err(),
            "task state must be a real directory"
        );
        assert_eq!(
            TaskStore::open(&opened, &env).err().unwrap(),
            "task state must be a real directory"
        );

        // Regular file fails closed.
        fs::remove_file(&state_dir).unwrap();
        fs::write(&state_dir, b"not a dir\n").unwrap();
        assert_eq!(
            verify_history_independence(&opened, tasks_id, main_id).unwrap_err(),
            "task state must be a real directory"
        );
        assert_eq!(
            TaskStore::open(&opened, &env).err().unwrap(),
            "task state must be a real directory"
        );

        // Absent state dir succeeds read-only without creating `<common_dir>/tasks`.
        fs::remove_file(&state_dir).unwrap();
        assert!(fs::symlink_metadata(&state_dir).is_err());
        verify_history_independence(&opened, tasks_id, main_id).unwrap();
        TaskStore::open(&opened, &env).unwrap();
        assert!(
            fs::symlink_metadata(&state_dir).is_err(),
            "read-only open/verify must not create absent state dir"
        );

        // Real directory succeeds and persists the witness file.
        fs::create_dir(&state_dir).unwrap();
        TaskStore::open(&opened, &env).unwrap();
        let witness = fs::read_to_string(state_dir.join("history-independence")).unwrap();
        assert!(
            witness
                .lines()
                .any(|line| line == format!("{tasks_id} {main_id}")),
            "expected witness entry in {witness:?}"
        );
    }
}

#[test]
fn open_and_ensure_checkout_reject_nested_tasks_worktree_missing_git_file() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "BST");
    let tasks_wt = repo.join("tasks");
    assert!(tasks_wt.join(".git").is_file());

    // Removing `tasks/.git` leaves the directory and `.git/worktrees/tasks`
    // registration intact; upward discovery from `tasks/` then opens the
    // primary repository instead of the linked worktree admin dir.
    fs::remove_file(tasks_wt.join(".git")).unwrap();

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();

    let open_err = TaskStore::open(&opened, &env)
        .err()
        .expect("TaskStore::open must fail when tasks/.git is missing");
    assert!(
        open_err.contains("inspect invalid worktree")
            && open_err.contains(&tasks_wt.display().to_string())
            && open_err.contains("invalid .git link"),
        "expected invalid worktree error from TaskStore::open, got: {open_err}"
    );

    let ensure_err = TaskStore::ensure_checkout(&opened, &env)
        .expect_err("TaskStore::ensure_checkout must fail when tasks/.git is missing");
    assert!(
        ensure_err.contains("inspect invalid worktree")
            && ensure_err.contains(&tasks_wt.display().to_string())
            && ensure_err.contains("invalid .git link"),
        "expected invalid worktree error from TaskStore::ensure_checkout, got: {ensure_err}"
    );

    // Even if the primary repository HEAD also points at `refs/heads/tasks`,
    // `git_dir` identity verification must still reject the broken `tasks/`
    // checkout rather than silently accepting the primary checkout.
    fs::write(repo.join(".git/HEAD"), format!("ref: {BRANCH}\n")).unwrap();
    let opened_tasks_head = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let open_err = TaskStore::open(&opened_tasks_head, &env)
        .err()
        .expect("TaskStore::open must reject mismatched git_dir even when primary HEAD is tasks");
    assert!(
        open_err.contains("inspect invalid worktree") && open_err.contains("invalid .git link"),
        "expected invalid worktree error from TaskStore::open, got: {open_err}"
    );
    let ensure_err = TaskStore::ensure_checkout(&opened_tasks_head, &env).expect_err(
        "TaskStore::ensure_checkout must reject mismatched git_dir even when primary HEAD is tasks",
    );
    assert!(
        ensure_err.contains("inspect invalid worktree") && ensure_err.contains("invalid .git link"),
        "expected invalid worktree error from TaskStore::ensure_checkout, got: {ensure_err}"
    );
}

#[test]
fn open_and_ensure_checkout_reject_nested_worktree_missing_git_file_when_tasks_absent() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo_with(&tmp, "BST", None, false);
    let tasks_wt = repo.join("tasks");
    assert!(!tasks_wt.exists());

    let broken_wt = repo.join(".agent-worktrees").join("broken-nested");
    fs::create_dir_all(broken_wt.parent().unwrap()).unwrap();
    run_git(
        &repo,
        &[
            "worktree",
            "add",
            "--detach",
            broken_wt.to_str().unwrap(),
            "main",
        ],
    );
    fs::remove_file(broken_wt.join(".git")).unwrap();

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();

    let open_err = TaskStore::open(&opened, &env)
        .err()
        .expect("TaskStore::open must fail closed on nested worktree missing .git");
    assert!(
        open_err.contains("inspect invalid worktree")
            && open_err.contains(&broken_wt.display().to_string())
            && open_err.contains("invalid .git link"),
        "expected invalid worktree error from TaskStore::open, got: {open_err}"
    );

    let ensure_err = TaskStore::ensure_checkout(&opened, &env)
        .expect_err("TaskStore::ensure_checkout must fail closed on nested worktree missing .git");
    assert!(
        ensure_err.contains("inspect invalid worktree")
            && ensure_err.contains(&broken_wt.display().to_string())
            && ensure_err.contains("invalid .git link"),
        "expected invalid worktree error from TaskStore::ensure_checkout, got: {ensure_err}"
    );
    assert!(
        !tasks_wt.exists(),
        "ensure_checkout must not create tasks/ when a registered worktree is invalid"
    );
}

#[test]
fn open_and_ensure_checkout_allow_missing_default_target_and_reject_ref_errors_and_casing_mismatch()
{
    // 1. Missing configured `default_target_branch` still succeeds in both
    //    `TaskStore::open` and `TaskStore::ensure_checkout`.
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_tasks_repo_with(&tmp, "DEF", Some("develop"), false);
        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();

        let store = TaskStore::open(&opened, &env)
            .expect("TaskStore::open must allow missing default_target_branch");
        assert_eq!(store.config.default_target_branch, "develop");
        assert!(!store.checked_out);

        let wt_path = TaskStore::ensure_checkout(&opened, &env)
            .expect("TaskStore::ensure_checkout must allow missing default_target_branch");
        assert!(wt_path.is_dir());

        let store_after = TaskStore::open(&opened, &env)
            .expect("TaskStore::open must succeed after checkout with missing target branch");
        assert!(store_after.checked_out);
    }

    // 2. Non-NotFound read error on `default_target_branch` (corrupt loose ref)
    //    fails closed in both `TaskStore::open` and `TaskStore::ensure_checkout`.
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_tasks_repo_with(&tmp, "DEF", Some("develop"), false);
        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();

        let corrupt_ref = opened.common_dir.join("refs/heads/develop");
        fs::write(&corrupt_ref, "not-a-valid-oid\n").unwrap();

        let open_err = TaskStore::open(&opened, &env)
            .err()
            .expect("TaskStore::open must fail closed on unreadable default_target_branch");
        assert!(
            open_err.contains("refs/heads/develop"),
            "expected ref lookup error from TaskStore::open, got: {open_err}"
        );

        let ensure_err = TaskStore::ensure_checkout(&opened, &env).expect_err(
            "TaskStore::ensure_checkout must fail closed on unreadable default_target_branch",
        );
        assert!(
            ensure_err.contains("refs/heads/develop"),
            "expected ref lookup error from TaskStore::ensure_checkout, got: {ensure_err}"
        );
        assert!(
            !repo.join("tasks").exists(),
            "ensure_checkout must not create tasks/ when default_target_branch lookup fails"
        );
    }

    // 3. `ensure_checkout` without `.tasks.yml` (falling back to `main`) also
    //    allows a missing `main` ref and fails closed on a corrupt `main` ref.
    {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("unborn");
        let home = tmp.path().join("home");
        fs::create_dir(&repo).unwrap();
        fs::create_dir(&home).unwrap();
        run_git(&repo, &["init", "-b", "main"]);
        let empty_tree = run_git(&repo, &["hash-object", "-t", "tree", "/dev/null"]);
        let empty_commit = run_git(
            &repo,
            &["commit-tree", empty_tree.trim(), "-m", "empty tasks"],
        );
        run_git(&repo, &["update-ref", BRANCH, empty_commit.trim(), ""]);

        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();

        // Corrupt `refs/heads/main` must fail closed before checking out `tasks/`.
        let corrupt_main = opened.common_dir.join("refs/heads/main");
        fs::write(&corrupt_main, "not-a-valid-oid\n").unwrap();
        let ensure_err = TaskStore::ensure_checkout(&opened, &env)
            .expect_err("ensure_checkout must fail closed on corrupt default main ref");
        assert!(
            ensure_err.contains("refs/heads/main"),
            "expected ref lookup error from ensure_checkout, got: {ensure_err}"
        );
        assert!(!repo.join("tasks").exists());

        // Removing the corrupt ref leaves `main` absent; ensure_checkout succeeds.
        fs::remove_file(&corrupt_main).unwrap();
        let wt_path = TaskStore::ensure_checkout(&opened, &env)
            .expect("ensure_checkout must succeed when default main branch is absent");
        assert!(wt_path.is_dir());
    }

    // 4. On case-insensitive filesystems (e.g. macOS APFS), a casing mismatch
    //    between `default_target_branch` and the loose ref on disk fails closed
    //    in both `TaskStore::open` and `TaskStore::ensure_checkout` rather than
    //    silently skipping history-independence verification.
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_tasks_repo_with(&tmp, "DEF", Some("Main"), false);
        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();

        if is_case_insensitive_fs(&opened.common_dir) {
            let open_err = TaskStore::open(&opened, &env).err().expect(
                "TaskStore::open must fail closed on default_target_branch casing mismatch",
            );
            assert!(
                open_err.contains("reference casing mismatch for \"refs/heads/Main\""),
                "expected casing mismatch error from TaskStore::open, got: {open_err}"
            );

            let ensure_err = TaskStore::ensure_checkout(&opened, &env).expect_err(
                "TaskStore::ensure_checkout must fail closed on default_target_branch casing mismatch",
            );
            assert!(
                ensure_err.contains("reference casing mismatch for \"refs/heads/Main\""),
                "expected casing mismatch error from TaskStore::ensure_checkout, got: {ensure_err}"
            );
            assert!(
                !repo.join("tasks").exists(),
                "ensure_checkout must not create tasks/ on default_target_branch casing mismatch"
            );
        }
    }
}
