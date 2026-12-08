use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};

use crate::fixtures::{
    CliOpts, clean_env, init_tasks_repo_with, invoke_cli_with, run_git, run_git_stdin,
    sig_env_at as sig_env, test_sig_env,
};
use tasks::discovery::{OpenHooks, open_fail_closed};
use tasks::inspect::reference_exact;
use tasks::store::{BRANCH, TaskStore, ensure_tasks_excluded};
use tasks::worktrees::add_attached_worktree;
use tempfile::TempDir;

fn invoke_cli_opts(
    cwd: &Path,
    home: &Path,
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
    tty: bool,
) -> (i32, String, String) {
    let xdg = home.join("xdg");
    invoke_cli_with(
        cwd,
        args,
        CliOpts {
            xdg: Some(&xdg),
            stdin_is_tty: tty,
            stdout_is_tty: tty,
            stderr_is_tty: tty,
            stdout_columns: 80,
            stderr_columns: 80,
            terminal_status_env: Some("0"),
            stdin_data: Some(stdin_bytes.unwrap_or(&[])),
            ..CliOpts::piped(home)
        },
    )
}

fn invoke_cli(cwd: &Path, home: &Path, args: &[&str]) -> (i32, String, String) {
    invoke_cli_opts(cwd, home, args, None, false)
}

fn init_repo(tmp: &TempDir, prefix: &str, checkout_tasks: bool) -> (PathBuf, PathBuf) {
    init_tasks_repo_with(tmp, prefix, None, checkout_tasks)
}

fn is_case_insensitive_fs(dir: &Path) -> bool {
    let lower = dir.join(".case-probe-lower");
    let upper = dir.join(".CASE-PROBE-LOWER");
    fs::write(&lower, b"probe").unwrap();
    let ci = fs::symlink_metadata(&upper).is_ok();
    let _ = fs::remove_file(&lower);
    ci
}

fn literal_entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

// ---------------------------------------------------------------------------
// 1. .git/info/exclude hardening
// ---------------------------------------------------------------------------

