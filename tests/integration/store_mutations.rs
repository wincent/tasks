use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};

use crate::fixtures::{
    CliOpts, PermissionsGuard, clean_env, init_tasks_repo, init_tasks_repo_with, invoke_cli,
    invoke_cli_with, is_case_insensitive_fs, run_git, run_git_stdin, sig_env_at as sig_env,
    skip_if_root, snapshot_repo_state, test_sig_env,
};
use tasks::discovery::{OpenHooks, open_fail_closed};
use tasks::inspect::reference_exact;
use tasks::store::{BRANCH, TaskStore, ensure_tasks_excluded};
use tasks::worktrees::add_attached_worktree;
use tempfile::TempDir;

fn literal_entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn init_prospective_repo_with_task(tmp: &TempDir) -> (PathBuf, PathBuf) {
    let (repo, home) = init_tasks_repo_with(tmp, "PRO", None, false);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let mut store = TaskStore::open(&opened, &env).unwrap();
    store
        .commit_changes(
            &[(
                "PRO-1 Seed.md",
                b"# PRO-1: Seed\n\nStatus: open\n\n## Description\n\nInitial.\n",
            )],
            &[],
            "seed PRO-1",
            &sig_env(1_700_000_005),
        )
        .unwrap();
    assert!(fs::symlink_metadata(repo.join("tasks")).is_err());
    (repo, home)
}

#[test]
fn exclude_hardening_rejects_symlinks_unreadable_and_preserves_mode_inode_and_exact_line() {
    // Symlinked .git/info directory rejected without modifying outside target.
    {
        let tmp = TempDir::new().unwrap();
        let common = tmp.path().join("common");
        let outside = tmp.path().join("outside-info");
        fs::create_dir_all(&common).unwrap();
        fs::create_dir_all(&outside).unwrap();
        symlink(&outside, common.join("info")).unwrap();

        let err = ensure_tasks_excluded(&common).unwrap_err();
        assert!(
            err.contains("Git info directory must be a real directory"),
            "unexpected error: {err}"
        );
        assert!(fs::symlink_metadata(outside.join("exclude")).is_err());
    }

    // Symlinked .git/info/exclude rejected without modifying target.
    {
        let tmp = TempDir::new().unwrap();
        let common = tmp.path().join("common");
        fs::create_dir_all(common.join("info")).unwrap();
        let outside = tmp.path().join("precious.txt");
        fs::write(&outside, b"precious\n").unwrap();
        symlink(&outside, common.join("info").join("exclude")).unwrap();

        let err = ensure_tasks_excluded(&common).unwrap_err();
        assert!(err.contains("regular file"), "unexpected error: {err}");
        assert_eq!(fs::read(&outside).unwrap(), b"precious\n");
    }

    // Unreadable 0000 exclude file propagates error and is never clobbered.
    if !skip_if_root(
        "unreadable exclude check in exclude_hardening_rejects_symlinks_unreadable_and_preserves_mode_inode_and_exact_line",
    ) {
        let tmp = TempDir::new().unwrap();
        let mut perms = PermissionsGuard::new();
        let common = tmp.path().join("common");
        fs::create_dir_all(common.join("info")).unwrap();
        let exclude = common.join("info").join("exclude");
        fs::write(&exclude, b"# secret rules\n").unwrap();
        let before_ino = fs::symlink_metadata(&exclude).unwrap().ino();
        perms.set_mode(&exclude, 0o000, 0o644);

        let res = ensure_tasks_excluded(&common);
        // Restore permissions before asserting so TempDir cleanup always succeeds.
        let after_meta = fs::symlink_metadata(&exclude).unwrap();
        perms.restore_now(&exclude);

        assert!(res.is_err(), "unreadable 0000 exclude must fail closed");
        assert_eq!(after_meta.ino(), before_ino, "inode must not be replaced");
        assert_eq!(
            fs::read(&exclude).unwrap(),
            b"# secret rules\n",
            "0000 exclude must never be clobbered"
        );
    }

    // Preserves mode (0o600) and inode, does not match leading whitespace " /tasks/" or "/tasks",
    // and matches exact "/tasks/" or "/tasks/\r".
    {
        let tmp = TempDir::new().unwrap();
        let common = tmp.path().join("common");
        fs::create_dir_all(common.join("info")).unwrap();
        let exclude = common.join("info").join("exclude");
        fs::write(&exclude, b" /tasks/\n/tasks\ntasks/").unwrap();
        fs::set_permissions(&exclude, fs::Permissions::from_mode(0o600)).unwrap();
        let before = fs::symlink_metadata(&exclude).unwrap();

        ensure_tasks_excluded(&common).unwrap();

        let after = fs::symlink_metadata(&exclude).unwrap();
        assert_eq!(after.ino(), before.ino(), "append must preserve inode");
        assert_eq!(
            after.mode() & 0o777,
            0o600,
            "append must preserve existing permissions"
        );
        assert_eq!(
            fs::read(&exclude).unwrap(),
            b" /tasks/\n/tasks\ntasks/\n/tasks/\n"
        );

        // Second call is a no-op (exact "/tasks/" matched).
        ensure_tasks_excluded(&common).unwrap();
        assert_eq!(
            fs::read(&exclude).unwrap(),
            b" /tasks/\n/tasks\ntasks/\n/tasks/\n"
        );

        // Trailing CR ("/tasks/\r\n") is also treated as exact match.
        fs::write(&exclude, b"*.log\r\n/tasks/\r\n").unwrap();
        ensure_tasks_excluded(&common).unwrap();
        assert_eq!(fs::read(&exclude).unwrap(), b"*.log\r\n/tasks/\r\n");
    }
}

#[test]
fn double_checkout_prevented_when_tasks_branch_checked_out_in_main_worktree() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo_with(&tmp, "DBL", None, false);

    // Check out refs/heads/tasks directly in the main worktree.
    run_git(&repo, &["checkout", "tasks"]);

    // `tasks init` from main worktree refuses to create a second checkout.
    let (code, _, err) = invoke_cli(&repo, &home, &["init"]);
    assert_eq!(
        code, 1,
        "tasks init must refuse main-worktree tasks checkout"
    );
    assert!(
        err.contains("tasks is checked out at"),
        "expected relocation guidance, got: {err}"
    );
    assert!(
        fs::symlink_metadata(repo.join("tasks")).is_err(),
        "second tasks checkout must not be created"
    );

    // `add_attached_worktree` directly refuses double-checkout of refs/heads/tasks.
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let second_wt = tmp.path().join("second-tasks-wt");
    let wt_err = add_attached_worktree(&opened, &env, "tasks-dup", &second_wt, BRANCH).unwrap_err();
    assert!(
        wt_err.contains("already checked out"),
        "expected already checked out error, got: {wt_err}"
    );
    assert!(fs::symlink_metadata(&second_wt).is_err());

    // Running `tasks init` from a linked implementation worktree also detects main worktree HEAD.
    let linked_wt = tmp.path().join("linked-main");
    run_git(
        &repo,
        &["worktree", "add", linked_wt.to_str().unwrap(), "main"],
    );
    let (code, _, err) = invoke_cli(&linked_wt, &home, &["init"]);
    assert_eq!(
        code, 1,
        "tasks init from linked worktree must detect main worktree tasks checkout"
    );
    assert!(
        err.contains("tasks is checked out at"),
        "expected relocation guidance from linked worktree, got: {err}"
    );
    assert!(fs::symlink_metadata(repo.join("tasks")).is_err());
}

#[test]
fn concurrent_tasks_create_allocates_strictly_unique_numbers() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "RACE");

    const WORKERS: usize = 8;
    let barrier = Arc::new(Barrier::new(WORKERS));
    let mut handles = Vec::with_capacity(WORKERS);
    for i in 0..WORKERS {
        let repo_c = repo.clone();
        let home_c = home.clone();
        let b = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            b.wait();
            let title = format!("Concurrent task {i}");
            let body = format!("Body from worker {i}");
            invoke_cli(&repo_c, &home_c, &["create", &title, "--body", &body])
        }));
    }

    let mut outputs = Vec::with_capacity(WORKERS);
    for h in handles {
        let (code, out, err) = h.join().unwrap();
        assert_eq!(code, 0, "concurrent create failed: out={out:?} err={err:?}");
        outputs.push(out.trim().to_owned());
    }

    // All printed paths must be distinct and exist on disk.
    let unique_paths: HashSet<&String> = outputs.iter().collect();
    assert_eq!(
        unique_paths.len(),
        WORKERS,
        "duplicate paths produced: {outputs:?}"
    );
    for p in &outputs {
        assert!(Path::new(p).is_file(), "created file missing: {p}");
    }

    // Store check passes and numbers are strictly 1..=WORKERS with no duplicates.
    let (code, check_out, check_err) = invoke_cli(&repo, &home, &["check"]);
    assert_eq!(code, 0, "tasks check failed: {check_err}");
    assert!(
        check_out.contains(&format!("Checked {WORKERS} task(s): OK")),
        "got: {check_out}"
    );
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();
    let scanned = store.scan(true, false).unwrap();
    let nums: Vec<usize> = scanned.iter().map(|t| t.number).collect();
    assert_eq!(nums, (1..=WORKERS).collect::<Vec<_>>());
}

