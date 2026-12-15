use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::fixtures::{
    CliOpts, clean_env, init_tasks_repo, init_tasks_repo_with, invoke_cli, invoke_cli_with,
    run_git, run_git_stdin, run_git_with_home,
};
use tasks::discovery::{OpenHooks, open_fail_closed};
use tasks::inspect::tree_at;
use tasks::store::{BRANCH, TaskStore};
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
fn root_readme_allowed_in_live_checkout_scan_list_create_and_archive() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "RDM");
    let td = repo.join("tasks");

    let (code, _, err) = invoke_cli(&repo, &home, &["create", "First task", "--body", "Body 1"]);
    assert_eq!(code, 0, "{err}");

    // Root README.md with arbitrary, non-UTF-8, conflict-marker, and ticket-like bytes
    // must be skipped regardless of its contents.
    let readme_bytes = b"# Tasks branch\n\n<<<<<<< HEAD\n# RDM-999: Fake\nStatus: open\n\xff\xfe\n";
    fs::write(td.join("README.md"), readme_bytes).unwrap();
    run_git(&td, &["add", "README.md"]);
    run_git(&td, &["commit", "-m", "docs: add tasks branch README"]);

    let (code, out, err) = invoke_cli(&repo, &home, &["check"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out.trim(), "Checked 1 task(s): OK");

    let (code, out, err) = invoke_cli(&repo, &home, &["list"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        out.lines().collect::<Vec<_>>(),
        vec!["RDM-1\topen\tFirst task"]
    );

    // Creating a new ticket does not number README.md and preserves it at the root.
    let (code, out, err) = invoke_cli(&repo, &home, &["create", "Second task", "--body", "Body 2"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("RDM-2"), "{out}");

    // Query-based archive skips README.md and only archives actual tickets.
    let mut tty_yes = CliOpts::piped(&home);
    tty_yes.stdin_is_tty = true;
    tty_yes.stdout_is_tty = true;
    tty_yes.stdin_data = Some(b"yes\n");
    let (code, out, err) = invoke_cli_with(&repo, &["archive", "--query", "status:open"], tty_yes);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("Archived 2 task(s)."), "{out}");
    assert!(!out.contains("README"), "{out}");
    assert_eq!(fs::read(td.join("README.md")).unwrap(), readme_bytes);
    assert!(!td.join("archive/0/README.md").exists());

    let (code, out, err) = invoke_cli(&repo, &home, &["check"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out.trim(), "Checked 2 task(s): OK");

    let (code, out, err) = invoke_cli(&repo, &home, &["list", "all", "--include-archived"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("RDM-1\topen\tFirst task (archived)"), "{out}");
    assert!(out.contains("RDM-2\topen\tSecond task (archived)"), "{out}");
    assert!(!out.contains("README"), "{out}");

    // Unrelated unexpected entries are still diagnosed while README.md is not.
    fs::write(td.join("notes.txt"), "stray\n").unwrap();
    let (code, _, err) = invoke_cli(&repo, &home, &["check"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("notes.txt: expected 'RDM-<positive number> <title>.md'"),
        "{err}"
    );
    assert!(!err.contains("README.md"), "{err}");

    let (code, out, err) = invoke_cli(&repo, &home, &["list", "all", "--include-archived"]);
    assert_eq!(code, 1);
    assert!(out.contains("RDM-1"), "{out}");
    assert!(
        err.contains("notes.txt: expected 'RDM-<positive number> <title>.md'"),
        "{err}"
    );
    assert!(!err.contains("README.md"), "{err}");
}

#[test]
fn root_readme_allowed_in_prospective_committed_tree_scan() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo_with(&tmp, "RDM", None, false);
    assert!(!repo.join("tasks").exists());

    let cfg_blob = hash_blob(&repo, b"prefix: RDM\n");
    let task_blob = hash_blob(&repo, b"# RDM-1: Prospective task\n\nStatus: open\n");
    let readme_blob = hash_blob(
        &repo,
        b"# Tasks branch\n\n<<<<<<< HEAD\n# RDM-999: Fake\nStatus: bogus\n\xff\xfe\n",
    );
    let tree = mktree_bytes(
        &repo,
        format!(
            "100644 blob {cfg_blob}\t.tasks.yml\n\
             100644 blob {task_blob}\tRDM-1 Prospective task.md\n\
             100644 blob {readme_blob}\tREADME.md\n"
        )
        .as_bytes(),
    );
    let commit = run_git(
        &repo,
        &["commit-tree", &tree, "-m", "seed prospective store"],
    )
    .trim()
    .to_owned();
    run_git(&repo, &["update-ref", BRANCH, &commit]);

    let (code, out, err) = invoke_cli(&repo, &home, &["check"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out.trim(), "Checked 1 task(s): OK");

    let (code, out, err) = invoke_cli(&repo, &home, &["list"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        out.lines().collect::<Vec<_>>(),
        vec!["RDM-1\topen\tProspective task"]
    );

    // Executable regular file (100755) is also a regular file and skipped.
    let exec_tree = mktree_bytes(
        &repo,
        format!(
            "100644 blob {cfg_blob}\t.tasks.yml\n\
             100644 blob {task_blob}\tRDM-1 Prospective task.md\n\
             100755 blob {readme_blob}\tREADME.md\n"
        )
        .as_bytes(),
    );
    let exec_commit = run_git(
        &repo,
        &[
            "commit-tree",
            &exec_tree,
            "-p",
            &commit,
            "-m",
            "executable root README",
        ],
    )
    .trim()
    .to_owned();
    run_git(&repo, &["update-ref", BRANCH, &exec_commit]);

    let (code, out, err) = invoke_cli(&repo, &home, &["check"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out.trim(), "Checked 1 task(s): OK");

    // Archive query preview in prospective mode skips README.md.
    let (code, out, err) = invoke_cli(&repo, &home, &["archive", "--query", "status:open"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("Tasks to archive (1):"), "{out}");
    assert!(out.contains("RDM-1"), "{out}");
    assert!(!out.contains("README"), "{out}");

    // Unrelated unexpected committed entry is still diagnosed alongside README.md.
    let stray_blob = hash_blob(&repo, b"stray note\n");
    let bad_tree = mktree_bytes(
        &repo,
        format!(
            "100644 blob {cfg_blob}\t.tasks.yml\n\
             100644 blob {task_blob}\tRDM-1 Prospective task.md\n\
             100644 blob {readme_blob}\tREADME.md\n\
             100644 blob {stray_blob}\tnotes.txt\n"
        )
        .as_bytes(),
    );
    let bad_commit = run_git(
        &repo,
        &[
            "commit-tree",
            &bad_tree,
            "-p",
            &exec_commit,
            "-m",
            "add unexpected file alongside README",
        ],
    )
    .trim()
    .to_owned();
    run_git(&repo, &["update-ref", BRANCH, &bad_commit]);

    let (code, _, err) = invoke_cli(&repo, &home, &["check"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("notes.txt: expected 'RDM-<positive number> <title>.md'"),
        "{err}"
    );
    assert!(!err.contains("README.md"), "{err}");

    let (code, out, err) = invoke_cli(&repo, &home, &["list"]);
    assert_eq!(code, 1);
    assert!(out.contains("RDM-1\topen\tProspective task"), "{out}");
    assert!(
        err.contains("notes.txt: expected 'RDM-<positive number> <title>.md'"),
        "{err}"
    );
    assert!(!err.contains("README.md"), "{err}");
}

#[test]
fn non_root_and_non_regular_readme_rejected_in_live_checkout() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "RDM");
    let td = repo.join("tasks");

    fs::write(td.join("RDM-1 Good.md"), "# RDM-1: Good\n\nStatus: open\n").unwrap();

    // 1. README.md inside an archive bucket and directly under archive/ are rejected.
    fs::create_dir_all(td.join("archive/0")).unwrap();
    fs::write(td.join("archive/0/README.md"), "# Nested README\n").unwrap();
    fs::write(td.join("archive/README.md"), "# Direct archive README\n").unwrap();

    // 2. Root README.md as a symlink to a regular file is rejected.
    let target = tmp.path().join("external-readme.md");
    fs::write(&target, "# External README\n").unwrap();
    symlink(&target, td.join("README.md")).unwrap();

    let (code, _, err) = invoke_cli(&repo, &home, &["check"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("README.md: expected 'RDM-<positive number> <title>.md'"),
        "{err}"
    );
    assert!(
        err.contains("archive/0/README.md: expected 'RDM-<positive number> <title>.md'"),
        "{err}"
    );
    assert!(
        err.contains("archive/README.md: expected an archive bucket directory"),
        "{err}"
    );

    let (code, out, err) = invoke_cli(&repo, &home, &["list", "--include-archived"]);
    assert_eq!(code, 1);
    assert!(out.contains("RDM-1\topen\tGood"), "{out}");
    assert!(
        err.contains("README.md: expected 'RDM-<positive number> <title>.md'"),
        "{err}"
    );
    assert!(
        err.contains("archive/0/README.md: expected 'RDM-<positive number> <title>.md'"),
        "{err}"
    );

    // 3. Root README.md as a directory is rejected.
    fs::remove_file(td.join("README.md")).unwrap();
    fs::remove_file(td.join("archive/0/README.md")).unwrap();
    fs::remove_file(td.join("archive/README.md")).unwrap();
    fs::create_dir(td.join("README.md")).unwrap();

    let (code, _, err) = invoke_cli(&repo, &home, &["check"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("README.md: expected 'RDM-<positive number> <title>.md'"),
        "{err}"
    );

    let (code, out, err) = invoke_cli(&repo, &home, &["list"]);
    assert_eq!(code, 1);
    assert!(out.contains("RDM-1\topen\tGood"), "{out}");
    assert!(
        err.contains("README.md: expected 'RDM-<positive number> <title>.md'"),
        "{err}"
    );

    // 4. Wrong casing (readme.md) is not treated as README.md.
    fs::remove_dir(td.join("README.md")).unwrap();
    fs::write(td.join("readme.md"), "# Wrong case\n").unwrap();

    let (code, _, err) = invoke_cli(&repo, &home, &["check"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("readme.md: expected 'RDM-<positive number> <title>.md'"),
        "{err}"
    );
}

#[test]
fn non_root_and_non_regular_readme_rejected_in_prospective_committed_tree() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo_with(&tmp, "RDM", None, false);
    assert!(!repo.join("tasks").exists());

    let cfg_blob = hash_blob(&repo, b"prefix: RDM\n");
    let task_blob = hash_blob(&repo, b"# RDM-1: Good\n\nStatus: open\n");
    let readme_blob = hash_blob(&repo, b"# README\n");
    let symlink_target_blob = hash_blob(&repo, b"RDM-1 Good.md");

    // 1. Committed symlink README.md (120000) + archive/0/README.md (regular blob).
    let bucket_0_tree = mktree_bytes(
        &repo,
        format!("100644 blob {readme_blob}\tREADME.md\n").as_bytes(),
    );
    let archive_tree = mktree_bytes(
        &repo,
        format!("040000 tree {bucket_0_tree}\t0\n").as_bytes(),
    );
    let symlink_tree = mktree_bytes(
        &repo,
        format!(
            "100644 blob {cfg_blob}\t.tasks.yml\n\
             100644 blob {task_blob}\tRDM-1 Good.md\n\
             120000 blob {symlink_target_blob}\tREADME.md\n\
             040000 tree {archive_tree}\tarchive\n"
        )
        .as_bytes(),
    );
    let c1 = run_git(
        &repo,
        &[
            "commit-tree",
            &symlink_tree,
            "-m",
            "symlink + archived readme",
        ],
    )
    .trim()
    .to_owned();
    run_git(&repo, &["update-ref", BRANCH, &c1]);

    let (code, _, err) = invoke_cli(&repo, &home, &["check"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("README.md: expected 'RDM-<positive number> <title>.md'"),
        "{err}"
    );
    assert!(
        err.contains("archive/0/README.md: expected 'RDM-<positive number> <title>.md'"),
        "{err}"
    );

    let (code, out, err) = invoke_cli(&repo, &home, &["list", "--include-archived"]);
    assert_eq!(code, 1);
    assert!(out.contains("RDM-1\topen\tGood"), "{out}");
    assert!(
        err.contains("README.md: expected 'RDM-<positive number> <title>.md'"),
        "{err}"
    );
    assert!(
        err.contains("archive/0/README.md: expected 'RDM-<positive number> <title>.md'"),
        "{err}"
    );

    // 2. Committed directory named README.md (040000 tree).
    let dir_readme_tree = mktree_bytes(
        &repo,
        format!("100644 blob {readme_blob}\tinner.txt\n").as_bytes(),
    );
    let root_with_dir_readme = mktree_bytes(
        &repo,
        format!(
            "100644 blob {cfg_blob}\t.tasks.yml\n\
             100644 blob {task_blob}\tRDM-1 Good.md\n\
             040000 tree {dir_readme_tree}\tREADME.md\n"
        )
        .as_bytes(),
    );
    let c2 = run_git(
        &repo,
        &[
            "commit-tree",
            &root_with_dir_readme,
            "-p",
            &c1,
            "-m",
            "directory README.md",
        ],
    )
    .trim()
    .to_owned();
    run_git(&repo, &["update-ref", BRANCH, &c2]);

    let (code, _, err) = invoke_cli(&repo, &home, &["check"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("README.md: expected 'RDM-<positive number> <title>.md'"),
        "{err}"
    );

    let (code, out, err) = invoke_cli(&repo, &home, &["list"]);
    assert_eq!(code, 1);
    assert!(out.contains("RDM-1\topen\tGood"), "{out}");
    assert!(
        err.contains("README.md: expected 'RDM-<positive number> <title>.md'"),
        "{err}"
    );

    // 3. Committed lowercase readme.md is rejected.
    let root_with_lower_readme = mktree_bytes(
        &repo,
        format!(
            "100644 blob {cfg_blob}\t.tasks.yml\n\
             100644 blob {task_blob}\tRDM-1 Good.md\n\
             100644 blob {readme_blob}\treadme.md\n"
        )
        .as_bytes(),
    );
    let c3 = run_git(
        &repo,
        &[
            "commit-tree",
            &root_with_lower_readme,
            "-p",
            &c2,
            "-m",
            "lowercase readme.md",
        ],
    )
    .trim()
    .to_owned();
    run_git(&repo, &["update-ref", BRANCH, &c3]);

    let (code, _, err) = invoke_cli(&repo, &home, &["check"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("readme.md: expected 'RDM-<positive number> <title>.md'"),
        "{err}"
    );
}