#[test]
fn exclude_hardening_rejects_symlinks_unreadable_and_preserves_mode_inode_and_exact_line() {
    // 1a. Symlinked .git/info directory rejected without modifying outside target.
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

    // 1b. Symlinked .git/info/exclude rejected without modifying target.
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

    // 1c. Unreadable 0000 exclude file propagates error and is NEVER clobbered.
    {
        let tmp = TempDir::new().unwrap();
        let common = tmp.path().join("common");
        fs::create_dir_all(common.join("info")).unwrap();
        let exclude = common.join("info").join("exclude");
        fs::write(&exclude, b"# secret rules\n").unwrap();
        let before_ino = fs::symlink_metadata(&exclude).unwrap().ino();
        fs::set_permissions(&exclude, fs::Permissions::from_mode(0o000)).unwrap();

        let res = ensure_tasks_excluded(&common);
        // Restore permissions before asserting so TempDir cleanup always succeeds.
        let after_meta = fs::symlink_metadata(&exclude).unwrap();
        fs::set_permissions(&exclude, fs::Permissions::from_mode(0o644)).unwrap();

        assert!(res.is_err(), "unreadable 0000 exclude must fail closed");
        assert_eq!(after_meta.ino(), before_ino, "inode must not be replaced");
        assert_eq!(
            fs::read(&exclude).unwrap(),
            b"# secret rules\n",
            "0000 exclude must never be clobbered"
        );
    }

    // 1d. Preserves mode (0o600) and inode, does NOT match leading whitespace " /tasks/" or "/tasks",
    //     and DOES match exact "/tasks/" or "/tasks/\r".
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

// ---------------------------------------------------------------------------
// 2. Double-checkout prevention (main worktree HEAD checked)
// ---------------------------------------------------------------------------

#[test]
fn double_checkout_prevented_when_tasks_branch_checked_out_in_main_worktree() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_repo(&tmp, "DBL", false);

    // Check out refs/heads/tasks directly in the main worktree!
    run_git(&repo, &["checkout", "tasks"]);

    // 1. `tasks init` from main worktree refuses to create a second checkout.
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

    // 2. `add_attached_worktree` directly refuses double-checkout of refs/heads/tasks.
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let second_wt = tmp.path().join("second-tasks-wt");
    let wt_err = add_attached_worktree(&opened, &env, "tasks-dup", &second_wt, BRANCH).unwrap_err();
    assert!(
        wt_err.contains("already checked out"),
        "expected already checked out error, got: {wt_err}"
    );
    assert!(fs::symlink_metadata(&second_wt).is_err());

    // 3. Running `tasks init` from a linked implementation worktree ALSO detects main worktree HEAD!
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

// ---------------------------------------------------------------------------
// 3. Concurrent `tasks create` race (atomic tasks/lock across numbering + commit)
// ---------------------------------------------------------------------------

#[test]
fn concurrent_tasks_create_allocates_strictly_unique_numbers() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_repo(&tmp, "RACE", true);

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

// ---------------------------------------------------------------------------
// 4. Retired-number sources: prefix changes, untracked/staged, remote tips, fail-closed ledger.json
// ---------------------------------------------------------------------------

#[test]
fn numbering_respects_prefix_changes_untracked_staged_remote_tips_and_fail_closed_ledger() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_repo(&tmp, "OLD", true);
    let tasks_dir = repo.join("tasks");

    // 4a. Create OLD-1..OLD-3, delete OLD-3, change prefix to NEW -> next must be NEW-4!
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

    // 4b. Untracked file in tasks/ (current prefix) reserves its number,
    //     while an unrelated foreign-prefix untracked file does NOT!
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

    // 4c. Staged-only file in tasks/ index (deleted from worktree!) reserves its number.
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

    // 4d. Remote tip `refs/remotes/origin/tasks` reserves historical numbers (even under older prefix!).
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

    // 4e. Fail-closed ledger.json parsing!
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

// ---------------------------------------------------------------------------
// 5. APFS rename & artifact case collisions
// ---------------------------------------------------------------------------

#[test]
fn apfs_rename_and_artifact_case_collisions_and_literal_case_preservation() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_repo(&tmp, "APFS", true);
    let tasks_dir = repo.join("tasks");
    let case_insensitive = is_case_insensitive_fs(&tasks_dir);

    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Alpha", "--body", "desc"]);
    assert_eq!(code, 0, "{err}");

    // 5a. Case-only rename (`APFS-1 Alpha.md` -> `APFS-1 alpha.md`) preserves exact literal casing!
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

    // 5b. Rename colliding with a distinct file (lowercase `apfs-1 beta.md` so it is not
    //     seen as a duplicate `APFS-1` ticket during read, yet collides on APFS!) is
    //     refused BEFORE committing!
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

        // 5c. Rename colliding with a case-folded hard link (`apfs-1 gamma.md`, same inode
        //     as `APFS-1 alpha.md`) is refused BEFORE committing!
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

    // 5d. Store artifact colliding with existing artifact (case-folded on APFS).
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

        // 5e. Intra-batch APFS case collision (`foo.txt` + `FOO.txt` in one batch).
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

// ---------------------------------------------------------------------------
// 6. Symlinked / obstructed tasks/archive/0 and tasks/storage + artifacts tree_at errors
// ---------------------------------------------------------------------------

#[test]
fn symlinked_and_obstructed_archive_and_storage_dirs_fail_before_commit_and_artifacts_propagates_errors()
 {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_repo(&tmp, "OBS", true);
    let tasks_dir = repo.join("tasks");
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();

    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Target", "--body", "desc"]);
    assert_eq!(code, 0, "{err}");

    // 6a. Symlinked tasks/archive/0 refuses archive BEFORE committing refs/heads/tasks!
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

    // 6b. Regular file obstructing tasks/archive/0 refuses archive BEFORE committing!
    fs::write(tasks_dir.join("archive/0"), b"obstruction\n").unwrap();
    let (code, _, err) = invoke_cli(&repo, &home, &["archive", "1"]);
    assert_eq!(code, 1, "file-obstructed tasks/archive/0 must fail");
    assert!(err.contains("obstructed"), "got: {err}");
    assert_eq!(run_git(&repo, &["rev-parse", BRANCH]), head_before);
    fs::remove_file(tasks_dir.join("archive/0")).unwrap();
    fs::remove_dir(tasks_dir.join("archive")).unwrap();

    // 6c. Symlinked tasks/storage refuses `tasks store` BEFORE committing!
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

    // 6d. Committed regular file at `storage` causes both `store` write AND read (`TaskStore::artifacts`)
    //     to propagate non-NotFound errors instead of returning empty list!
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

// ---------------------------------------------------------------------------
// 7. 100755 executable mode preservation during archive & unarchive
// ---------------------------------------------------------------------------

#[test]
fn archive_and_unarchive_preserve_executable_100755_mode_and_commit_messages() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_repo(&tmp, "MODE", true);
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

    // Multi-task archive: preserves 100755 in tree + disk AND uses `chore: archive 2 selected tasks`!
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

    // Multi-task unarchive: preserves 100755 in tree + disk AND uses `chore: unarchive 2 selected tasks`!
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

    // Single-task `--query` archive uses `chore: archive 1 selected tasks`!
    let (code, _, err) = invoke_cli_opts(
        &repo,
        &home,
        &["archive", "--query", "title:Exec"],
        Some(b"yes\n"),
        true,
    );
    assert_eq!(code, 0, "query archive failed: {err}");
    let commit_msg = run_git(&repo, &["log", "-1", "--format=%s", BRANCH]);
    assert_eq!(commit_msg.trim(), "chore: archive 1 selected tasks");
}

// ---------------------------------------------------------------------------
// 8. Archive duplicate ticket checks & archive --query missing/uncommitted candidate checks
// ---------------------------------------------------------------------------

#[test]
fn archive_rejects_index_duplicates_and_query_rejects_missing_and_uncommitted_candidates() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_repo(&tmp, "DUP", true);
    let tasks_dir = repo.join("tasks");

    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Original", "--body", "desc"]);
    assert_eq!(code, 0, "{err}");

    // 8a. Staged duplicate ticket in the task index (deleted from disk so only in index)
    //     must be rejected BEFORE committing archive!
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

    // 8b. Uncommitted ticket in `tasks/` rejected during `archive --query` preview!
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

    // 8c. Committed root ticket deleted from `tasks/` rejected during `archive --query`!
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

// ---------------------------------------------------------------------------
// 9. Filter safety: `storage/** filter=custom` rejected in checked-out AND prospective stores
// ---------------------------------------------------------------------------

#[test]
fn filter_safety_rejects_storage_external_filter_in_checked_out_and_prospective_stores() {
    // 9a. Checked-out store with uncommitted `.gitattributes` `storage/** filter=custom`
    for op in ["clean", "process"] {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_repo(&tmp, "FLT", true);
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

    // 9b. Prospective store (no `tasks/` checkout yet!) with committed `.gitattributes`
    //     `storage/** filter=custom` must refuse BEFORE materializing `tasks/`!
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_repo(&tmp, "PFLT", false);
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

// ---------------------------------------------------------------------------
// 10. Concurrent archive-during-store rejection
// ---------------------------------------------------------------------------

#[test]
fn store_artifacts_rejects_concurrent_archive_of_task() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_repo(&tmp, "CONC", true);

    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Race target", "--body", "desc"]);
    assert_eq!(code, 0, "{err}");

    let env = clean_env(&home);
    let opened_store = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let mut store_handle = TaskStore::open(&opened_store, &env).unwrap();
    let task = store_handle.read(1).unwrap();
    assert!(!task.archived);

    // Concurrently archive task 1 via a separate store/CLI call while store_handle still holds old head_id!
    let (code, _, err) = invoke_cli(&repo, &home, &["archive", "1"]);
    assert_eq!(code, 0, "concurrent archive failed: {err}");
    let head_after_archive = reference_exact(&opened_store, BRANCH).unwrap().id.unwrap();

    // Now attempting store_artifacts on the stale handle MUST fail!
    let err = store_handle
        .store_artifacts(
            &task,
            &[("report.txt".to_string(), b"benchmark\n".to_vec())],
            &sig_env(1_700_000_020),
        )
        .unwrap_err();
    assert!(
        err.contains("tasks ref differs") || err.contains("archived"),
        "expected concurrent-archive rejection, got: {err}"
    );
    assert_eq!(
        reference_exact(&opened_store, BRANCH).unwrap().id.unwrap(),
        head_after_archive,
        "refs/heads/tasks must remain at archived commit"
    );
    assert!(
        fs::symlink_metadata(repo.join("tasks/storage")).is_err(),
        "no artifact files should be written"
    );
}

// ---------------------------------------------------------------------------
// 11. Bare-repo rejection across all mutating commands
// ---------------------------------------------------------------------------

#[test]
fn bare_repo_rejects_all_mutating_store_commands_and_allows_reads() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let bare = tmp.path().join("bare.git");
    fs::create_dir_all(&bare).unwrap();
    run_git(&bare, &["init", "--bare", "-b", "main"]);
    run_git(&bare, &["config", "user.name", "Tester"]);
    run_git(&bare, &["config", "user.email", "tester@example.invalid"]);

    let env = clean_env(&home);
    let opened = open_fail_closed(&bare, &env, &OpenHooks::default()).unwrap();
    let mut store =
        TaskStore::init(&opened, &env, "BARE", None, &sig_env(1_700_000_000), false).unwrap();
    store
        .commit_changes(
            &[
                (
                    "BARE-1 Active.md",
                    b"# BARE-1: Active\n\nStatus: open\n\n## Description\n\nDesc.\n",
                ),
                (
                    "archive/0/BARE-2 Archived.md",
                    b"# BARE-2: Archived\n\nStatus: done\n\n## Description\n\nDesc.\n",
                ),
            ],
            &[],
            "seed bare tasks",
            &sig_env(1_700_000_010),
        )
        .unwrap();
    drop(store);
    drop(opened);

    // Read-only commands (`list`, `store 1`) succeed in a bare repository.
    let (code, out, err) = invoke_cli(&bare, &home, &["list"]);
    assert_eq!(code, 0, "bare list failed: {err}");
    assert!(out.contains("BARE-1"), "got: {out}");
    let (code, _, err) = invoke_cli(&bare, &home, &["store", "1"]);
    assert_eq!(code, 0, "bare read-only store listing failed: {err}");

    // Every mutating command MUST fail with "run task commands from an implementation worktree"!
    let artifact = tmp.path().join("note.txt");
    fs::write(&artifact, b"hi\n").unwrap();
    let artifact_arg = artifact.to_str().unwrap();

    for cmd in [
        &["init"][..],
        &["create", "New", "--body", "b"][..],
        &["edit", "1", "--title", "Updated"][..],
        &["close", "1", "--body", "done"][..],
        &["comment", "1", "--body", "note"][..],
        &["archive", "1"][..],
        &["unarchive", "2"][..],
        &["store", "1", artifact_arg][..],
    ] {
        let (code, _, err) = invoke_cli(&bare, &home, cmd);
        assert_eq!(code, 1, "bare repo must reject `{cmd:?}`");
        assert!(
            err.contains("run task commands from an implementation worktree"),
            "unexpected error for `{cmd:?}`: {err}"
        );
    }

    // Confirmed `archive --query` in bare repo also rejects!
    let (code, _, err) = invoke_cli_opts(
        &bare,
        &home,
        &["archive", "--query", "status:open"],
        Some(b"yes\n"),
        true,
    );
    assert_eq!(code, 1, "confirmed bare archive --query must fail");
    assert!(
        err.contains("run task commands from an implementation worktree"),
        "got: {err}"
    );
}

// ---------------------------------------------------------------------------
// 12. Prospective-bootstrap parity across mutating commands
// ---------------------------------------------------------------------------

#[test]
fn prospective_mutating_commands_bootstrap_tasks_checkout_so_piped_paths_exist() {
    // Test each mutating command starting from a fresh prospective repo (no `tasks/` dir).
    // 12a. `create`
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_repo(&tmp, "PRO", false);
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

    // Helper to create a prospective repo with PRO-1 already committed (and no tasks/ dir).
    let make_prospective_with_task = |tmp: &TempDir| -> (PathBuf, PathBuf) {
        let (repo, home) = init_repo(tmp, "PRO", false);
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
    };

    // 12b. `comment`
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = make_prospective_with_task(&tmp);
        let (code, out, err) = invoke_cli(&repo, &home, &["comment", "1", "--body", "hello"]);
        assert_eq!(code, 0, "prospective comment failed: {err}");
        assert!(Path::new(out.trim()).is_file(), "got: {out}");
    }

    // 12c. `close`
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = make_prospective_with_task(&tmp);
        let (code, out, err) = invoke_cli(&repo, &home, &["close", "1", "--body", "closing"]);
        assert_eq!(code, 0, "prospective close failed: {err}");
        assert!(Path::new(out.trim()).is_file(), "got: {out}");
    }

    // 12d. `edit` (rename)
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = make_prospective_with_task(&tmp);
        let (code, out, err) = invoke_cli(&repo, &home, &["edit", "1", "--title", "Renamed"]);
        assert_eq!(code, 0, "prospective edit failed: {err}");
        assert!(Path::new(out.trim()).is_file(), "got: {out}");
        assert!(out.contains("PRO-1 Renamed.md"), "got: {out}");
    }

    // 12e. `archive` + `unarchive`
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = make_prospective_with_task(&tmp);
        let (code, out, err) = invoke_cli(&repo, &home, &["archive", "1"]);
        assert_eq!(code, 0, "prospective archive failed: {err}");
        assert!(Path::new(out.trim()).is_file(), "got: {out}");
        assert!(out.contains("archive/0/PRO-1 Seed.md"), "got: {out}");
    }

    // 12f. `store` (mutating)
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = make_prospective_with_task(&tmp);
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

    // 12g. Obstructed `tasks` path in prospective repo refuses mutating command before committing!
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = make_prospective_with_task(&tmp);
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
}