#[test]
fn numbering_respects_prefix_changes_untracked_staged_remote_tips_and_fail_closed_ledger() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "OLD");
    let tasks_dir = repo.join("tasks");

    // Create OLD-1..OLD-3, delete OLD-3, change prefix to NEW -> next must be NEW-4.
    for i in 1..=3 {
        let (code, _, err) = invoke_cli(
            &repo,
            &home,
            &["create", &format!("Old {i}"), "--body", "b"],
        );
        assert_eq!(code, 0, "{err}");
    }
    run_git(&tasks_dir, &["rm", "OLD-3 Old 3.md"]);
    fs::write(tasks_dir.join(".tasks.yml"), "prefix: NEW\n").unwrap();
    run_git(&tasks_dir, &["rm", "OLD-1 Old 1.md", "OLD-2 Old 2.md"]);
    run_git(&tasks_dir, &["add", ".tasks.yml"]);
    run_git(&tasks_dir, &["commit", "-m", "switch prefix to NEW"]);

    let (code, out, err) = invoke_cli(&repo, &home, &["create", "After rename", "--body", "b"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("NEW-4 After rename.md"),
        "must retire historical OLD-3 across prefix change; got: {out}"
    );

    // Untracked file in tasks/ (current prefix) reserves its number,
    // while an unrelated foreign-prefix untracked file does not.
    fs::write(
        tasks_dir.join("NEW-10 Untracked.md"),
        "# NEW-10: Untracked\n\nStatus: open\n",
    )
    .unwrap();
    fs::write(
        tasks_dir.join("FOREIGN-999 Local.md"),
        "unrelated local file\n",
    )
    .unwrap();
    let (code, out, err) = invoke_cli(&repo, &home, &["create", "After untracked", "--body", "b"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("NEW-11 After untracked.md"),
        "must reserve untracked NEW-10 and ignore foreign local file; got: {out}"
    );
    fs::remove_file(tasks_dir.join("NEW-10 Untracked.md")).unwrap();
    fs::remove_file(tasks_dir.join("FOREIGN-999 Local.md")).unwrap();

    // Staged-only file in tasks/ index (deleted from worktree) reserves its number.
    let staged_path = tasks_dir.join("NEW-15 Staged.md");
    fs::write(&staged_path, "# NEW-15: Staged\n\nStatus: open\n").unwrap();
    run_git(&tasks_dir, &["add", "NEW-15 Staged.md"]);
    fs::remove_file(&staged_path).unwrap();
    let (code, out, err) = invoke_cli(&repo, &home, &["create", "After staged", "--body", "b"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("NEW-16 After staged.md"),
        "must reserve staged index entry NEW-15; got: {out}"
    );
    run_git(&tasks_dir, &["reset", "--", "NEW-15 Staged.md"]);

    // Remote tip `refs/remotes/origin/tasks` reserves historical numbers (even under older prefix).
    let remote_blob = run_git_stdin(&repo, &["hash-object", "-w", "--stdin"], b"");
    let remote_tree = run_git_stdin(
        &repo,
        &["mktree"],
        format!("100644 blob {}\tLEGACY-25 Remote.md\n", remote_blob.trim()).as_bytes(),
    )
    .trim()
    .to_owned();
    let remote_commit = run_git(
        &repo,
        &["commit-tree", &remote_tree, "-m", "remote tasks tip"],
    );
    run_git(
        &repo,
        &[
            "update-ref",
            "refs/remotes/origin/tasks",
            remote_commit.trim(),
        ],
    );
    let (code, out, err) = invoke_cli(&repo, &home, &["create", "After remote", "--body", "b"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("NEW-26 After remote.md"),
        "must reserve refs/remotes/origin/tasks LEGACY-25; got: {out}"
    );

    // Fail-closed ledger.json parsing.
    let ledger = repo.join(".git").join("tasks").join("ledger.json");
    fs::create_dir_all(ledger.parent().unwrap()).unwrap();

    // Valid high_water advances numbering.
    fs::write(&ledger, r#"{"high_water": 40}"#).unwrap();
    let (code, out, err) = invoke_cli(&repo, &home, &["create", "After ledger", "--body", "b"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("NEW-41 After ledger.md"), "got: {out}");

    // Corrupt JSON fails closed.
    fs::write(&ledger, "{not-valid-json").unwrap();
    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Corrupt ledger", "--body", "b"]);
    assert_eq!(code, 1, "corrupt ledger.json must fail closed");
    assert!(err.contains("historical ticket numbers"), "got: {err}");

    // Missing high_water fails closed.
    fs::write(&ledger, "{}").unwrap();
    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Missing hw", "--body", "b"]);
    assert_eq!(code, 1, "missing high_water must fail closed");
    assert!(err.contains("high-water"), "got: {err}");

    // Negative high_water fails closed.
    fs::write(&ledger, r#"{"high_water": -5}"#).unwrap();
    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Negative hw", "--body", "b"]);
    assert_eq!(code, 1, "negative high_water must fail closed");
    assert!(err.contains("high-water"), "got: {err}");

    // Symlinked ledger.json fails closed.
    let outside = tmp.path().join("outside-ledger.json");
    fs::write(&outside, r#"{"high_water": 1}"#).unwrap();
    fs::remove_file(&ledger).unwrap();
    symlink(&outside, &ledger).unwrap();
    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Symlink ledger", "--body", "b"]);
    assert_eq!(code, 1, "symlinked ledger.json must fail closed");
    assert!(err.contains("regular file"), "got: {err}");
}

#[test]
fn apfs_rename_and_artifact_case_collisions_and_literal_case_preservation() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "APFS");
    let tasks_dir = repo.join("tasks");
    let case_insensitive = is_case_insensitive_fs(&tasks_dir);

    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Alpha", "--body", "desc"]);
    assert_eq!(code, 0, "{err}");

    // Case-only rename (`APFS-1 Alpha.md` -> `APFS-1 alpha.md`) preserves exact literal casing.
    let (code, out, err) = invoke_cli(&repo, &home, &["edit", "1", "--title", "alpha"]);
    assert_eq!(code, 0, "case-only rename failed: {err}");
    assert!(out.contains("APFS-1 alpha.md"), "got: {out}");
    let entries = literal_entries(&tasks_dir);
    assert!(
        entries.iter().any(|e| e == "APFS-1 alpha.md"),
        "literal lowercase filename missing from directory: {entries:?}"
    );
    assert!(
        !entries.iter().any(|e| e == "APFS-1 Alpha.md"),
        "old uppercase filename still present: {entries:?}"
    );
    assert_eq!(
        run_git(&tasks_dir, &["status", "--porcelain"]).trim(),
        "",
        "tasks worktree must be clean after case-only rename"
    );

    // Rename colliding with a distinct file (lowercase `apfs-1 beta.md` so it is not
    // seen as a duplicate `APFS-1` ticket during read, yet collides on APFS) is
    // refused before committing.
    if case_insensitive {
        let collider_name = "apfs-1 beta.md";
        fs::write(tasks_dir.join(collider_name), b"precious untracked\n").unwrap();
        let head_before = run_git(&repo, &["rev-parse", BRANCH]);
        let (code, _, err) = invoke_cli(&repo, &home, &["edit", "1", "--title", "beta"]);
        assert_eq!(code, 1, "colliding rename must fail");
        assert!(
            err.contains("already exists"),
            "expected collision error, got: {err}"
        );
        assert_eq!(
            run_git(&repo, &["rev-parse", BRANCH]),
            head_before,
            "refs/heads/tasks must not move on rename collision"
        );
        assert_eq!(
            fs::read(tasks_dir.join(collider_name)).unwrap(),
            b"precious untracked\n",
            "colliding file must not be overwritten"
        );
        fs::remove_file(tasks_dir.join(collider_name)).unwrap();

        // Rename colliding with a case-folded hard link (`apfs-1 gamma.md`, same inode
        // as `APFS-1 alpha.md`) is refused before committing.
        let hardlink_name = "apfs-1 gamma.md";
        fs::hard_link(
            tasks_dir.join("APFS-1 alpha.md"),
            tasks_dir.join(hardlink_name),
        )
        .unwrap();
        let head_before = run_git(&repo, &["rev-parse", BRANCH]);
        let (code, _, err) = invoke_cli(&repo, &home, &["edit", "1", "--title", "gamma"]);
        assert_eq!(code, 1, "hardlink rename collision must fail");
        assert!(
            err.contains("already exists"),
            "expected collision error for hardlink, got: {err}"
        );
        assert_eq!(run_git(&repo, &["rev-parse", BRANCH]), head_before);
        fs::remove_file(tasks_dir.join(hardlink_name)).unwrap();
    }

    // Store artifact colliding with existing artifact (case-folded on APFS).
    let src1 = tmp.path().join("Report.txt");
    fs::write(&src1, b"first report\n").unwrap();
    let (code, _, err) = invoke_cli(&repo, &home, &["store", "1", src1.to_str().unwrap()]);
    assert_eq!(code, 0, "{err}");

    if case_insensitive {
        let src2_dir = tmp.path().join("sub");
        fs::create_dir_all(&src2_dir).unwrap();
        let src2 = src2_dir.join("report.txt");
        fs::write(&src2, b"colliding lowercase report\n").unwrap();
        let head_before = run_git(&repo, &["rev-parse", BRANCH]);
        let (code, _, err) = invoke_cli(&repo, &home, &["store", "1", src2.to_str().unwrap()]);
        assert_eq!(code, 1, "APFS artifact case collision must fail");
        assert!(
            err.contains("artifact filenames collide") && err.contains("Colliding input:"),
            "expected artifact collision error, got: {err}"
        );
        assert_eq!(run_git(&repo, &["rev-parse", BRANCH]), head_before);
        assert_eq!(
            fs::read(tasks_dir.join("storage/APFS-1/Report.txt")).unwrap(),
            b"first report\n"
        );

        // Intra-batch APFS case collision (`foo.txt` + `FOO.txt` in one batch).
        let d_a = tmp.path().join("batch-a");
        let d_b = tmp.path().join("batch-b");
        fs::create_dir_all(&d_a).unwrap();
        fs::create_dir_all(&d_b).unwrap();
        let f_a = d_a.join("foo.txt");
        let f_b = d_b.join("FOO.txt");
        fs::write(&f_a, b"a\n").unwrap();
        fs::write(&f_b, b"b\n").unwrap();
        let head_before = run_git(&repo, &["rev-parse", BRANCH]);
        let (code, _, err) = invoke_cli(
            &repo,
            &home,
            &["store", "1", f_a.to_str().unwrap(), f_b.to_str().unwrap()],
        );
        assert_eq!(code, 1, "intra-batch APFS alias must fail");
        assert!(
            err.contains("duplicate artifact name"),
            "expected intra-batch alias error, got: {err}"
        );
        assert_eq!(run_git(&repo, &["rev-parse", BRANCH]), head_before);
    }
}

#[test]
fn symlinked_and_obstructed_archive_and_storage_dirs_fail_before_commit_and_artifacts_propagates_errors()
 {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "OBS");
    let tasks_dir = repo.join("tasks");
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();

    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Target", "--body", "desc"]);
    assert_eq!(code, 0, "{err}");

    // Symlinked tasks/archive/0 refuses archive before committing refs/heads/tasks.
    fs::create_dir_all(tasks_dir.join("archive")).unwrap();
    symlink(&outside, tasks_dir.join("archive/0")).unwrap();
    let head_before = run_git(&repo, &["rev-parse", BRANCH]);
    let (code, _, err) = invoke_cli(&repo, &home, &["archive", "1"]);
    assert_eq!(code, 1, "symlinked tasks/archive/0 must refuse archive");
    assert!(
        err.contains("obstructed"),
        "expected obstruction error, got: {err}"
    );
    assert_eq!(
        run_git(&repo, &["rev-parse", BRANCH]),
        head_before,
        "refs/heads/tasks must not advance on symlinked archive/0"
    );
    assert!(
        fs::read_dir(&outside).unwrap().next().is_none(),
        "outside symlink target must remain untouched"
    );
    fs::remove_file(tasks_dir.join("archive/0")).unwrap();

    // Regular file obstructing tasks/archive/0 refuses archive before committing.
    fs::write(tasks_dir.join("archive/0"), b"obstruction\n").unwrap();
    let (code, _, err) = invoke_cli(&repo, &home, &["archive", "1"]);
    assert_eq!(code, 1, "file-obstructed tasks/archive/0 must fail");
    assert!(err.contains("obstructed"), "got: {err}");
    assert_eq!(run_git(&repo, &["rev-parse", BRANCH]), head_before);
    fs::remove_file(tasks_dir.join("archive/0")).unwrap();
    fs::remove_dir(tasks_dir.join("archive")).unwrap();

    // Symlinked tasks/storage refuses `tasks store` before committing.
    symlink(&outside, tasks_dir.join("storage")).unwrap();
    let artifact = tmp.path().join("evidence.txt");
    fs::write(&artifact, b"hello\n").unwrap();
    let (code, _, err) = invoke_cli(&repo, &home, &["store", "1", artifact.to_str().unwrap()]);
    assert_eq!(code, 1, "symlinked tasks/storage must fail");
    assert!(err.contains("obstructed"), "got: {err}");
    assert_eq!(run_git(&repo, &["rev-parse", BRANCH]), head_before);
    assert!(
        fs::read_dir(&outside).unwrap().next().is_none(),
        "outside symlink target must remain untouched"
    );
    fs::remove_file(tasks_dir.join("storage")).unwrap();

    // Committed regular file at `storage` causes both `store` write and read (`TaskStore::artifacts`)
    // to propagate non-NotFound errors instead of returning an empty list.
    fs::write(tasks_dir.join("storage"), b"blob obstructing storage\n").unwrap();
    run_git(&tasks_dir, &["add", "storage"]);
    run_git(&tasks_dir, &["commit", "-m", "obstruct storage"]);
    let head_obstructed = run_git(&repo, &["rev-parse", BRANCH]);

    let (code, _, err) = invoke_cli(&repo, &home, &["store", "1"]);
    assert_eq!(
        code, 1,
        "TaskStore::artifacts must propagate non-NotFound tree_at error"
    );
    assert!(
        err.contains("expected a directory"),
        "expected committed-tree directory error, got: {err}"
    );

    let (code, _, _err) = invoke_cli(&repo, &home, &["store", "1", artifact.to_str().unwrap()]);
    assert_eq!(code, 1, "store write with committed storage blob must fail");
    assert_eq!(run_git(&repo, &["rev-parse", BRANCH]), head_obstructed);
}

#[test]
fn archive_and_unarchive_preserve_executable_100755_mode_and_commit_messages() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MODE");
    let tasks_dir = repo.join("tasks");

    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Exec Task", "--body", "desc"]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Second Task", "--body", "desc"]);
    assert_eq!(code, 0, "{err}");

    // Mark MODE-1 executable (100755) in git tree, index, and worktree.
    let task1 = tasks_dir.join("MODE-1 Exec Task.md");
    fs::set_permissions(&task1, fs::Permissions::from_mode(0o755)).unwrap();
    run_git(
        &tasks_dir,
        &["update-index", "--chmod=+x", "MODE-1 Exec Task.md"],
    );
    run_git(&tasks_dir, &["commit", "-m", "chmod +x MODE-1"]);
    assert!(
        run_git(&tasks_dir, &["ls-tree", "HEAD", "MODE-1 Exec Task.md"]).starts_with("100755 "),
        "precondition: MODE-1 must be 100755"
    );

    // Multi-task archive: preserves 100755 in tree + disk and uses `chore: archive 2 selected tasks`.
    let (code, _, err) = invoke_cli(&repo, &home, &["archive", "1", "2"]);
    assert_eq!(code, 0, "multi-task archive failed: {err}");
    let commit_msg = run_git(&repo, &["log", "-1", "--format=%s", BRANCH]);
    assert_eq!(commit_msg.trim(), "chore: archive 2 selected tasks");

    let archived_rel = "archive/0/MODE-1 Exec Task.md";
    let tree_line = run_git(&tasks_dir, &["ls-tree", "HEAD", archived_rel]);
    assert!(
        tree_line.starts_with("100755 "),
        "archived tree entry lost 100755 mode: {tree_line}"
    );
    let disk_mode = fs::symlink_metadata(tasks_dir.join(archived_rel))
        .unwrap()
        .mode()
        & 0o777;
    assert_eq!(
        disk_mode & 0o111,
        0o111,
        "archived disk file lost executable bit: {disk_mode:o}"
    );
    assert_eq!(
        run_git(&tasks_dir, &["status", "--porcelain"]).trim(),
        "",
        "tasks worktree must be clean after archiving 100755 task"
    );

    // Multi-task unarchive: preserves 100755 in tree + disk and uses `chore: unarchive 2 selected tasks`.
    let (code, _, err) = invoke_cli(&repo, &home, &["unarchive", "1", "2"]);
    assert_eq!(code, 0, "multi-task unarchive failed: {err}");
    let commit_msg = run_git(&repo, &["log", "-1", "--format=%s", BRANCH]);
    assert_eq!(commit_msg.trim(), "chore: unarchive 2 selected tasks");

    let tree_line = run_git(&tasks_dir, &["ls-tree", "HEAD", "MODE-1 Exec Task.md"]);
    assert!(
        tree_line.starts_with("100755 "),
        "unarchived tree entry lost 100755 mode: {tree_line}"
    );
    let disk_mode = fs::symlink_metadata(&task1).unwrap().mode() & 0o777;
    assert_eq!(
        disk_mode & 0o111,
        0o111,
        "unarchived disk file lost executable bit: {disk_mode:o}"
    );
    assert_eq!(
        run_git(&tasks_dir, &["status", "--porcelain"]).trim(),
        "",
        "tasks worktree must be clean after unarchiving 100755 task"
    );

    // Single-task `--query` archive uses `chore: archive 1 selected tasks`.
    let (code, _, err) = invoke_cli_with(
        &repo,
        &["archive", "--query", "title:Exec"],
        CliOpts {
            stdin_data: Some(b"yes\n"),
            terminal_status_env: Some("0"),
            ..CliOpts::styled_tty(&home, 80)
        },
    );
    assert_eq!(code, 0, "query archive failed: {err}");
    let commit_msg = run_git(&repo, &["log", "-1", "--format=%s", BRANCH]);
    assert_eq!(commit_msg.trim(), "chore: archive 1 selected tasks");
}

#[test]
fn archive_rejects_index_duplicates_and_query_rejects_missing_and_uncommitted_candidates() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "DUP");
    let tasks_dir = repo.join("tasks");

    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Original", "--body", "desc"]);
    assert_eq!(code, 0, "{err}");

    // Staged duplicate ticket in the task index (deleted from disk so only in index)
    // must be rejected before committing archive.
    let dup_file = tasks_dir.join("DUP-1 Staged Dup.md");
    fs::write(&dup_file, "# DUP-1: Staged Dup\n\nStatus: open\n").unwrap();
    run_git(&tasks_dir, &["add", "DUP-1 Staged Dup.md"]);
    fs::remove_file(&dup_file).unwrap();
    let head_before = run_git(&repo, &["rev-parse", BRANCH]);
    let (code, _, err) = invoke_cli(&repo, &home, &["archive", "1"]);
    assert_eq!(code, 1, "staged duplicate in index must block archive");
    assert!(
        err.contains("duplicate path in the task index"),
        "expected index duplicate error, got: {err}"
    );
    assert_eq!(run_git(&repo, &["rev-parse", BRANCH]), head_before);
    run_git(&tasks_dir, &["reset", "--", "DUP-1 Staged Dup.md"]);

    // Uncommitted ticket in `tasks/` rejected during `archive --query` preview.
    let untracked = tasks_dir.join("DUP-2 Uncommitted.md");
    fs::write(
        &untracked,
        "# DUP-2: Uncommitted\n\nStatus: open\n\n## Description\n\nBody.\n",
    )
    .unwrap();
    let (code, _, err) = invoke_cli(&repo, &home, &["archive", "--query", "status:open"]);
    assert_eq!(code, 1, "uncommitted candidate must fail archive --query");
    assert!(
        err.contains("uncommitted or missing archive source"),
        "got: {err}"
    );
    fs::remove_file(&untracked).unwrap();

    // Committed root ticket deleted from `tasks/` rejected during `archive --query`.
    fs::remove_file(tasks_dir.join("DUP-1 Original.md")).unwrap();
    let (code, _, err) = invoke_cli(&repo, &home, &["archive", "--query", "status:open"]);
    assert_eq!(
        code, 1,
        "missing checked-out candidate must fail archive --query"
    );
    assert!(
        err.contains("missing from the shared checkout"),
        "got: {err}"
    );
}

#[test]
fn filter_safety_rejects_storage_external_filter_in_checked_out_and_prospective_stores() {
    // Checked-out store with uncommitted `.gitattributes` `storage/** filter=custom`.
    for op in ["clean", "process"] {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_tasks_repo(&tmp, "FLT");
        let tasks_dir = repo.join("tasks");

        let (code, _, err) = invoke_cli(&repo, &home, &["create", "Filtered", "--body", "desc"]);
        assert_eq!(code, 0, "{err}");

        fs::write(
            tasks_dir.join(".gitattributes"),
            "storage/** filter=custom\n",
        )
        .unwrap();
        run_git(
            &repo,
            &["config", &format!("filter.custom.{op}"), "never-execute"],
        );

        let artifact = tmp.path().join("result.txt");
        fs::write(&artifact, b"sensitive\n").unwrap();
        let head_before = run_git(&repo, &["rev-parse", BRANCH]);

        let (code, _, err) = invoke_cli(&repo, &home, &["store", "1", artifact.to_str().unwrap()]);
        assert_eq!(code, 1, "storage/** filter=custom ({op}) must be rejected");
        assert!(
            err.contains("external filter"),
            "expected external filter refusal ({op}), got: {err}"
        );
        assert_eq!(
            run_git(&repo, &["rev-parse", BRANCH]),
            head_before,
            "refs/heads/tasks must not advance on filter refusal"
        );
        assert!(fs::symlink_metadata(tasks_dir.join("storage")).is_err());
    }

    // Prospective store (no `tasks/` checkout yet) with committed `.gitattributes`
    // `storage/** filter=custom` must refuse before materializing `tasks/`.
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_tasks_repo_with(&tmp, "PFLT", None, false);
        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::open(&opened, &env).unwrap();
        store
            .commit_changes(
                &[
                    (
                        "PFLT-1 Prospective.md",
                        b"# PFLT-1: Prospective\n\nStatus: open\n\n## Description\n\nDesc.\n",
                    ),
                    (".gitattributes", b"storage/** filter=custom\n"),
                ],
                &[],
                "seed prospective task and attributes",
                &sig_env(1_700_000_010),
            )
            .unwrap();
        drop(store);
        drop(opened);

        run_git(&repo, &["config", "filter.custom.clean", "never-execute"]);
        let artifact = tmp.path().join("result.txt");
        fs::write(&artifact, b"data\n").unwrap();
        let head_before = run_git(&repo, &["rev-parse", BRANCH]);

        let (code, _, err) = invoke_cli(&repo, &home, &["store", "1", artifact.to_str().unwrap()]);
        assert_eq!(code, 1, "prospective storage/** filter=custom must fail");
        assert!(
            err.contains("external filter"),
            "expected external filter refusal in prospective store, got: {err}"
        );
        assert!(
            fs::symlink_metadata(repo.join("tasks")).is_err(),
            "rejected prospective store must NOT materialize tasks/"
        );
        assert_eq!(run_git(&repo, &["rev-parse", BRANCH]), head_before);
    }
}

#[test]
fn prospective_create_bootstraps_tasks_checkout() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo_with(&tmp, "PRO", None, false);
    assert!(fs::symlink_metadata(repo.join("tasks")).is_err());

    let (code, out, err) = invoke_cli(&repo, &home, &["create", "First", "--body", "body"]);
    assert_eq!(code, 0, "prospective create failed: {err}");
    let printed = PathBuf::from(out.trim());
    assert!(
        printed.is_file(),
        "piped path from prospective create must exist on disk: {}",
        printed.display()
    );
    assert!(repo.join("tasks").is_dir());
}

#[test]
fn prospective_comment_bootstraps_tasks_checkout() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_prospective_repo_with_task(&tmp);

    let (code, out, err) = invoke_cli(&repo, &home, &["comment", "1", "--body", "hello"]);
    assert_eq!(code, 0, "prospective comment failed: {err}");
    assert!(Path::new(out.trim()).is_file(), "got: {out}");
}

#[test]
fn prospective_close_bootstraps_tasks_checkout() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_prospective_repo_with_task(&tmp);

    let (code, out, err) = invoke_cli(&repo, &home, &["close", "1", "--body", "closing"]);
    assert_eq!(code, 0, "prospective close failed: {err}");
    assert!(Path::new(out.trim()).is_file(), "got: {out}");
}

#[test]
fn prospective_edit_bootstraps_tasks_checkout() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_prospective_repo_with_task(&tmp);

    let (code, out, err) = invoke_cli(&repo, &home, &["edit", "1", "--title", "Renamed"]);
    assert_eq!(code, 0, "prospective edit failed: {err}");
    assert!(Path::new(out.trim()).is_file(), "got: {out}");
    assert!(out.contains("PRO-1 Renamed.md"), "got: {out}");
}