#[test]
fn bare_in_dot_git_root_rejects_all_store_mutating_commands() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();

    // Set up a bare-in-.git container layout:
    //   <container>/.git      (bare repo, core.bare = true)
    //   <container>/main      (linked implementation worktree)
    let container = tmp.path().join("bare-container");
    fs::create_dir_all(&container).unwrap();
    let bare_git = container.join(".git");
    run_git(&container, &["init", "--bare", bare_git.to_str().unwrap()]);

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

    let main_wt = container.join("main");
    run_git(
        &bare_git,
        &["worktree", "add", main_wt.to_str().unwrap(), "main"],
    );
    run_git(&bare_git, &["config", "user.name", "Test User"]);
    run_git(&bare_git, &["config", "user.email", "test@example.invalid"]);
    let env = clean_env(&home);
    let main_opened = open_fail_closed(&main_wt, &env, &OpenHooks::default()).unwrap();
    TaskStore::init(
        &main_opened,
        &env,
        "BARE",
        None,
        &sig_env(1_700_000_000),
        false,
    )
    .unwrap();

    // `init` from the bare-in-.git container root must fail closed with exit 1.
    let (code, _, err) = invoke_cli(&container, &home, &["init"]);
    assert_eq!(code, 1, "init from bare-in-.git root must fail");
    assert!(
        err.contains("run task commands from an implementation worktree"),
        "got: {err}"
    );

    // Linked implementation worktree `main` succeeds for `init` and `create`.
    let (code, _, err) = invoke_cli(&main_wt, &home, &["init"]);
    assert_eq!(code, 0, "init from linked worktree failed: {err}");
    let (code, _, err) = invoke_cli(&main_wt, &home, &["create", "Task one", "--body", "Body 1"]);
    assert_eq!(code, 0, "create from linked worktree failed: {err}");
    let (code, _, err) = invoke_cli(&main_wt, &home, &["create", "Task two", "--body", "Body 2"]);
    assert_eq!(code, 0, "create 2 from linked worktree failed: {err}");
    let (code, _, err) = invoke_cli(&main_wt, &home, &["archive", "2"]);
    assert_eq!(code, 0, "archive 2 from linked worktree failed: {err}");

    let artifact = tmp.path().join("evidence.txt");
    fs::write(&artifact, b"data\n").unwrap();
    let artifact_arg = artifact.to_str().unwrap();

    let head_before = run_git(&main_wt, &["rev-parse", BRANCH]);

    // Every store-mutating command from the bare-in-.git container root must fail with exit 1
    // and leave refs/heads/tasks untouched.
    let mutating_invocations: &[&[&str]] = &[
        &["init"],
        &["create", "Should fail", "--body", "Body"],
        &["edit", "1", "--title", "Should fail"],
        &["close", "1", "--body", "Should fail"],
        &["comment", "1", "--body", "Should fail"],
        &["archive", "1"],
        &["unarchive", "2"],
        &["store", "1", artifact_arg],
    ];
    for args in mutating_invocations {
        let (code, _, err) = invoke_cli(&container, &home, args);
        assert_eq!(
            code, 1,
            "mutating command {args:?} from bare-in-.git root must exit 1, stderr: {err}"
        );
        assert!(
            err.contains("run task commands from an implementation worktree"),
            "mutating command {args:?} expected worktree guard error, got: {err}"
        );
    }
    assert_eq!(run_git(&main_wt, &["rev-parse", BRANCH]), head_before);

    // Read-only commands (`list`, read-only `store 1`) from the bare-in-.git container root still work.
    let (code, out, err) = invoke_cli(&container, &home, &["list"]);
    assert_eq!(code, 0, "list from bare-in-.git root failed: {err}");
    assert!(out.contains("BARE-1"), "{out}");
    let (code, _, err) = invoke_cli(&container, &home, &["store", "1"]);
    assert_eq!(
        code, 0,
        "read-only store from bare-in-.git root failed: {err}"
    );
}