#[test]
fn prospective_archive_bootstraps_tasks_checkout() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_prospective_repo_with_task(&tmp);

    let (code, out, err) = invoke_cli(&repo, &home, &["archive", "1"]);
    assert_eq!(code, 0, "prospective archive failed: {err}");
    assert!(Path::new(out.trim()).is_file(), "got: {out}");
    assert!(out.contains("archive/0/PRO-1 Seed.md"), "got: {out}");
}

#[test]
fn prospective_store_bootstraps_tasks_checkout() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_prospective_repo_with_task(&tmp);
    let f = tmp.path().join("log.txt");
    fs::write(&f, b"output\n").unwrap();

    let (code, out, err) = invoke_cli(&repo, &home, &["store", "1", f.to_str().unwrap()]);
    assert_eq!(code, 0, "prospective store failed: {err}");
    let full = repo.join(out.trim());
    assert!(
        full.is_file(),
        "piped artifact path must exist on disk: {}",
        full.display()
    );
}

#[test]
fn prospective_obstructed_tasks_path_refuses_mutating_command_before_commit() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_prospective_repo_with_task(&tmp);
    fs::write(repo.join("tasks"), b"obstruction\n").unwrap();
    let head_before = run_git(&repo, &["rev-parse", BRANCH]);

    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Blocked", "--body", "b"]);
    assert_eq!(code, 1, "obstructed tasks path must block create");
    assert!(
        err.contains("task checkout must be a real directory"),
        "got: {err}"
    );
    assert_eq!(run_git(&repo, &["rev-parse", BRANCH]), head_before);
}

#[test]
fn metadata_lock_uses_git_tasks_lock_filename() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "LCK");

    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Lock test", "--body", "Body"]);
    assert_eq!(code, 0, "create failed: {err}");

    let opened = open_fail_closed(&repo, &clean_env(&home), &OpenHooks::default()).unwrap();
    let lock_path = tasks::store::metadata_lock_path(&opened.common_dir);
    assert_eq!(lock_path, opened.common_dir.join("tasks").join("lock"));
    assert!(
        lock_path.is_file(),
        "expected metadata lock at {}",
        lock_path.display()
    );
    assert!(
        !opened
            .common_dir
            .join("tasks")
            .join("metadata.lock")
            .exists(),
        "legacy metadata.lock filename must not be created"
    );
}

#[test]
fn move_tasks_rejects_duplicate_numbers_without_committing_or_desyncing() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "DUP");
    let env = clean_env(&home);
    let sig = sig_env(1_700_000_010);

    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let mut store = TaskStore::open(&opened, &env).unwrap();
    let (num, id, _) = store
        .create_task("Duplicate move target", None, "Body", &sig, true)
        .unwrap();
    assert_eq!(num, 1);
    assert_eq!(id, "DUP-1");

    let head_before = reference_exact(&opened, BRANCH).unwrap().id.unwrap();
    let root_task = store.worktree_path.join("DUP-1 Duplicate move target.md");
    let archived_task = store
        .worktree_path
        .join("archive/0/DUP-1 Duplicate move target.md");
    assert!(root_task.is_file());
    assert!(!archived_task.exists());

    // Direct library call with duplicate numbers must fail up front without modifying
    // refs/heads/tasks or the checked-out tasks/ worktree.
    let err = store.move_tasks(&[1, 1], true, &sig).unwrap_err();
    assert_eq!(err, "duplicate task number: DUP-1");
    assert_eq!(
        reference_exact(&opened, BRANCH).unwrap().id.unwrap(),
        head_before,
        "refs/heads/tasks must not advance on duplicate move_tasks"
    );
    assert!(root_task.is_file(), "root task file must remain intact");
    assert!(
        !archived_task.exists(),
        "archive destination must not be created"
    );

    // Archiving once succeeds, then duplicate unarchive must also be rejected cleanly.
    let moved = store.move_tasks(&[1], true, &sig).unwrap();
    assert_eq!(moved.len(), 1);
    assert!(moved[0].archived);
    assert!(!root_task.exists());
    assert!(archived_task.is_file());

    let head_after_archive = reference_exact(&opened, BRANCH).unwrap().id.unwrap();
    let err = store.move_tasks(&[1, 1], false, &sig).unwrap_err();
    assert_eq!(err, "duplicate task number: DUP-1");
    assert_eq!(
        reference_exact(&opened, BRANCH).unwrap().id.unwrap(),
        head_after_archive,
        "refs/heads/tasks must not advance on duplicate unarchive"
    );
    assert!(!root_task.exists(), "root task file must not be recreated");
    assert!(
        archived_task.is_file(),
        "archived task file must remain intact"
    );
}

#[test]
fn comment_refuses_to_clobber_uncommitted_edit_in_tasks_worktree() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "CLOB");
    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Dirty edit", "--body", "Initial"]);
    assert_eq!(code, 0, "{err}");

    let task_file = repo.join("tasks").join("CLOB-1 Dirty edit.md");
    let manual_edit = "# CLOB-1: Dirty edit\n\nStatus: open\n\n## Description\n\nManual edit\n";
    fs::write(&task_file, manual_edit).unwrap();

    let (code, _, err) = invoke_cli(&repo, &home, &["comment", "1", "--body", "auto"]);
    assert_eq!(
        code, 1,
        "expected refusal on dirty task file in tasks/ worktree"
    );
    assert!(err.contains("uncommitted changes"), "got: {err}");
    assert_eq!(fs::read_to_string(&task_file).unwrap(), manual_edit);
}

#[test]
fn committed_topics_includes_legacy_prefixes_and_fails_closed_on_invalid_utf8() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    run_git(&repo_dir, &["config", "user.name", "Tester"]);
    run_git(
        &repo_dir,
        &["config", "user.email", "tester@example.invalid"],
    );
    fs::write(repo_dir.join("README.md"), "hi\n").unwrap();
    run_git(&repo_dir, &["add", "README.md"]);
    run_git(&repo_dir, &["commit", "-m", "init"]);

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let mut store =
        TaskStore::init(&opened, &env, "TASKS", Some("main"), &test_sig_env(), false).unwrap();

    // Commit a TASKS-1 ticket, legacy-prefix tickets (active + archived), and non-ticket files.
    store
        .commit_changes(
            &[
                (
                    "TASKS-1 Real.md",
                    b"# TASKS-1: Real\n\nStatus: active\nTopic: real-topic\n\n## Description\n\nBody.\n",
                ),
                (
                    "OTHER-1 Legacy.md",
                    b"# OTHER-1: Legacy\n\nStatus: active\nTopic: legacy-topic\n\n## Description\n\nBody.\n",
                ),
                (
                    "archive/0/OTHER-3 Archived.md",
                    b"# OTHER-3: Archived\n\nStatus: done\nTopic: legacy-archived\n",
                ),
                ("notes.md", b"\xff\xfeTopic: ignored-non-ticket\n"),
            ],
            &[],
            "add mixed prefix files",
            &test_sig_env(),
        )
        .unwrap();

    // committed_topics_at must protect all valid ticket prefixes (including legacy prefixes)
    // while ignoring non-ticket files.
    let topics = store.committed_topics_at(store.head_id).unwrap();
    assert_eq!(topics.len(), 3, "unexpected topics: {topics:?}");
    assert_eq!(
        topics.get("real-topic").map(String::as_str),
        Some("TASKS-1")
    );
    assert_eq!(
        topics.get("legacy-topic").map(String::as_str),
        Some("OTHER-1")
    );
    assert_eq!(
        topics.get("legacy-archived").map(String::as_str),
        Some("OTHER-3")
    );

    // A legacy-prefix ticket with invalid UTF-8 content must fail closed in committed_topics_at.
    store
        .commit_changes(
            &[("OTHER-2 InvalidUtf8.md", b"\xff\xfeTopic: bad\n")],
            &[],
            "add invalid utf8 legacy ticket",
            &test_sig_env(),
        )
        .unwrap();
    let utf8_err = store.committed_topics_at(store.head_id).unwrap_err();
    assert!(
        utf8_err.contains("OTHER-2 InvalidUtf8.md") && utf8_err.contains("task must be UTF-8"),
        "expected fail-closed UTF-8 error for legacy-prefix ticket, got: {utf8_err}"
    );
}

#[test]
fn prospective_store_preflights_honor_target_attributes_file_and_isolate_caller_config() {
    // 1. Caller `config.worktree` and caller-branch `[includeIf "onbranch:main"]`
    //    `core.attributesFile` rules must NOT leak into prospective `require_clean`,
    //    `commit_spec_locked`, or `store_artifacts`.
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_prospective_repo_with_task(&tmp);
        let common_dir = fs::canonicalize(repo.join(".git")).unwrap();

        run_git(&repo, &["config", "extensions.worktreeConfig", "true"]);
        run_git(&repo, &["config", "filter.callerext.clean", "must-not-run"]);
        run_git(
            &repo,
            &["config", "filter.callerext.smudge", "must-not-run"],
        );

        let caller_attrs = common_dir.join("caller-attrs");
        fs::write(
            &caller_attrs,
            "*.md filter=callerext working-tree-encoding=UNKNOWN-CALLER-ENC\nstorage/** filter=callerext working-tree-encoding=UNKNOWN-CALLER-ENC\n",
        )
        .unwrap();
        run_git(
            &repo,
            &[
                "config",
                "--worktree",
                "core.attributesFile",
                caller_attrs.to_str().unwrap(),
            ],
        );

        let main_attrs = common_dir.join("main-attrs");
        fs::write(
            &main_attrs,
            "*.md filter=callerext working-tree-encoding=UNKNOWN-MAIN-ENC\nstorage/** filter=callerext working-tree-encoding=UNKNOWN-MAIN-ENC\n",
        )
        .unwrap();
        fs::write(
            common_dir.join("main-policy"),
            format!("[core]\n\tattributesFile = {}\n", main_attrs.display()),
        )
        .unwrap();
        run_git(
            &repo,
            &["config", "includeIf.onbranch:main.path", "main-policy"],
        );

        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::open(&opened, &env).unwrap();
        assert!(!store.checked_out);

        store.require_clean(&["PRO-1 Seed.md"]).unwrap();

        store
            .commit_changes(
                &[(
                    "PRO-2 Isolated.md",
                    b"# PRO-2: Isolated\n\nStatus: open\n\n## Description\n\nBody.\n",
                )],
                &[],
                "create PRO-2 while prospective",
                &sig_env(1_700_000_010),
            )
            .unwrap();
        assert!(
            fs::symlink_metadata(repo.join("tasks")).is_err(),
            "commit_changes should keep store prospective"
        );

        let task = store.read_working(1).unwrap();
        let stored = store
            .store_artifacts(
                &task,
                &[("note.txt".to_string(), b"artifact payload\n".to_vec())],
                &sig_env(1_700_000_020),
            )
            .unwrap();
        assert_eq!(stored, vec!["storage/PRO-1/note.txt".to_string()]);
        assert!(store.checked_out);
    }

    // 2. Target `[includeIf "onbranch:tasks"]` and `[includeIf "gitdir:<common_dir>/worktrees/tasks"]`
    //    `core.attributesFile` rules with external clean/process filters and unknown
    //    `working-tree-encoding` must fail closed in prospective `require_clean`,
    //    `commit_spec_locked`, and `store_artifacts` without materializing `tasks/`.
    for mode in ["onbranch", "gitdir"] {
        // 2a. External clean/process filter via target core.attributesFile.
        {
            let tmp = TempDir::new().unwrap();
            let (repo, home) = init_prospective_repo_with_task(&tmp);
            let common_dir = fs::canonicalize(repo.join(".git")).unwrap();

            let filter_attrs = common_dir.join("tasks-filter-attrs");
            fs::write(
                &filter_attrs,
                "*.md filter=taskext\nstorage/** filter=taskext\n",
            )
            .unwrap();
            let filter_op = if mode == "onbranch" {
                "clean"
            } else {
                "process"
            };
            fs::write(
                common_dir.join("tasks-filter-policy"),
                format!(
                    "[core]\n\tattributesFile = {}\n[filter \"taskext\"]\n\t{filter_op} = must-not-run\n",
                    filter_attrs.display()
                ),
            )
            .unwrap();
            let include_key = if mode == "onbranch" {
                "includeIf.onbranch:tasks.path".to_string()
            } else {
                format!(
                    "includeIf.gitdir:{}.path",
                    common_dir.join("worktrees/tasks").display()
                )
            };
            run_git(&repo, &["config", &include_key, "tasks-filter-policy"]);

            let env = clean_env(&home);
            let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
            let mut store = TaskStore::open(&opened, &env).unwrap();
            assert!(!store.checked_out);

            let rc_err = store.require_clean(&["PRO-1 Seed.md"]).unwrap_err();
            assert!(
                rc_err.contains("PRO-1 Seed.md") && rc_err.contains("external filter"),
                "mode={mode}: expected require_clean external filter refusal, got: {rc_err}"
            );

            let create_err = store
                .create_task("Blocked", None, "Body.", &sig_env(1_700_000_030), true)
                .unwrap_err();
            assert!(
                create_err.contains("PRO-2 Blocked.md") && create_err.contains("external filter"),
                "mode={mode}: expected create_task external filter refusal, got: {create_err}"
            );
            assert!(
                fs::symlink_metadata(repo.join("tasks")).is_err(),
                "mode={mode}: refused create_task must not materialize tasks/"
            );

            let task = store.read_working(1).unwrap();
            let art_err = store
                .store_artifacts(
                    &task,
                    &[("note.txt".to_string(), b"artifact\n".to_vec())],
                    &sig_env(1_700_000_040),
                )
                .unwrap_err();
            assert!(
                art_err.contains("storage/PRO-1/note.txt") && art_err.contains("external filter"),
                "mode={mode}: expected store_artifacts external filter refusal, got: {art_err}"
            );
            assert!(
                fs::symlink_metadata(repo.join("tasks")).is_err(),
                "mode={mode}: refused store_artifacts must not materialize tasks/"
            );
        }

        // 2b. Unknown working-tree-encoding via target core.attributesFile.
        {
            let tmp = TempDir::new().unwrap();
            let (repo, home) = init_prospective_repo_with_task(&tmp);
            let common_dir = fs::canonicalize(repo.join(".git")).unwrap();

            let enc_attrs = common_dir.join("tasks-enc-attrs");
            fs::write(
                &enc_attrs,
                "*.md working-tree-encoding=NOT-A-CHARSET\nstorage/** working-tree-encoding=NOT-A-CHARSET\n",
            )
            .unwrap();
            fs::write(
                common_dir.join("tasks-enc-policy"),
                format!("[core]\n\tattributesFile = {}\n", enc_attrs.display()),
            )
            .unwrap();
            let include_key = if mode == "onbranch" {
                "includeIf.onbranch:tasks.path".to_string()
            } else {
                format!(
                    "includeIf.gitdir:{}.path",
                    common_dir.join("worktrees/tasks").display()
                )
            };
            run_git(&repo, &["config", &include_key, "tasks-enc-policy"]);

            let env = clean_env(&home);
            let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
            let mut store = TaskStore::open(&opened, &env).unwrap();
            assert!(!store.checked_out);

            let create_err = store
                .create_task(
                    "Blocked Encoding",
                    None,
                    "Body.",
                    &sig_env(1_700_000_050),
                    true,
                )
                .unwrap_err();
            assert!(
                create_err.contains("PRO-2 Blocked Encoding.md") && create_err.contains("encoding"),
                "mode={mode}: expected create_task encoding refusal, got: {create_err}"
            );
            assert!(
                fs::symlink_metadata(repo.join("tasks")).is_err(),
                "mode={mode}: refused create_task must not materialize tasks/"
            );

            let task = store.read_working(1).unwrap();
            let art_err = store
                .store_artifacts(
                    &task,
                    &[("note.txt".to_string(), b"artifact\n".to_vec())],
                    &sig_env(1_700_000_060),
                )
                .unwrap_err();
            assert!(
                art_err.contains("storage/PRO-1/note.txt") && art_err.contains("encoding"),
                "mode={mode}: expected store_artifacts encoding refusal, got: {art_err}"
            );
            assert!(
                fs::symlink_metadata(repo.join("tasks")).is_err(),
                "mode={mode}: refused store_artifacts must not materialize tasks/"
            );
        }
    }
}

#[test]
fn prospective_require_clean_and_commit_changes_detect_concurrently_materialized_tasks_checkout() {
    // 1. Clean concurrent `tasks/` materialization: `commit_changes` detects
    //    the checkout under `metadata_lock`, validates it, commits to
    //    `refs/heads/tasks`, and mirrors the change to `tasks/` (ADR-0010).
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_prospective_repo_with_task(&tmp);
        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::open(&opened, &env).unwrap();
        assert!(!store.checked_out);

        TaskStore::ensure_checkout(&opened, &env).unwrap();
        assert!(repo.join("tasks").is_dir());
        assert!(!store.checked_out);

        let body = b"# PRO-2: Concurrent Mirror\n\nStatus: open\n\n## Description\n\nMirrored.\n";
        store
            .commit_changes(
                &[("PRO-2 Concurrent Mirror.md", body)],
                &[],
                "add PRO-2 after concurrent checkout",
                &sig_env(1_700_000_100),
            )
            .unwrap();
        assert!(store.checked_out);
        assert_eq!(
            fs::read(repo.join("tasks").join("PRO-2 Concurrent Mirror.md")).unwrap(),
            body
        );
        assert_eq!(
            run_git(&repo.join("tasks"), &["status", "--porcelain"]).trim(),
            ""
        );
    }

    // 2. Dirty concurrent `tasks/` materialization: both `require_clean` and
    //    `commit_changes` fail closed without advancing `refs/heads/tasks`.
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_prospective_repo_with_task(&tmp);
        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::open(&opened, &env).unwrap();
        assert!(!store.checked_out);

        TaskStore::ensure_checkout(&opened, &env).unwrap();
        let ticket_path = repo.join("tasks").join("PRO-1 Seed.md");
        let dirty_bytes = b"# PRO-1: Seed\n\nStatus: open\n\n## Description\n\nDirty local edit.\n";
        fs::write(&ticket_path, dirty_bytes).unwrap();

        let rc_err = store.require_clean(&["PRO-1 Seed.md"]).unwrap_err();
        assert!(
            rc_err.contains("uncommitted changes on selected paths"),
            "expected dirty require_clean error, got: {rc_err}"
        );

        let before_head = reference_exact(&opened, BRANCH).unwrap().id.unwrap();
        let commit_err = store
            .commit_changes(
                &[(
                    "PRO-1 Seed.md",
                    b"# PRO-1: Seed\n\nStatus: done\n\n## Description\n\nCommitted.\n",
                )],
                &[],
                "should refuse dirty materialized checkout",
                &sig_env(1_700_000_110),
            )
            .unwrap_err();
        assert!(
            commit_err.contains("uncommitted changes on selected paths"),
            "expected dirty commit_changes error, got: {commit_err}"
        );
        assert_eq!(
            reference_exact(&opened, BRANCH).unwrap().id.unwrap(),
            before_head,
            "refs/heads/tasks must not advance when materialized tasks/ is dirty"
        );
        assert_eq!(fs::read(&ticket_path).unwrap(), dirty_bytes);
    }

    // 3. Obstruction (symlink) at `tasks/`: both `require_clean` and
    //    `commit_changes` fail closed without following the symlink or
    //    advancing `refs/heads/tasks`.
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_prospective_repo_with_task(&tmp);
        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::open(&opened, &env).unwrap();
        assert!(!store.checked_out);

        let outside = tmp.path().join("outside-tasks");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, repo.join("tasks")).unwrap();

        let rc_err = store.require_clean(&["PRO-1 Seed.md"]).unwrap_err();
        assert!(
            rc_err.contains("task checkout must be a real directory"),
            "expected symlink refusal in require_clean, got: {rc_err}"
        );

        let before_head = reference_exact(&opened, BRANCH).unwrap().id.unwrap();
        let commit_err = store
            .commit_changes(
                &[(
                    "PRO-2 Blocked.md",
                    b"# PRO-2: Blocked\n\nStatus: open\n\n## Description\n\nBody.\n",
                )],
                &[],
                "should refuse symlinked tasks/",
                &sig_env(1_700_000_120),
            )
            .unwrap_err();
        assert!(
            commit_err.contains("task checkout must be a real directory"),
            "expected symlink refusal in commit_changes, got: {commit_err}"
        );
        assert_eq!(
            reference_exact(&opened, BRANCH).unwrap().id.unwrap(),
            before_head
        );
        assert!(fs::read_dir(&outside).unwrap().next().is_none());
    }
}

#[test]
fn create_task_refreshes_config_and_checkout_under_metadata_lock() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo_with(&tmp, "OLD", Some("main"), false);
    run_git(&repo, &["branch", "develop", "main"]);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();

    // Seed OLD-1 so we also verify monotonic numbering across prefix update.
    let mut seed_store = TaskStore::open(&opened, &env).unwrap();
    seed_store
        .commit_changes(
            &[(
                "OLD-1 Legacy.md",
                b"# OLD-1: Legacy\n\nStatus: open\n\n## Description\n\nBody.\n",
            )],
            &[],
            "seed OLD-1",
            &sig_env(1_700_000_200),
        )
        .unwrap();

    // Open stale store before concurrent `.tasks.yml` update + checkout.
    let mut stale_store = TaskStore::open(&opened, &env).unwrap();
    assert_eq!(stale_store.config.prefix, "OLD");
    assert_eq!(stale_store.config.default_target_branch, "main");
    assert!(!stale_store.checked_out);

    let mut concurrent = TaskStore::open(&opened, &env).unwrap();
    concurrent
        .commit_changes(
            &[(
                ".tasks.yml",
                b"prefix: NEW\ndefault_target_branch: develop\ntask_branch_prefix: work/\n",
            )],
            &[],
            "update .tasks.yml concurrently",
            &sig_env(1_700_000_205),
        )
        .unwrap();
    TaskStore::ensure_checkout(&opened, &env).unwrap();

    // Topic colliding with the refreshed `task_branch_prefix` ("work/") +
    // refreshed `prefix` ("NEW") must be rejected.
    let topic_err = stale_store
        .create_task(
            "Bad Topic",
            Some("work/new-99"),
            "Body.",
            &sig_env(1_700_000_210),
            true,
        )
        .unwrap_err();
    assert!(
        topic_err.contains("work/new-99"),
        "expected rejection using refreshed prefix + task_branch_prefix, got: {topic_err}"
    );

    // Creating with topic == refreshed `default_target_branch` ("develop")
    // must use refreshed prefix ("NEW") and omit `Topic: develop`.
    let (num, id, path) = stale_store
        .create_task(
            "Refreshed Create",
            Some("develop"),
            "Body.",
            &sig_env(1_700_000_215),
            true,
        )
        .unwrap();
    assert_eq!(num, 2);
    assert_eq!(id, "NEW-2");
    assert_eq!(stale_store.config.prefix, "NEW");
    assert_eq!(stale_store.config.default_target_branch, "develop");
    assert_eq!(stale_store.config.task_branch_prefix, "work/");
    assert!(stale_store.checked_out);
    let written = fs::read_to_string(&path).unwrap();
    assert!(
        written.starts_with("# NEW-2: Refreshed Create\n"),
        "{written}"
    );
    assert!(
        !written.contains("Topic:"),
        "topic matching refreshed default_target_branch must be omitted:\n{written}"
    );
    assert_eq!(
        run_git(&repo.join("tasks"), &["status", "--porcelain"]).trim(),
        ""
    );
}