#[test]
fn metadata_lock_uses_git_tasks_lock_filename() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_repo(&tmp, "LCK", true);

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
    let (repo, home) = init_repo(&tmp, "DUP", true);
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
    let (repo, home) = init_repo(&tmp, "CLOB", true);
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
fn store_committed_topics_includes_legacy_prefixes_and_store_artifacts_rejects_batch_duplicates() {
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

    // 1. committed_topics must protect all valid ticket prefixes (including legacy prefixes)
    //    while ignoring non-ticket files.
    let topics = store.committed_topics().unwrap();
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

    // A legacy-prefix ticket with invalid UTF-8 content must fail closed in committed_topics.
    store
        .commit_changes(
            &[("OTHER-2 InvalidUtf8.md", b"\xff\xfeTopic: bad\n")],
            &[],
            "add invalid utf8 legacy ticket",
            &test_sig_env(),
        )
        .unwrap();
    let utf8_err = store.committed_topics().unwrap_err();
    assert!(
        utf8_err.contains("OTHER-2 InvalidUtf8.md") && utf8_err.contains("task must be UTF-8"),
        "expected fail-closed UTF-8 error for legacy-prefix ticket, got: {utf8_err}"
    );
    store
        .commit_changes(
            &[],
            &["OTHER-2 InvalidUtf8.md"],
            "remove invalid utf8 legacy ticket",
            &test_sig_env(),
        )
        .unwrap();

    // 2. store_artifacts must reject duplicate filenames within a single batch before committing.
    let task = store.read(1).unwrap();
    let head_before = store.head_id;
    let dup_err = store
        .store_artifacts(
            &task,
            &[
                ("report.txt".to_string(), b"first".to_vec()),
                ("report.txt".to_string(), b"second".to_vec()),
            ],
            &test_sig_env(),
        )
        .unwrap_err();
    assert!(
        dup_err.contains("duplicate artifact name"),
        "expected duplicate artifact error, got: {dup_err}"
    );
    assert_eq!(store.head_id, head_before);
    assert!(store.artifacts(&task).unwrap().is_empty());
}