#[test]
fn move_tasks_archive_rejects_prefix_mismatch_under_metadata_lock() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo_with(&tmp, "OLD", Some("main"), false);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();

    let mut seed_store = TaskStore::open(&opened, &env).unwrap();
    seed_store
        .commit_changes(
            &[(
                "OLD-1 Original.md",
                b"# OLD-1: Original\n\nStatus: done\n\n## Description\n\nBody.\n",
            )],
            &[],
            "seed OLD-1",
            &sig_env(1_700_000_218),
        )
        .unwrap();

    let mut stale_store = TaskStore::open(&opened, &env).unwrap();
    assert_eq!(stale_store.config.prefix, "OLD");
    assert!(!stale_store.checked_out);

    let mut concurrent = TaskStore::open(&opened, &env).unwrap();
    let updated_head = concurrent
        .commit_changes(
            &[
                (".tasks.yml", b"prefix: NEW\n"),
                (
                    "NEW-1 Different.md",
                    b"# NEW-1: Different\n\nStatus: done\n\n## Description\n\nBody.\n",
                ),
            ],
            &[],
            "switch prefix to NEW and add NEW-1",
            &sig_env(1_700_000_220),
        )
        .unwrap();
    TaskStore::ensure_checkout(&opened, &env).unwrap();

    let err = stale_store
        .move_tasks(&[1], true, &sig_env(1_700_000_225))
        .unwrap_err();
    assert!(
        err.contains("retry"),
        "expected retry refusal on archive prefix mismatch, got: {err}"
    );
    assert_eq!(
        stale_store.config.prefix, "OLD",
        "refused archive must keep caller's expected prefix"
    );
    assert_eq!(
        reference_exact(&opened, BRANCH).unwrap().id.unwrap(),
        updated_head,
        "refs/heads/tasks must not advance on archive prefix mismatch"
    );
    assert!(repo.join("tasks/OLD-1 Original.md").is_file());
    assert!(repo.join("tasks/NEW-1 Different.md").is_file());
    assert!(!repo.join("tasks/archive/0/OLD-1 Original.md").exists());
    assert!(!repo.join("tasks/archive/0/NEW-1 Different.md").exists());
    assert_eq!(
        run_git(&repo.join("tasks"), &["status", "--porcelain"]).trim(),
        ""
    );
}

#[test]
fn move_tasks_unarchive_rejects_prefix_mismatch_under_metadata_lock() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo_with(&tmp, "OLD", Some("main"), false);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();

    let mut seed_store = TaskStore::open(&opened, &env).unwrap();
    seed_store
        .commit_changes(
            &[(
                "archive/0/OLD-1 Archived.md",
                b"# OLD-1: Archived\n\nStatus: done\n\n## Description\n\nBody.\n",
            )],
            &[],
            "seed archived OLD-1",
            &sig_env(1_700_000_226),
        )
        .unwrap();

    let mut stale_store = TaskStore::open(&opened, &env).unwrap();
    assert_eq!(stale_store.config.prefix, "OLD");
    assert!(!stale_store.checked_out);

    let mut concurrent = TaskStore::open(&opened, &env).unwrap();
    let updated_head = concurrent
        .commit_changes(
            &[
                (".tasks.yml", b"prefix: NEW\n"),
                (
                    "archive/0/NEW-1 Archived.md",
                    b"# NEW-1: Archived\n\nStatus: done\n\n## Description\n\nBody.\n",
                ),
            ],
            &[],
            "switch prefix to NEW and add archived NEW-1",
            &sig_env(1_700_000_227),
        )
        .unwrap();
    TaskStore::ensure_checkout(&opened, &env).unwrap();

    let err = stale_store
        .move_tasks(&[1], false, &sig_env(1_700_000_228))
        .unwrap_err();
    assert!(
        err.contains("retry"),
        "expected retry refusal on unarchive prefix mismatch, got: {err}"
    );
    assert_eq!(
        stale_store.config.prefix, "OLD",
        "refused unarchive must keep caller's expected prefix"
    );
    assert_eq!(
        reference_exact(&opened, BRANCH).unwrap().id.unwrap(),
        updated_head,
        "refs/heads/tasks must not advance on unarchive prefix mismatch"
    );
    assert!(repo.join("tasks/archive/0/OLD-1 Archived.md").is_file());
    assert!(repo.join("tasks/archive/0/NEW-1 Archived.md").is_file());
    assert!(!repo.join("tasks/OLD-1 Archived.md").exists());
    assert!(!repo.join("tasks/NEW-1 Archived.md").exists());
    assert_eq!(
        run_git(&repo.join("tasks"), &["status", "--porcelain"]).trim(),
        ""
    );
}

#[test]
fn move_tasks_refreshes_same_prefix_checkout_under_metadata_lock() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo_with(&tmp, "OLD", Some("main"), false);
    run_git(&repo, &["branch", "develop", "main"]);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();

    let mut seed_store = TaskStore::open(&opened, &env).unwrap();
    seed_store
        .commit_changes(
            &[(
                "OLD-1 Keep Prefix.md",
                b"# OLD-1: Keep Prefix\n\nStatus: done\n\n## Description\n\nBody.\n",
            )],
            &[],
            "seed OLD-1",
            &sig_env(1_700_000_228),
        )
        .unwrap();

    let mut stale_store = TaskStore::open(&opened, &env).unwrap();
    assert_eq!(stale_store.config.prefix, "OLD");
    assert_eq!(stale_store.config.default_target_branch, "main");
    assert!(!stale_store.checked_out);

    let mut concurrent = TaskStore::open(&opened, &env).unwrap();
    concurrent
        .commit_changes(
            &[(
                ".tasks.yml",
                b"prefix: OLD\ndefault_target_branch: develop\n",
            )],
            &[],
            "update default_target_branch while keeping prefix",
            &sig_env(1_700_000_229),
        )
        .unwrap();
    TaskStore::ensure_checkout(&opened, &env).unwrap();

    let moved = stale_store
        .move_tasks(&[1], true, &sig_env(1_700_000_230))
        .unwrap();
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0].id(), "OLD-1");
    assert!(moved[0].archived);
    assert_eq!(stale_store.config.prefix, "OLD");
    assert_eq!(stale_store.config.default_target_branch, "develop");
    assert!(stale_store.checked_out);
    assert!(!repo.join("tasks/OLD-1 Keep Prefix.md").exists());
    assert!(repo.join("tasks/archive/0/OLD-1 Keep Prefix.md").is_file());
    assert_eq!(
        run_git(&repo.join("tasks"), &["status", "--porcelain"]).trim(),
        ""
    );
}

#[test]
fn archive_planned_tasks_rejects_prefix_change_under_metadata_lock() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo_with(&tmp, "OLD", Some("main"), true);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let mut store = TaskStore::open(&opened, &env).unwrap();
    store
        .commit_changes(
            &[(
                "OLD-1 Planned.md",
                b"# OLD-1: Planned\n\nStatus: done\n\n## Description\n\nBody.\n",
            )],
            &[],
            "seed OLD-1",
            &sig_env(1_700_000_230),
        )
        .unwrap();

    let candidates = store.scan_archive_candidates().unwrap();
    let plan = store.plan_archive(&candidates, &HashMap::new()).unwrap();
    assert_eq!(plan.tickets.len(), 1);

    let mut concurrent = TaskStore::open(&opened, &env).unwrap();
    let updated_head = concurrent
        .commit_changes(
            &[(".tasks.yml", b"prefix: NEW\n")],
            &[],
            "change prefix to NEW",
            &sig_env(1_700_000_235),
        )
        .unwrap();

    let err = store
        .archive_planned_tasks(&plan, &sig_env(1_700_000_240))
        .unwrap_err();
    assert!(
        err.contains("retry"),
        "expected retry error when prefix changed after planning, got: {err}"
    );
    assert_eq!(store.config.prefix, "NEW");
    assert_eq!(
        reference_exact(&opened, BRANCH).unwrap().id.unwrap(),
        updated_head,
        "refs/heads/tasks must not advance when archive plan is stale due to prefix change"
    );
    assert!(repo.join("tasks/OLD-1 Planned.md").is_file());
    assert!(!repo.join("tasks/archive/0/OLD-1 Planned.md").exists());
}

#[test]
fn archive_planned_tasks_detects_newly_materialized_dirty_checkout_under_metadata_lock() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo_with(&tmp, "OLD", Some("main"), false);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let mut store = TaskStore::open(&opened, &env).unwrap();
    store
        .commit_changes(
            &[(
                "OLD-1 Prospective Plan.md",
                b"# OLD-1: Prospective Plan\n\nStatus: done\n\n## Description\n\nBody.\n",
            )],
            &[],
            "seed OLD-1",
            &sig_env(1_700_000_250),
        )
        .unwrap();

    let candidates = store.scan_archive_candidates().unwrap();
    let plan = store.plan_archive(&candidates, &HashMap::new()).unwrap();
    assert!(!store.checked_out);

    // Concurrently materialize `tasks/` and dirty the planned ticket.
    TaskStore::ensure_checkout(&opened, &env).unwrap();
    let dirty_file = repo.join("tasks/OLD-1 Prospective Plan.md");
    fs::write(
        &dirty_file,
        b"# OLD-1: Prospective Plan\n\nStatus: open\n\n## Description\n\nReopened locally.\n",
    )
    .unwrap();

    let before_head = reference_exact(&opened, BRANCH).unwrap().id.unwrap();
    let err = store
        .archive_planned_tasks(&plan, &sig_env(1_700_000_255))
        .unwrap_err();
    assert!(
        err.contains("changed since archive selection; retry"),
        "expected archive refusal on newly materialized dirty checkout, got: {err}"
    );
    assert!(store.checked_out);
    assert_eq!(
        reference_exact(&opened, BRANCH).unwrap().id.unwrap(),
        before_head
    );
}

#[test]
fn store_artifacts_refuses_ticket_missing_from_newly_materialized_checkout() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_prospective_repo_with_task(&tmp);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let mut store = TaskStore::open(&opened, &env).unwrap();
    assert!(!store.checked_out);
    let task = store.read_working(1).unwrap();

    // Concurrently materialize `tasks/` and delete the committed ticket locally
    // without advancing `refs/heads/tasks`.
    TaskStore::ensure_checkout(&opened, &env).unwrap();
    fs::remove_file(repo.join("tasks/PRO-1 Seed.md")).unwrap();
    let before_head = reference_exact(&opened, BRANCH).unwrap().id.unwrap();

    let err = store
        .store_artifacts(
            &task,
            &[("note.txt".to_string(), b"artifact payload\n".to_vec())],
            &sig_env(1_700_000_260),
        )
        .unwrap_err();
    assert!(
        err.contains("missing from the shared checkout"),
        "expected missing-ticket refusal from newly materialized checkout, got: {err}"
    );
    assert!(store.checked_out);
    assert_eq!(
        reference_exact(&opened, BRANCH).unwrap().id.unwrap(),
        before_head,
        "refs/heads/tasks must not advance when ticket is missing from materialized checkout"
    );
    assert!(
        fs::symlink_metadata(repo.join("tasks/storage")).is_err(),
        "no artifact files should be written"
    );
}

#[test]
fn store_artifacts_mirrors_to_newly_materialized_clean_checkout() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_prospective_repo_with_task(&tmp);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let mut store = TaskStore::open(&opened, &env).unwrap();
    assert!(!store.checked_out);
    let task = store.read_working(1).unwrap();

    TaskStore::ensure_checkout(&opened, &env).unwrap();
    assert!(!store.checked_out);

    let stored = store
        .store_artifacts(
            &task,
            &[("note.txt".to_string(), b"artifact payload\n".to_vec())],
            &sig_env(1_700_000_265),
        )
        .unwrap();
    assert_eq!(stored, vec!["storage/PRO-1/note.txt".to_string()]);
    assert!(store.checked_out);
    assert_eq!(
        fs::read(repo.join("tasks/storage/PRO-1/note.txt")).unwrap(),
        b"artifact payload\n"
    );
    assert_eq!(
        run_git(&repo.join("tasks"), &["status", "--porcelain"]).trim(),
        ""
    );
}

#[test]
fn store_artifacts_refuses_tasks_branch_newly_checked_out_elsewhere() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_prospective_repo_with_task(&tmp);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let mut store = TaskStore::open(&opened, &env).unwrap();
    assert!(!store.checked_out);
    let task = store.read_working(1).unwrap();

    let unexpected = tmp.path().join("unexpected-tasks");
    run_git(
        &repo,
        &["worktree", "add", unexpected.to_str().unwrap(), "tasks"],
    );
    let before_head = reference_exact(&opened, BRANCH).unwrap().id.unwrap();

    let err = store
        .store_artifacts(
            &task,
            &[("note.txt".to_string(), b"artifact payload\n".to_vec())],
            &sig_env(1_700_000_270),
        )
        .unwrap_err();
    assert!(
        err.contains("tasks is checked out at"),
        "expected unexpected-checkout refusal in store_artifacts, got: {err}"
    );
    assert!(!store.checked_out);
    assert_eq!(
        reference_exact(&opened, BRANCH).unwrap().id.unwrap(),
        before_head
    );
    assert!(fs::symlink_metadata(repo.join("tasks")).is_err());
    assert!(fs::symlink_metadata(unexpected.join("storage")).is_err());
}

#[test]
fn commit_changes_refuses_tasks_branch_newly_checked_out_in_unexpected_worktree() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_prospective_repo_with_task(&tmp);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let mut store = TaskStore::open(&opened, &env).unwrap();
    assert!(!store.checked_out);

    let unexpected = tmp.path().join("unexpected-tasks");
    run_git(
        &repo,
        &["worktree", "add", unexpected.to_str().unwrap(), "tasks"],
    );
    let before_head = reference_exact(&opened, BRANCH).unwrap().id.unwrap();

    let err = store
        .commit_changes(
            &[(
                "PRO-2 Blocked.md",
                b"# PRO-2: Blocked\n\nStatus: open\n\n## Description\n\nBody.\n",
            )],
            &[],
            "should refuse unexpected tasks worktree",
            &sig_env(1_700_000_275),
        )
        .unwrap_err();
    assert!(
        err.contains("tasks is checked out at"),
        "expected unexpected-worktree refusal in commit_changes, got: {err}"
    );
    assert!(!store.checked_out);
    assert_eq!(
        reference_exact(&opened, BRANCH).unwrap().id.unwrap(),
        before_head
    );
    assert!(fs::symlink_metadata(repo.join("tasks")).is_err());
    assert!(fs::symlink_metadata(unexpected.join("PRO-2 Blocked.md")).is_err());
}

#[test]
fn commit_changes_refuses_tasks_branch_newly_checked_out_in_primary_worktree() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_prospective_repo_with_task(&tmp);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let mut store = TaskStore::open(&opened, &env).unwrap();
    assert!(!store.checked_out);

    run_git(&repo, &["checkout", "tasks"]);
    let before_head = reference_exact(&opened, BRANCH).unwrap().id.unwrap();

    let err = store
        .commit_changes(
            &[(
                "PRO-2 Blocked.md",
                b"# PRO-2: Blocked\n\nStatus: open\n\n## Description\n\nBody.\n",
            )],
            &[],
            "should refuse primary-worktree tasks checkout",
            &sig_env(1_700_000_280),
        )
        .unwrap_err();
    assert!(
        err.contains("tasks is checked out at"),
        "expected primary-worktree refusal in commit_changes, got: {err}"
    );
    assert!(!store.checked_out);
    assert_eq!(
        reference_exact(&opened, BRANCH).unwrap().id.unwrap(),
        before_head
    );
    assert!(fs::symlink_metadata(repo.join("tasks")).is_err());
    assert!(fs::symlink_metadata(repo.join("PRO-2 Blocked.md")).is_err());
}

#[test]
fn prospective_require_clean_refuses_tasks_branch_newly_checked_out_elsewhere() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_prospective_repo_with_task(&tmp);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();
    assert!(!store.checked_out);

    let unexpected = tmp.path().join("unexpected-tasks");
    run_git(
        &repo,
        &["worktree", "add", unexpected.to_str().unwrap(), "tasks"],
    );

    let err = store.require_clean(&["PRO-1 Seed.md"]).unwrap_err();
    assert!(
        err.contains("tasks is checked out at"),
        "expected unexpected-checkout refusal in require_clean, got: {err}"
    );
    assert!(fs::symlink_metadata(repo.join("tasks")).is_err());
}

#[test]
fn store_mutations_refuse_untracked_ticket_under_show_untracked_files_no() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "SMU");
    let tasks_dir = repo.join("tasks");

    run_git(&repo, &["config", "status.showUntrackedFiles", "no"]);

    let rel = "SMU-2 Untracked.md";
    let body = "# SMU-2: Untracked\n\nStatus: open\n\n## Description\n\nLocal draft.\n";
    let untracked = tasks_dir.join(rel);
    fs::write(&untracked, body).unwrap();

    let head_before = run_git(&repo, &["rev-parse", BRANCH]);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let mut store = TaskStore::open(&opened, &env).unwrap();

    // 1. Direct require_clean must detect the untracked ticket despite status.showUntrackedFiles=no.
    let err = store.require_clean(&[rel]).unwrap_err();
    assert!(
        err.contains("uncommitted changes"),
        "expected require_clean refusal for untracked ticket, got: {err}"
    );

    // 2. Direct commit_changes on the untracked path must refuse without advancing refs/heads/tasks.
    let commit_err = store
        .commit_changes(
            &[(rel, b"# SMU-2: Overwrite\n\nStatus: done\n")],
            &[],
            "attempt overwrite",
            &sig_env(1_700_000_290),
        )
        .unwrap_err();
    assert!(
        commit_err.contains("uncommitted changes"),
        "expected commit_changes refusal for untracked ticket, got: {commit_err}"
    );
    assert_eq!(run_git(&repo, &["rev-parse", BRANCH]), head_before);
    assert_eq!(fs::read_to_string(&untracked).unwrap(), body);

    // 3. CLI mutation on the untracked ticket must refuse and leave state untouched.
    let (code, _, cli_err) = invoke_cli(&repo, &home, &["close", "2", "--body", "nope"]);
    assert_eq!(code, 1, "expected close mutation refusal, got: {cli_err}");
    assert!(
        cli_err.contains("uncommitted changes"),
        "expected CLI uncommitted changes refusal, got: {cli_err}"
    );
    assert_eq!(run_git(&repo, &["rev-parse", BRANCH]), head_before);
    assert_eq!(fs::read_to_string(&untracked).unwrap(), body);
}

fn init_checked_out_repo_with_task(tmp: &TempDir) -> (PathBuf, PathBuf) {
    let (repo, home) = init_tasks_repo_with(tmp, "CHK", None, true);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let mut store = TaskStore::open(&opened, &env).unwrap();
    assert!(store.checked_out);
    store
        .commit_changes(
            &[(
                "CHK-1 Seed.md",
                b"# CHK-1: Seed\n\nStatus: open\n\n## Description\n\nSeed body.\n",
            )],
            &[],
            "seed CHK-1",
            &sig_env(1_700_000_300),
        )
        .unwrap();
    (repo, home)
}

fn init_replacement_tasks_repo(dir: &Path, seed_files: &[(&str, &[u8])]) {
    fs::create_dir_all(dir).unwrap();
    run_git(dir, &["init", "-b", "tasks"]);
    fs::write(dir.join(".tasks.yml"), b"prefix: CHK\n").unwrap();
    for &(rel, body) in seed_files {
        let full = dir.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&full, body).unwrap();
    }
    run_git(dir, &["add", "."]);
    run_git(dir, &["commit", "-m", "seed replacement tasks repo"]);
}

#[test]
fn commit_changes_refuses_stale_checked_out_unregistered_replacement_repo_on_tasks_branch() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_checked_out_repo_with_task(&tmp);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let mut stale_store = TaskStore::open(&opened, &env).unwrap();
    assert!(stale_store.checked_out);

    run_git(&repo, &["worktree", "remove", "tasks"]);
    let replacement = repo.join("tasks");
    init_replacement_tasks_repo(
        &replacement,
        &[(
            "CHK-1 Seed.md",
            b"# CHK-1: Seed\n\nStatus: open\n\n## Description\n\nReplacement repo.\n",
        )],
    );

    let orig_before = snapshot_repo_state(&repo, &["tasks"]);
    let repl_before = snapshot_repo_state(&replacement, &[]);

    let err = stale_store
        .commit_changes(
            &[(
                "CHK-2 Blocked.md",
                b"# CHK-2: Blocked\n\nStatus: open\n\n## Description\n\nShould not publish.\n",
            )],
            &[],
            "should refuse unregistered replacement repo",
            &sig_env(1_700_000_310),
        )
        .unwrap_err();
    assert!(
        err.contains("expected a registered tasks worktree"),
        "expected unregistered replacement refusal, got: {err}"
    );
    assert!(stale_store.checked_out);
    assert_eq!(snapshot_repo_state(&repo, &["tasks"]), orig_before);
    assert_eq!(snapshot_repo_state(&replacement, &[]), repl_before);
}

#[test]
fn commit_changes_refuses_stale_checked_out_replacement_repo_with_stale_registration() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_checked_out_repo_with_task(&tmp);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let mut stale_store = TaskStore::open(&opened, &env).unwrap();
    assert!(stale_store.checked_out);

    // Replace `tasks/` without removing `<repo>/.git/worktrees/tasks` so
    // `list_worktrees` still reports a registration for `<repo>/tasks`.
    let replacement = repo.join("tasks");
    fs::remove_dir_all(&replacement).unwrap();
    init_replacement_tasks_repo(
        &replacement,
        &[(
            "CHK-1 Seed.md",
            b"# CHK-1: Seed\n\nStatus: open\n\n## Description\n\nReplacement repo.\n",
        )],
    );

    let orig_before = snapshot_repo_state(&repo, &["tasks"]);
    let orig_wt_index_before = fs::read(repo.join(".git/worktrees/tasks/index")).unwrap();
    let repl_before = snapshot_repo_state(&replacement, &[]);

    let err = stale_store
        .commit_changes(
            &[(
                "CHK-2 Blocked.md",
                b"# CHK-2: Blocked\n\nStatus: open\n\n## Description\n\nShould not publish.\n",
            )],
            &[],
            "should refuse foreign replacement repo with stale registration",
            &sig_env(1_700_000_320),
        )
        .unwrap_err();
    assert!(
        err.contains("task checkout belongs to another repository"),
        "expected foreign-repository refusal, got: {err}"
    );
    assert!(stale_store.checked_out);
    assert_eq!(snapshot_repo_state(&repo, &["tasks"]), orig_before);
    assert_eq!(
        fs::read(repo.join(".git/worktrees/tasks/index")).unwrap(),
        orig_wt_index_before
    );
    assert_eq!(snapshot_repo_state(&replacement, &[]), repl_before);
}

#[test]
fn commit_changes_refuses_stale_checked_out_linked_worktree_from_other_repo_on_tasks_branch() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_checked_out_repo_with_task(&tmp);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let mut stale_store = TaskStore::open(&opened, &env).unwrap();
    assert!(stale_store.checked_out);

    let other_repo = tmp.path().join("other-repo");
    fs::create_dir(&other_repo).unwrap();
    run_git(&other_repo, &["init", "-b", "main"]);
    fs::write(other_repo.join("README.md"), b"other\n").unwrap();
    run_git(&other_repo, &["add", "README.md"]);
    run_git(&other_repo, &["commit", "-m", "other init"]);
    run_git(&other_repo, &["branch", "tasks", "main"]);

    // Keep `<repo>/.git/worktrees/tasks` while swapping `<repo>/tasks` for a
    // linked worktree of `other_repo` on its own `tasks` branch.
    let replacement = repo.join("tasks");
    fs::remove_dir_all(&replacement).unwrap();
    run_git(
        &other_repo,
        &["worktree", "add", replacement.to_str().unwrap(), "tasks"],
    );

    let orig_before = snapshot_repo_state(&repo, &["tasks"]);
    let orig_wt_index_before = fs::read(repo.join(".git/worktrees/tasks/index")).unwrap();
    let other_before = snapshot_repo_state(&other_repo, &[]);
    let repl_before = snapshot_repo_state(&replacement, &[]);

    let err = stale_store
        .commit_changes(
            &[(
                "CHK-2 Blocked.md",
                b"# CHK-2: Blocked\n\nStatus: open\n\n## Description\n\nShould not publish.\n",
            )],
            &[],
            "should refuse foreign linked worktree",
            &sig_env(1_700_000_330),
        )
        .unwrap_err();
    assert!(
        err.contains("task checkout belongs to another repository"),
        "expected foreign linked worktree refusal, got: {err}"
    );
    assert!(stale_store.checked_out);
    assert_eq!(snapshot_repo_state(&repo, &["tasks"]), orig_before);
    assert_eq!(
        fs::read(repo.join(".git/worktrees/tasks/index")).unwrap(),
        orig_wt_index_before
    );
    assert_eq!(snapshot_repo_state(&other_repo, &[]), other_before);
    assert_eq!(snapshot_repo_state(&replacement, &[]), repl_before);
}

#[test]
fn commit_changes_refuses_stale_checked_out_repointed_worktree_gitdir_link() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_checked_out_repo_with_task(&tmp);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let mut stale_store = TaskStore::open(&opened, &env).unwrap();
    assert!(stale_store.checked_out);

    let other_wt = tmp.path().join("other-wt");
    run_git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "other-branch",
            other_wt.to_str().unwrap(),
            "main",
        ],
    );
    let other_gitdir = fs::canonicalize(repo.join(".git/worktrees/other-wt")).unwrap();
    fs::write(
        repo.join("tasks/.git"),
        format!("gitdir: {}\n", other_gitdir.display()),
    )
    .unwrap();

    let orig_before = snapshot_repo_state(&repo, &["tasks"]);
    let orig_wt_index_before = fs::read(repo.join(".git/worktrees/tasks/index")).unwrap();
    let other_wt_before = snapshot_repo_state(&other_wt, &[]);

    let err = stale_store
        .commit_changes(
            &[(
                "CHK-2 Blocked.md",
                b"# CHK-2: Blocked\n\nStatus: open\n\n## Description\n\nShould not publish.\n",
            )],
            &[],
            "should refuse mismatched worktree gitdir link",
            &sig_env(1_700_000_340),
        )
        .unwrap_err();
    assert!(
        err.contains("invalid .git link"),
        "expected invalid .git link refusal, got: {err}"
    );
    assert!(stale_store.checked_out);
    assert_eq!(snapshot_repo_state(&repo, &["tasks"]), orig_before);
    assert_eq!(
        fs::read(repo.join(".git/worktrees/tasks/index")).unwrap(),
        orig_wt_index_before
    );
    assert_eq!(snapshot_repo_state(&other_wt, &[]), other_wt_before);
}

#[test]
fn rename_task_refuses_stale_checked_out_replacement_repo_on_tasks_branch() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_checked_out_repo_with_task(&tmp);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let mut stale_store = TaskStore::open(&opened, &env).unwrap();
    let task = stale_store.read_working(1).unwrap();
    assert!(stale_store.checked_out);

    let replacement = repo.join("tasks");
    fs::remove_dir_all(&replacement).unwrap();
    init_replacement_tasks_repo(
        &replacement,
        &[(
            "CHK-1 Seed.md",
            b"# CHK-1: Seed\n\nStatus: open\n\n## Description\n\nReplacement repo.\n",
        )],
    );

    let orig_before = snapshot_repo_state(&repo, &["tasks"]);
    let orig_wt_index_before = fs::read(repo.join(".git/worktrees/tasks/index")).unwrap();
    let repl_before = snapshot_repo_state(&replacement, &[]);

    let err = stale_store
        .rename_task(
            &task,
            "CHK-1 Renamed.md",
            b"# CHK-1: Renamed\n\nStatus: open\n\n## Description\n\nShould not publish.\n",
            "should refuse rename into replacement repo",
            &sig_env(1_700_000_350),
        )
        .unwrap_err();
    assert!(
        err.contains("task checkout belongs to another repository"),
        "expected foreign-repository refusal on rename_task, got: {err}"
    );
    assert!(stale_store.checked_out);
    assert_eq!(snapshot_repo_state(&repo, &["tasks"]), orig_before);
    assert_eq!(
        fs::read(repo.join(".git/worktrees/tasks/index")).unwrap(),
        orig_wt_index_before
    );
    assert_eq!(snapshot_repo_state(&replacement, &[]), repl_before);
}

#[test]
fn commit_changes_refuses_stale_checked_out_detached_head() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_checked_out_repo_with_task(&tmp);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let mut stale_store = TaskStore::open(&opened, &env).unwrap();
    assert!(stale_store.checked_out);

    let tasks_dir = repo.join("tasks");
    run_git(&tasks_dir, &["checkout", "--detach", "HEAD"]);

    let orig_before = snapshot_repo_state(&repo, &["tasks"]);
    let tasks_before = snapshot_repo_state(&tasks_dir, &[]);

    let err = stale_store
        .commit_changes(
            &[(
                "CHK-2 Blocked.md",
                b"# CHK-2: Blocked\n\nStatus: open\n\n## Description\n\nBody.\n",
            )],
            &[],
            "should refuse detached tasks worktree",
            &sig_env(1_700_000_360),
        )
        .unwrap_err();
    assert!(
        err.contains("must have the committed tasks branch checked out"),
        "expected detached-HEAD refusal, got: {err}"
    );
    assert!(stale_store.checked_out);
    assert_eq!(snapshot_repo_state(&repo, &["tasks"]), orig_before);
    assert_eq!(snapshot_repo_state(&tasks_dir, &[]), tasks_before);
}

#[test]
fn commit_changes_refuses_stale_checked_out_relocated_tasks_branch() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_checked_out_repo_with_task(&tmp);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let mut stale_store = TaskStore::open(&opened, &env).unwrap();
    assert!(stale_store.checked_out);

    run_git(&repo, &["worktree", "remove", "tasks"]);
    let unexpected = tmp.path().join("unexpected-tasks");
    run_git(
        &repo,
        &["worktree", "add", unexpected.to_str().unwrap(), "tasks"],
    );

    let orig_before = snapshot_repo_state(&repo, &[]);
    let unexpected_before = snapshot_repo_state(&unexpected, &[]);

    let err = stale_store
        .commit_changes(
            &[(
                "CHK-2 Blocked.md",
                b"# CHK-2: Blocked\n\nStatus: open\n\n## Description\n\nBody.\n",
            )],
            &[],
            "should refuse relocated tasks branch",
            &sig_env(1_700_000_370),
        )
        .unwrap_err();
    assert!(
        err.contains("tasks is checked out at"),
        "expected relocated-checkout refusal, got: {err}"
    );
    assert!(stale_store.checked_out);
    assert!(fs::symlink_metadata(repo.join("tasks")).is_err());
    assert_eq!(snapshot_repo_state(&repo, &[]), orig_before);
    assert_eq!(snapshot_repo_state(&unexpected, &[]), unexpected_before);
}

#[test]
fn commit_changes_transitions_stale_checked_out_handle_to_prospective_without_checkout() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_checked_out_repo_with_task(&tmp);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let mut stale_store = TaskStore::open(&opened, &env).unwrap();
    assert!(stale_store.checked_out);

    run_git(&repo, &["worktree", "remove", "tasks"]);
    let before_head = reference_exact(&opened, BRANCH).unwrap().id.unwrap();

    let new_head = stale_store
        .commit_changes(
            &[(
                "CHK-2 Prospective.md",
                b"# CHK-2: Prospective\n\nStatus: open\n\n## Description\n\nNo checkout.\n",
            )],
            &[],
            "commit prospectively after clean worktree removal",
            &sig_env(1_700_000_380),
        )
        .unwrap();
    assert_ne!(new_head, before_head);
    assert!(!stale_store.checked_out);
    assert!(
        fs::symlink_metadata(repo.join("tasks")).is_err(),
        "commit_changes must preserve no-checkout semantics after clean worktree removal"
    );
    assert_eq!(
        reference_exact(&opened, BRANCH).unwrap().id.unwrap(),
        new_head
    );
}

#[test]
fn commit_task_update_rebootstraps_stale_checked_out_handle_after_clean_removal() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_checked_out_repo_with_task(&tmp);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let mut stale_store = TaskStore::open(&opened, &env).unwrap();
    assert!(stale_store.checked_out);

    run_git(&repo, &["worktree", "remove", "tasks"]);
    let updated = b"# CHK-1: Seed\n\nStatus: done\n\n## Description\n\nUpdated.\n";
    stale_store
        .commit_task_update(
            "CHK-1 Seed.md",
            updated,
            "rebootstrap and update CHK-1",
            &sig_env(1_700_000_390),
        )
        .unwrap();
    assert!(stale_store.checked_out);
    assert_eq!(fs::read(repo.join("tasks/CHK-1 Seed.md")).unwrap(), updated);
    assert_eq!(
        run_git(&repo.join("tasks"), &["status", "--porcelain"]).trim(),
        ""
    );
}

#[test]
fn require_clean_refuses_stale_checked_out_replacement_repo_on_tasks_branch() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_checked_out_repo_with_task(&tmp);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let stale_store = TaskStore::open(&opened, &env).unwrap();
    assert!(stale_store.checked_out);

    let replacement = repo.join("tasks");
    fs::remove_dir_all(&replacement).unwrap();
    init_replacement_tasks_repo(
        &replacement,
        &[(
            "CHK-1 Seed.md",
            b"# CHK-1: Seed\n\nStatus: open\n\n## Description\n\nReplacement repo.\n",
        )],
    );

    let err = stale_store.require_clean(&["CHK-1 Seed.md"]).unwrap_err();
    assert!(
        err.contains("task checkout belongs to another repository"),
        "expected foreign-repository refusal in require_clean, got: {err}"
    );
}
